//! `RemoteClient` against an in-memory server on a Unix socket pair (ADR-018): snapshot install,
//! wake and `Ack` order, the bounded command queue, a connection lost during requests, a new
//! engine instance, generation and snapshot read together, action summaries with a full event
//! queue, journal close, host settings from the snapshot with their write replies, and failed
//! attempts against an engine of another version (reason, one log line, backoff kept).
//!
//! A test waits for the exact step it then asserts on, through the client's `observe` steps or
//! the channel it reads, never for an earlier step that only usually comes first.

// The helpers below are not `#[test]` functions, so `allow-unwrap-in-tests` does not cover them.
#![allow(clippy::unwrap_used)]

use std::io::{self, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tl_model::actions::{
    ActionEvent, ActionId, ActionKind, ActionRequest, ActionState, ActionTarget, Signal,
};
use tl_model::client::EngineClient;
use tl_model::command::{Command, CommandError};
use tl_model::demand::Demand;
use tl_model::details::{ScanId, StringScanOpts};
use tl_model::ids::ProcessKey;
use tl_model::journal::{JournalAccess, JournalError, JournalEvent, JournalQuery};
use tl_model::remote_proto::{
    APP_VERSION, BootPrefix, ClientMsg, FrameHeader, HelloTail, HostIdentity, HostSettings,
    HostSettingsChanges, PROTO, RefuseReason, Refused, ServerMsg, SetHostSettingsReply, StreamId,
    Want, Welcome, decode_hello, encode_refused, encode_welcome, mismatch_text,
};
use tl_model::request::{IdKind, RequestEnd, RequestEvent};
use tl_model::snapshot::Snapshot;
use tl_model::table::{Manager, TableQuery, UnitRef};
use tl_model::time::BootId;
use tl_remote::client::{
    ACTION_EVENTS, ClientConfig, Connection, FailureLog, JOURNAL_EVENTS, LinkStatus, Observed,
    RemoteClient,
};
use tl_remote::delta::DeltaEncoder;
use tl_remote::envelope::{FrameReader, FrameWriter};

/// At least the 2 s floor for wall-clock limits in tests (tasklens-cr0.32).
const TIMEOUT: Duration = Duration::from_secs(5);

/// Polls `f` until it returns `Some`, for at most `TIMEOUT`.
fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn recv<T>(what: &str, rx: &async_channel::Receiver<T>) -> T {
    wait_for(what, || rx.try_recv().ok())
}

/// Waits for the client to report a step that `pick` accepts. Steps before it are skipped.
fn wait_step<T>(
    what: &str,
    steps: &async_channel::Receiver<Observed>,
    mut pick: impl FnMut(&Observed) -> Option<T>,
) -> T {
    wait_for(what, || {
        while let Ok(step) = steps.try_recv() {
            if let Some(v) = pick(&step) {
                return Some(v);
            }
        }
        None
    })
}

/// A client whose connector hands out the connections a test pushes, with a 10 ms backoff.
fn client() -> (RemoteClient, mpsc::Sender<Connection>) {
    let (tx, rx) = mpsc::channel::<Connection>();
    let rx = Mutex::new(rx);
    let connector = move || {
        rx.lock()
            .unwrap()
            .recv_timeout(Duration::from_millis(20))
            .map_err(|_| io::Error::from(ErrorKind::ConnectionRefused))
    };
    let config = ClientConfig {
        hello: HelloTail {
            pid: 4242,
            app_id: Arc::from("io.github.oysteinkrog.Tasklens"),
            bridge: false,
            want: Want { snapshots: true },
        },
        backoff: vec![Duration::from_millis(10)],
        host: Arc::from("home"),
        on_failed: FailureLog::default(),
    };
    (RemoteClient::start(connector, config).unwrap(), tx)
}

/// The engine side of one connection.
struct Server {
    stream: UnixStream,
    frames: FrameReader,
    writer: FrameWriter,
    encoder: DeltaEncoder,
}

impl Server {
    /// Pushes a new socket pair to the client's connector and answers its `Hello`.
    fn connect(to: &mpsc::Sender<Connection>, host: &str, instance: u128) -> Server {
        let (ours, theirs) = UnixStream::pair().unwrap();
        to.send(Connection::unix(theirs).unwrap()).unwrap();
        Server::accept(ours, host, instance)
    }

    fn accept(mut stream: UnixStream, host: &str, instance: u128) -> Server {
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let frames = FrameReader::new().unwrap();
        let hello = decode_hello(&frames.read_frame(&mut stream).unwrap()).unwrap();
        assert_eq!(hello.tail.unwrap().pid, 4242);
        let mut out = Vec::new();
        encode_welcome(
            &Welcome {
                prefix: BootPrefix::ours(),
                tail: Some(HostIdentity {
                    host_name: Arc::from(host),
                    machine_id: Arc::from("m1"),
                    boot_id: BootId(7),
                    engine_instance: instance,
                }),
            },
            &mut out,
        )
        .unwrap();
        stream.write_all(&out).unwrap();
        Server {
            stream,
            frames,
            writer: FrameWriter::new().unwrap(),
            encoder: DeltaEncoder::default(),
        }
    }

    fn send(&mut self, msg: &ServerMsg) {
        let mut out = Vec::new();
        self.writer.encode_server(msg, &mut out).unwrap();
        self.stream.write_all(&out).unwrap();
    }

    fn recv(&mut self) -> ClientMsg {
        let raw = self.frames.read_frame(&mut self.stream).unwrap();
        self.frames.decode_client(&raw).unwrap()
    }

    /// Sends the next frame for `snap`. Returns its number and base.
    fn publish(&mut self, snap: &Snapshot) -> (u64, u64) {
        let built = self.encoder.next_frame(snap, 0).unwrap().unwrap();
        let numbers = (built.frame.frame, built.frame.base);
        self.send(&ServerMsg::Snapshot(Box::new(built.frame)));
        numbers
    }

    /// Waits until the client has read everything sent before and has written every control
    /// message it queued: sends `snap`, takes its Ack, then reads up to a command the client
    /// sends after that. The writer sends the newest Ack ahead of the control path, so a control
    /// message queued before the Ack can follow it, but it always comes before that command.
    /// Returns the messages read on the way, without the Ack and the command.
    fn settle(&mut self, client: &RemoteClient, snap: &Snapshot) -> Vec<ClientMsg> {
        self.publish(snap);
        let (_, mut got) = self.ack();
        client.send(Command::SetupStatus).unwrap();
        loop {
            match self.recv() {
                ClientMsg::Command(Command::SetupStatus) => return got,
                other => got.push(other),
            }
        }
    }

    /// Reads until an `Ack`, passes it to the encoder and returns it with the messages before it.
    fn ack(&mut self) -> (u64, Vec<ClientMsg>) {
        let mut before = Vec::new();
        loop {
            match self.recv() {
                ClientMsg::Ack { frame } => {
                    self.encoder.on_ack(frame).unwrap();
                    return (frame, before);
                }
                other => before.push(other),
            }
        }
    }
}

fn snapshot(version: u64, boot_time_s: i64) -> Snapshot {
    let mut s = Snapshot::empty(BootId(7), 1);
    let system = Arc::make_mut(&mut s.system);
    system.header.version = version;
    system.boot_time_s = boot_time_s;
    s
}

fn action(id: u64) -> Command {
    Command::Action(ActionRequest {
        id: ActionId(id),
        kind: ActionKind::Signal(Signal::Term),
        targets: Default::default(),
        privileged: false,
    })
}

fn scan(id: u64) -> Command {
    Command::StringScan {
        scan: ScanId(id),
        key: ProcessKey {
            start_ticks: 1,
            boot_id: BootId(7),
            pid: 10,
        },
        opts: StringScanOpts::default(),
    }
}

fn is_command(msg: &ClientMsg, f: impl Fn(&Command) -> bool) -> bool {
    matches!(msg, ClientMsg::Command(cmd) if f(cmd))
}

#[test]
fn snapshot_installed_before_wake_and_ack() {
    let (client, conns) = client();
    let steps = client.observe();
    let wake = client.wake();
    assert_eq!(client.latest().sequence, 0);
    assert_eq!(client.generation(), 0);
    let mut server = Server::connect(&conns, "home", 1);

    let (first, base) = server.publish(&snapshot(1, 100));
    assert_eq!(base, 0);
    // The Ack comes after the install: the snapshot is there when the server reads it.
    assert_eq!(server.ack().0, first);
    let latest = client.latest();
    assert_eq!((latest.sequence, latest.system.boot_time_s), (1, 100));
    assert!(wake.try_recv().is_ok(), "wake token sent before the Ack");
    assert_eq!(client.generation(), 1);
    assert_eq!(client.status(), LinkStatus::Connected);
    assert_eq!(&*client.host().unwrap().host_name, "home");
    let mut order = Vec::new();
    wait_step("the Ack written", &steps, |s| {
        order.push(s.clone());
        (*s == Observed::AckWritten(first)).then_some(())
    });
    assert_eq!(
        order,
        [
            Observed::SnapshotInstalled {
                generation: 1,
                frame: first,
            },
            Observed::Generation(1),
            Observed::AckQueued(first),
            Observed::AckWritten(first),
        ]
    );

    // The next frame is a delta against the acknowledged one.
    let (second, base) = server.publish(&snapshot(2, 101));
    assert_eq!(base, first);
    assert_eq!(server.ack().0, second);
    let latest = client.latest();
    assert_eq!((latest.sequence, latest.system.boot_time_s), (2, 101));
    assert!(wake.try_recv().is_ok());
    assert_eq!(client.generation(), 1);
}

/// Lets a test hold every write to the server.
#[derive(Default)]
struct Gate {
    closed: Mutex<bool>,
    opened: Condvar,
    /// Writes waiting for the gate.
    waiting: AtomicU32,
}

impl Gate {
    fn set(&self, closed: bool) {
        *self.closed.lock().unwrap() = closed;
        self.opened.notify_all();
    }
}

struct GatedWriter {
    inner: UnixStream,
    gate: Arc<Gate>,
}

impl Write for GatedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut closed = self.gate.closed.lock().unwrap();
        if *closed {
            self.gate.waiting.fetch_add(1, Ordering::SeqCst);
            while *closed {
                closed = self.gate.opened.wait(closed).unwrap();
            }
            self.gate.waiting.fetch_sub(1, Ordering::SeqCst);
        }
        drop(closed);
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Connects a server whose reads of the client's writes pass through `Gate`, and installs its
/// first snapshot.
fn gated_server(conns: &mpsc::Sender<Connection>) -> (Server, Arc<Gate>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let gate = Arc::new(Gate::default());
    let mut conn = Connection::unix(theirs.try_clone().unwrap()).unwrap();
    conn.writer = Box::new(GatedWriter {
        inner: theirs,
        gate: Arc::clone(&gate),
    });
    conns.send(conn).unwrap();
    let mut server = Server::accept(ours, "home", 1);
    server.publish(&snapshot(1, 100));
    server.ack();
    (server, gate)
}

#[test]
fn full_queue_is_busy_and_ack_goes_first() {
    let (client, conns) = client();
    let steps = client.observe();
    assert_eq!(
        client.send(Command::ResetBaselines),
        Err(CommandError::EngineStopped)
    );

    let (mut server, gate) = gated_server(&conns);

    // The writer takes the first command and waits at the gate with it.
    gate.set(true);
    client.send(Command::SetupStatus).unwrap();
    wait_for("the writer at the gate", || {
        (gate.waiting.load(Ordering::SeqCst) == 1).then_some(())
    });
    for _ in 0..64 {
        client.send(Command::ResetBaselines).unwrap();
    }
    assert_eq!(client.send(action(1)), Err(CommandError::Busy));

    // An Ack travels on the control path, ahead of the 64 queued commands. The gate opens only
    // once it waits there. `AckQueued` is reported just before the push, with the client's state
    // lock held until the push is done; `status` takes that lock, so the Ack is queued once it
    // returns.
    let (frame, _) = server.publish(&snapshot(2, 101));
    wait_step("the Ack queued", &steps, |s| {
        (*s == Observed::AckQueued(frame)).then_some(())
    });
    assert_eq!(client.status(), LinkStatus::Connected);
    gate.set(false);
    assert!(is_command(&server.recv(), |c| matches!(
        c,
        Command::SetupStatus
    )));
    assert!(matches!(server.recv(), ClientMsg::Ack { frame: f } if f == frame));
    for _ in 0..64 {
        assert!(is_command(&server.recv(), |c| matches!(
            c,
            Command::ResetBaselines
        )));
    }
    // The refused action was never counted: a drop ends nothing for it.
    drop(server);
    wait_step("the session end", &steps, |s| {
        (*s == Observed::SessionEnded(1)).then_some(())
    });
    assert_eq!(
        client.send(Command::ResetBaselines),
        Err(CommandError::EngineStopped)
    );
    assert!(client.request_events().try_recv().is_err());
}

#[test]
fn drop_during_action_and_scan_ends_each_once() {
    let (client, conns) = client();
    let events = client.action_events();
    let ends = client.request_events();
    let mut server = Server::connect(&conns, "home", 1);
    server.publish(&snapshot(1, 100));
    server.ack();

    client.send(action(7)).unwrap();
    client.send(action(8)).unwrap();
    client.send(scan(3)).unwrap();
    for _ in 0..3 {
        assert!(matches!(server.recv(), ClientMsg::Command(_)));
    }
    // Action 8 finishes before the drop.
    server.send(&ServerMsg::Action(ActionEvent {
        id: ActionId(8),
        target: None,
        state: ActionState::Succeeded,
    }));
    server.send(&ServerMsg::Request(RequestEvent {
        kind: IdKind::Action,
        id: 8,
        end: RequestEnd::Done,
    }));
    let done = recv("the end of action 8", &ends);
    assert_eq!(done.end, RequestEnd::Done);
    drop(server);

    let first = recv("action 8's summary", &events);
    assert_eq!(first.id, ActionId(8));
    let lost = recv("action 7's summary", &events);
    assert_eq!(lost.id, ActionId(7));
    assert_eq!(lost.target, None);
    assert_eq!(
        lost.state,
        ActionState::OutcomeUnknown(Arc::from("connection to home lost"))
    );
    let mut rest = vec![recv("a lost end", &ends), recv("a lost end", &ends)];
    rest.sort_by_key(|e| (e.kind == IdKind::Scan, e.id));
    assert_eq!(
        rest,
        [
            RequestEvent {
                kind: IdKind::Action,
                id: 7,
                end: RequestEnd::Lost,
            },
            RequestEvent {
                kind: IdKind::Scan,
                id: 3,
                end: RequestEnd::Lost,
            },
        ]
    );
    assert_eq!(
        client.send(Command::ResetBaselines),
        Err(CommandError::EngineStopped)
    );

    // Commands are not replayed, and late ends from the next session are not passed on.
    let mut server = Server::connect(&conns, "home", 1);
    for (kind, id) in [(IdKind::Scan, 3), (IdKind::Action, 7), (IdKind::Action, 8)] {
        server.send(&ServerMsg::Request(RequestEvent {
            kind,
            id,
            end: RequestEnd::Done,
        }));
    }
    server.publish(&snapshot(1, 100));
    let (_, before) = server.ack();
    assert!(before.is_empty(), "nothing replayed: {before:?}");
    assert!(ends.try_recv().is_err());
    assert!(events.try_recv().is_err());
}

#[test]
fn host_settings_come_in_the_snapshot_and_each_write_gets_its_reply() {
    let (client, conns) = client();
    assert_eq!(
        client.latest().host_settings.rev,
        0,
        "nothing read before the first snapshot"
    );
    assert!(matches!(
        client.set_host_settings(0, 1, HostSettingsChanges::default()),
        Err(CommandError::EngineStopped)
    ));
    let mut server = Server::connect(&conns, "home", 1);
    let mut snap = snapshot(1, 100);
    snap.host_settings = Arc::new(HostSettings {
        rev: 3,
        ..HostSettings::default()
    });
    server.publish(&snap);
    server.ack();
    assert_eq!(client.latest().host_settings.rev, 3);

    let changes = HostSettingsChanges {
        interval_ms: Some(2000),
        ..HostSettingsChanges::default()
    };
    // A write tagged with another session's generation is refused and never sent: its
    // channel is closed, and the next message the server reads is the first write below.
    let session = client.generation();
    let refused = client
        .set_host_settings(session + 1, 3, changes.clone())
        .unwrap();
    assert!(refused.is_closed());
    let first = client
        .set_host_settings(session, 3, changes.clone())
        .unwrap();
    let second = client
        .set_host_settings(session, 3, changes.clone())
        .unwrap();
    for _ in 0..2 {
        assert!(matches!(
            server.recv(),
            ClientMsg::SetHostSettings { base_rev: 3, changes: ref c } if *c == changes
        ));
    }
    // The server answers in order, so each reply reaches the write it belongs to.
    let current = HostSettings {
        rev: 4,
        ..HostSettings::default()
    };
    server.send(&ServerMsg::SetHostSettings(SetHostSettingsReply::Ack {
        rev: 4,
    }));
    server.send(&ServerMsg::SetHostSettings(
        SetHostSettingsReply::Conflict {
            current: current.clone(),
        },
    ));
    assert_eq!(
        recv("the first reply", &first),
        SetHostSettingsReply::Ack { rev: 4 }
    );
    assert_eq!(
        recv("the second reply", &second),
        SetHostSettingsReply::Conflict { current }
    );

    // A write the connection drops before its reply ends with its channel closed.
    let third = client.set_host_settings(session, 4, changes).unwrap();
    assert!(matches!(server.recv(), ClientMsg::SetHostSettings { .. }));
    drop(server);
    wait_for("the third channel closed", || {
        third.is_closed().then_some(())
    });
    assert!(third.try_recv().is_err());
}

#[test]
fn engine_instance_change_starts_a_new_generation() {
    let (client, conns) = client();
    let steps = client.observe();
    let demand = Demand {
        any_surface_visible: true,
        ..Demand::default()
    };
    let query = TableQuery {
        generation: 3,
        filter: Arc::from("fire"),
        ..TableQuery::default()
    };
    let mut server = Server::connect(&conns, "home", 1);
    server.publish(&snapshot(5, 100));
    server.ack();
    client.set_demand(demand.clone());
    client.send(Command::SetTableQuery(query.clone())).unwrap();
    assert_eq!(client.generation(), 1);
    drop(server);

    // Losing the connection raises the generation at once (ADR-018 Generations), before any
    // reconnect. The stored snapshot keeps its own, older generation, so the window sees that
    // its session has ended.
    wait_step("the session end", &steps, |s| {
        (*s == Observed::SessionEnded(1)).then_some(())
    });
    assert_eq!(client.generation(), 2);
    let (stored, snap) = client.latest_with_generation();
    assert_eq!((stored, snap.system.boot_time_s), (1, 100));

    let mut server = Server::connect(&conns, "home", 2);
    wait_for("the new instance", || {
        (client.host()?.engine_instance == 2).then_some(())
    });
    // Until the new session's first snapshot the last data stays, with its old generation. The
    // client's generation is the new session's from the moment it opened.
    let (stored, snap) = client.latest_with_generation();
    assert_eq!((stored, snap.system.boot_time_s), (1, 100));
    assert_eq!(client.generation(), 3);
    assert_eq!(client.status(), LinkStatus::Connecting);
    // A host settings write made from the old instance's snapshot is refused, even though that
    // snapshot is still the one shown: the new instance may have the same revision. So is one
    // tagged with the generation of the time between the two connections.
    for old in [1, 2] {
        let refused = client
            .set_host_settings(old, 1, HostSettingsChanges::default())
            .unwrap();
        assert!(refused.is_closed());
    }

    // The session state goes to the new session: demand, then the table query. They are read
    // before the first snapshot is sent, since its Ack may pass them on the control path.
    assert!(matches!(server.recv(), ClientMsg::SetDemand(d) if d == demand));
    assert!(is_command(&server.recv(), |c| matches!(
        c,
        Command::SetTableQuery(q) if *q == query
    )));

    // The new engine's versions start over and reach the same value with other data.
    let (_, base) = server.publish(&snapshot(5, 200));
    assert_eq!(base, 0);
    let (_, before) = server.ack();
    assert!(before.is_empty(), "{before:?}");
    let (stored, latest) = client.latest_with_generation();
    assert_eq!(
        (stored, latest.sequence, latest.system.boot_time_s),
        (3, 2, 200)
    );
    assert_eq!(client.generation(), 3);
    assert_eq!(client.status(), LinkStatus::Connected);
}

#[test]
fn generation_and_snapshot_are_read_together() {
    let (client, conns) = client();
    let client = Arc::new(client);
    let stop = Arc::new(AtomicBool::new(false));
    // The newest generation the reader has read.
    let seen = Arc::new(AtomicU64::new(0));
    // Reads while the client moves to a new engine instance. Each pair must hold that
    // generation's own data, or the hub would install old data under the new generation.
    let reader = {
        let client = Arc::clone(&client);
        let stop = Arc::clone(&stop);
        let seen = Arc::clone(&seen);
        std::thread::spawn(move || {
            let mut newest = 0;
            while !stop.load(Ordering::Acquire) {
                let (generation, snap) = client.latest_with_generation();
                let expected = match generation {
                    0 => 0,
                    1 => 100,
                    // 2 is the generation between the two connections, which no snapshot has.
                    3 => 200,
                    other => panic!("generation {other}"),
                };
                assert_eq!(snap.system.boot_time_s, expected, "generation {generation}");
                newest = newest.max(generation);
                seen.store(newest, Ordering::Release);
            }
            newest
        })
    };
    let mut server = Server::connect(&conns, "home", 1);
    server.publish(&snapshot(5, 100));
    server.ack();
    drop(server);
    let mut server = Server::connect(&conns, "home", 2);
    server.publish(&snapshot(5, 200));
    server.ack();
    // The reader stops only after it has read generation 3 itself. If it panicked, the join
    // below passes its message on.
    wait_for("the reader to read generation 3", || {
        (seen.load(Ordering::Acquire) == 3 || reader.is_finished()).then_some(())
    });
    stop.store(true, Ordering::Release);
    assert_eq!(reader.join().unwrap(), 3);
    assert_eq!(client.generation(), 3);
}

#[test]
fn action_summary_survives_a_full_event_queue() {
    let (client, conns) = client();
    let events = client.action_events();
    let ends = client.request_events();
    let mut server = Server::connect(&conns, "home", 1);
    server.publish(&snapshot(1, 100));
    server.ack();
    client.send(action(7)).unwrap();
    assert!(matches!(server.recv(), ClientMsg::Command(_)));
    // The UI reads nothing while more progress arrives than the queue holds.
    for _ in 0..ACTION_EVENTS + 10 {
        server.send(&ServerMsg::Action(ActionEvent {
            id: ActionId(7),
            target: None,
            state: ActionState::Started,
        }));
    }
    // Messages are read in order: once this snapshot is acknowledged, all progress was read.
    server.publish(&snapshot(2, 101));
    server.ack();
    assert_eq!(events.len(), ACTION_EVENTS);
    drop(server);

    let end = recv("the lost end", &ends);
    assert_eq!(
        (end.kind, end.id, end.end),
        (IdKind::Action, 7, RequestEnd::Lost)
    );
    let mut all = Vec::new();
    while let Ok(ev) = events.try_recv() {
        all.push(ev);
    }
    // Only progress was dropped: the summary is the last event.
    assert_eq!(all.len(), ACTION_EVENTS + 1);
    assert_eq!(
        all.last().unwrap().state,
        ActionState::OutcomeUnknown(Arc::from("connection to home lost"))
    );
}

#[test]
fn journal_close_before_its_open_sends_neither() {
    let (client, conns) = client();
    let (mut server, gate) = gated_server(&conns);
    let query = JournalQuery {
        unit: UnitRef {
            manager: Manager::User,
            name: Arc::from("a.service"),
        },
        follow: true,
    };
    // The writer waits at the gate with a command, so the open stays in the command queue.
    gate.set(true);
    client.send(Command::SetupStatus).unwrap();
    wait_for("the writer at the gate", || {
        (gate.waiting.load(Ordering::SeqCst) == 1).then_some(())
    });
    let handle = client.journal(query.clone());
    let events = handle.events();
    drop(handle);
    // The stream's events close when its close is queued on the control path.
    wait_for("the close to be queued", || {
        events.is_closed().then_some(())
    });
    client.send(Command::ResetBaselines).unwrap();
    gate.set(false);
    assert!(is_command(&server.recv(), |c| matches!(
        c,
        Command::SetupStatus
    )));
    let next = server.recv();
    assert!(
        is_command(&next, |c| matches!(c, Command::ResetBaselines)),
        "neither open nor close of stream 1 is sent: {next:?}"
    );

    // The next stream opens as usual.
    let _handle = client.journal(query);
    assert!(matches!(
        server.recv(),
        ClientMsg::JournalOpen {
            stream: StreamId(2),
            ..
        }
    ));
}

#[test]
fn journal_close_on_handle_drop() {
    let (client, conns) = client();
    let query = JournalQuery {
        unit: UnitRef {
            manager: Manager::User,
            name: Arc::from("a.service"),
        },
        follow: true,
    };
    // While disconnected the handle's events are closed at once.
    assert!(client.journal(query.clone()).events().is_closed());

    let mut server = Server::connect(&conns, "home", 1);
    server.publish(&snapshot(1, 100));
    server.ack();
    let handle = client.journal(query.clone());
    assert!(matches!(
        server.recv(),
        ClientMsg::JournalOpen { stream: StreamId(1), query: q } if q == query
    ));
    server.send(&ServerMsg::Journal {
        stream: StreamId(1),
        event: JournalEvent::Access(JournalAccess::OwnOnly),
    });
    assert!(matches!(
        recv("the journal event", &handle.events()),
        JournalEvent::Access(JournalAccess::OwnOnly)
    ));
    handle.set_follow(false);
    assert!(matches!(
        server.recv(),
        ClientMsg::JournalCtl {
            stream: StreamId(1),
            ..
        }
    ));
    drop(handle);
    assert!(matches!(
        server.recv(),
        ClientMsg::JournalClose {
            stream: StreamId(1)
        }
    ));

    // A stream still open when the connection drops ends with it.
    let handle = client.journal(query);
    assert!(matches!(
        server.recv(),
        ClientMsg::JournalOpen {
            stream: StreamId(2),
            ..
        }
    ));
    drop(server);
    let events = handle.events();
    wait_for("the stream to close", || events.is_closed().then_some(()));
}

/// A version older than any build with proto 2: 1.1.0 was the first release.
const OLD: &str = "1.1.0";

/// What a fake engine of another version saw and logged.
#[derive(Default)]
struct Attempts {
    /// When each connection was handed out.
    connects: Mutex<Vec<Instant>>,
    /// Each reason passed to `on_failed`.
    logged: Mutex<Vec<String>>,
}

/// A client whose every connection goes to a fake engine thread that reads the `Hello`, writes
/// `answer`, then stops writing and reads until the client closes, so it never closes on bytes
/// it has not read. Backoff 50 ms, then 200 ms.
fn client_of(answer: fn() -> Vec<u8>) -> (RemoteClient, Arc<Attempts>) {
    let attempts = Arc::new(Attempts::default());
    let seen = Arc::clone(&attempts);
    let connector = move || {
        seen.connects.lock().unwrap().push(Instant::now());
        let (mut ours, theirs) = UnixStream::pair()?;
        std::thread::spawn(move || {
            ours.set_read_timeout(Some(TIMEOUT)).unwrap();
            let frames = FrameReader::new().unwrap();
            if frames.read_frame(&mut ours).is_err() {
                return;
            }
            let _ = ours.write_all(&answer());
            let _ = ours.shutdown(std::net::Shutdown::Write);
            let _ = io::copy(&mut ours, &mut io::sink());
        });
        Connection::unix(theirs)
    };
    let logged = Arc::clone(&attempts);
    let config = ClientConfig {
        hello: HelloTail {
            pid: 4242,
            app_id: Arc::from("io.github.oysteinkrog.Tasklens"),
            bridge: false,
            want: Want { snapshots: true },
        },
        backoff: vec![Duration::from_millis(50), Duration::from_millis(200)],
        host: Arc::from("home"),
        on_failed: FailureLog(Arc::new(move |why: &str| {
            logged.logged.lock().unwrap().push(why.to_owned());
        })),
    };
    (RemoteClient::start(connector, config).unwrap(), attempts)
}

/// A `Welcome` from an engine on this proto with app version `version`.
fn welcome_bytes(version: &str) -> Vec<u8> {
    let mut out = Vec::new();
    encode_welcome(
        &Welcome {
            prefix: BootPrefix {
                proto: PROTO,
                app_version: Arc::from(version),
                flags: 0,
            },
            tail: Some(HostIdentity {
                host_name: Arc::from("home"),
                machine_id: Arc::from("m1"),
                boot_id: BootId(7),
                engine_instance: 1,
            }),
        },
        &mut out,
    )
    .unwrap();
    out
}

/// Waits for `n` connections; then attempt `n - 1` has ended.
fn wait_connects(attempts: &Attempts, n: usize) -> Vec<Instant> {
    wait_for(&format!("{n} connections"), || {
        let connects = attempts.connects.lock().unwrap();
        (connects.len() >= n).then(|| connects.clone())
    })
}

/// Waits for a `Failed` status and returns its reason. `Connected` fails the test.
fn wait_failed(client: &RemoteClient) -> String {
    wait_for("a failed attempt", || match client.status() {
        LinkStatus::Failed(why) => Some(why.to_string()),
        LinkStatus::Connected | LinkStatus::Incompatible { .. } => {
            panic!("expected a transport or session failure")
        }
        LinkStatus::Connecting => None,
    })
}

/// A protocol mismatch uses the last backoff step from the first refusal.
#[test]
fn older_engine_refused_names_both_versions() {
    let (client, attempts) = client_of(|| {
        let mut out = Vec::new();
        encode_refused(
            &Refused {
                prefix: BootPrefix {
                    proto: 1,
                    app_version: Arc::from(OLD),
                    flags: 0,
                },
                reason: RefuseReason::Proto,
                text: Arc::from("the engine runs tasklens 1.1.0 (protocol 1)"),
            },
            &mut out,
        )
        .unwrap();
        out
    });
    let times = wait_connects(&attempts, 4);
    assert!(
        times
            .windows(2)
            .all(|pair| pair[1] - pair[0] >= Duration::from_millis(200))
    );
    let (engine, needs) = wait_for("protocol mismatch", || match client.status() {
        LinkStatus::Incompatible { engine, needs } => Some((engine, needs)),
        _ => None,
    });
    assert_eq!((&*engine.app_version, engine.proto, needs), (OLD, 1, PROTO));
    assert_eq!(attempts.logged.lock().unwrap().len(), 1);
    assert!(client.host().is_none());
}

/// An engine of another version on the same proto, as 1.5.7 and 1.5.8 both sent proto 1: the
/// handshake passes and the first frame does not decode. That is a failed attempt with both
/// versions named, never `Connected`.
#[test]
fn same_proto_bad_first_frame_is_failed_not_connecting() {
    let (client, attempts) = client_of(|| {
        let mut out = welcome_bytes(OLD);
        // A valid header and a payload that is no `ServerMsg`: the variant number overflows.
        let junk = [0xffu8; 16];
        out.extend_from_slice(&FrameHeader::plain(PROTO, junk.len() as u32).to_bytes());
        out.extend_from_slice(&junk);
        out
    });
    let steps = client.observe();
    let want = mismatch_text("home", OLD);
    assert_eq!(wait_failed(&client), want);
    wait_connects(&attempts, 3);
    assert_eq!(wait_failed(&client), want);
    assert_eq!(*attempts.logged.lock().unwrap(), vec![want]);
    while let Ok(step) = steps.try_recv() {
        assert!(
            !matches!(
                step,
                Observed::SnapshotInstalled { .. } | Observed::Generation(_)
            ),
            "{step:?}"
        );
    }
}

/// A session that ends before its first snapshot does not reset the backoff: after the first
/// 50 ms wait every wait is 200 ms. The reason says the engine closed the connection.
#[test]
fn failed_session_keeps_backoff() {
    let (client, attempts) = client_of(|| welcome_bytes(APP_VERSION));
    let connects = wait_connects(&attempts, 4);
    for gap in [connects[2] - connects[1], connects[3] - connects[2]] {
        assert!(
            gap >= Duration::from_millis(200),
            "reconnected after {gap:?}"
        );
    }
    assert_eq!(wait_failed(&client), "home closed the connection");
    assert_eq!(
        *attempts.logged.lock().unwrap(),
        vec!["home closed the connection".to_owned()]
    );
}

#[test]
fn silent_engine_fails_the_attempt_at_the_welcome_deadline() {
    // The engine reads the `Hello` and then answers nothing, without closing the stream.
    let (keep_tx, keep_rx) = mpsc::channel::<UnixStream>();
    let keep = Mutex::new(keep_tx);
    let connector = move || {
        let (mut ours, theirs) = UnixStream::pair()?;
        ours.set_read_timeout(Some(TIMEOUT)).unwrap();
        let held = ours.try_clone()?;
        std::thread::spawn(move || {
            let _ = FrameReader::new().unwrap().read_frame(&mut ours);
        });
        keep.lock().unwrap().send(held).unwrap();
        Connection::unix(theirs)
    };
    let config = ClientConfig {
        hello: HelloTail {
            pid: 4242,
            app_id: Arc::from("io.github.oysteinkrog.Tasklens"),
            bridge: false,
            want: Want { snapshots: true },
        },
        backoff: vec![Duration::from_secs(60)],
        host: Arc::from("home"),
        on_failed: FailureLog::default(),
    };
    let started = Instant::now();
    let client =
        RemoteClient::start_with_welcome_deadline(connector, config, Duration::from_millis(200))
            .unwrap();
    let why = wait_failed(&client);
    assert_eq!(why, "home did not answer within 0.2 s");
    assert!(started.elapsed() >= Duration::from_millis(200));
    // The engine's end is still open: only the deadline ended the attempt.
    let held = keep_rx.recv().unwrap();
    drop(held);
}

#[test]
fn action_events_pass_only_for_open_actions() {
    let (client, conns) = client();
    let events = client.action_events();
    let ends = client.request_events();
    let mut server = Server::connect(&conns, "home", 1);
    server.publish(&snapshot(1, 100));
    server.ack();
    let event = |id: u64, state: ActionState| {
        ServerMsg::Action(ActionEvent {
            id: ActionId(id),
            target: None,
            state,
        })
    };
    // Final states for an action this client never sent: far more than the queue holds.
    for _ in 0..ACTION_EVENTS * 4 {
        server.send(&event(99, ActionState::Succeeded));
    }
    // A targetless action has one final state: its summary. Repeats of it are dropped.
    client.send(action(7)).unwrap();
    assert!(matches!(server.recv(), ClientMsg::Command(_)));
    server.send(&event(7, ActionState::Started));
    for _ in 0..10 {
        server.send(&event(7, ActionState::Succeeded));
    }
    server.send(&ServerMsg::Request(RequestEvent {
        kind: IdKind::Action,
        id: 7,
        end: RequestEnd::Done,
    }));
    // After its end the action is closed: nothing for it passes.
    server.send(&event(7, ActionState::Started));
    server.send(&event(7, ActionState::Succeeded));
    // Messages are read in order: once this snapshot is acknowledged, all events were read.
    server.publish(&snapshot(2, 101));
    server.ack();

    let mut all = Vec::new();
    while let Ok(ev) = events.try_recv() {
        all.push((ev.id.0, ev.state));
    }
    assert_eq!(
        all,
        vec![(7, ActionState::Started), (7, ActionState::Succeeded)]
    );
    let end = recv("the action's end", &ends);
    assert_eq!(
        (end.kind, end.id, end.end),
        (IdKind::Action, 7, RequestEnd::Done)
    );
}

/// A server with one journal stream open; the handle's events are not read yet.
fn open_journal() -> (RemoteClient, Server, tl_model::journal::JournalHandle) {
    let (client, conns) = client();
    let mut server = Server::connect(&conns, "home", 1);
    server.publish(&snapshot(1, 100));
    server.ack();
    let handle = client.journal(JournalQuery {
        unit: UnitRef {
            manager: Manager::User,
            name: Arc::from("a.service"),
        },
        follow: true,
    });
    assert!(matches!(
        server.recv(),
        ClientMsg::JournalOpen {
            stream: StreamId(1),
            ..
        }
    ));
    (client, server, handle)
}

fn batch() -> JournalEvent {
    JournalEvent::Batch {
        entries: Arc::from([]),
        older: false,
        exhausted: false,
    }
}

fn journal(event: JournalEvent) -> ServerMsg {
    ServerMsg::Journal {
        stream: StreamId(1),
        event,
    }
}

#[test]
fn journal_error_reaches_a_full_queue() {
    let (client, mut server, handle) = open_journal();
    // The UI reads nothing while the server fills its queue and then ends the stream.
    for _ in 0..JOURNAL_EVENTS {
        server.send(&journal(batch()));
    }
    server.send(&journal(JournalEvent::Error(JournalError::Overflow)));
    // Messages are read in order: once this snapshot is acknowledged, all events were read.
    let sent = server.settle(&client, &snapshot(2, 101));
    // The server stopped the stream: the client closes it there, once.
    assert!(
        matches!(
            sent.as_slice(),
            [ClientMsg::JournalClose {
                stream: StreamId(1)
            }]
        ),
        "{sent:?}"
    );

    let events = handle.events();
    for _ in 0..JOURNAL_EVENTS {
        assert!(matches!(events.try_recv(), Ok(JournalEvent::Batch { .. })));
    }
    assert!(matches!(
        events.try_recv(),
        Ok(JournalEvent::Error(JournalError::Overflow))
    ));
    // The error is the stream's last event, although the UI keeps the handle.
    assert!(events.is_closed() && events.is_empty());
}

#[test]
fn journal_error_other_than_overflow_keeps_the_stream() {
    let (client, mut server, handle) = open_journal();
    // A page that timed out: the engine reports it and the stream goes on.
    server.send(&journal(JournalEvent::Error(JournalError::Timeout)));
    server.send(&journal(batch()));
    let sent = server.settle(&client, &snapshot(2, 101));
    assert!(sent.is_empty(), "the client closes nothing: {sent:?}");
    let events = handle.events();
    assert!(matches!(
        events.try_recv(),
        Ok(JournalEvent::Error(JournalError::Timeout))
    ));
    assert!(matches!(events.try_recv(), Ok(JournalEvent::Batch { .. })));
    assert!(!events.is_closed());

    // Such an error does not take the place kept for the Overflow: with the queue full it ends
    // the stream like a batch would, and the UI still gets the Overflow.
    for _ in 0..JOURNAL_EVENTS {
        server.send(&journal(batch()));
    }
    server.send(&journal(JournalEvent::Error(JournalError::Timeout)));
    let sent = server.settle(&client, &snapshot(3, 102));
    assert!(
        matches!(
            sent.as_slice(),
            [ClientMsg::JournalClose {
                stream: StreamId(1)
            }]
        ),
        "{sent:?}"
    );
    for _ in 0..JOURNAL_EVENTS {
        assert!(matches!(events.try_recv(), Ok(JournalEvent::Batch { .. })));
    }
    assert!(matches!(
        events.try_recv(),
        Ok(JournalEvent::Error(JournalError::Overflow))
    ));
    assert!(events.is_closed() && events.is_empty());
}

#[test]
fn journal_overflow_ends_the_stream_with_an_error() {
    let (client, mut server, handle) = open_journal();
    // One batch more than the UI's queue holds, then more that must not arrive.
    for _ in 0..JOURNAL_EVENTS + 5 {
        server.send(&journal(batch()));
    }
    server.send(&journal(JournalEvent::Error(JournalError::Timeout)));
    let sent = server.settle(&client, &snapshot(2, 101));
    // The client ends the stream on the server once.
    assert!(
        matches!(
            sent.as_slice(),
            [ClientMsg::JournalClose {
                stream: StreamId(1)
            }]
        ),
        "{sent:?}"
    );

    let events = handle.events();
    for _ in 0..JOURNAL_EVENTS {
        assert!(matches!(events.try_recv(), Ok(JournalEvent::Batch { .. })));
    }
    // The UI learns that batches were lost, and the stream is over.
    assert!(matches!(
        events.try_recv(),
        Ok(JournalEvent::Error(JournalError::Overflow))
    ));
    assert!(events.is_closed() && events.is_empty());
    // Dropping the handle sends no second close.
    drop(handle);
    server.send(&journal(batch()));
    let sent = server.settle(&client, &snapshot(3, 102));
    assert!(sent.is_empty(), "{sent:?}");
}

#[test]
fn unwritten_acks_keep_only_the_newest() {
    let (client, conns) = client();
    let steps = client.observe();
    let (mut server, gate) = gated_server(&conns);
    // The writer takes a command and waits at the gate with it, as if the engine read nothing.
    gate.set(true);
    client.send(Command::SetupStatus).unwrap();
    wait_for("the writer at the gate", || {
        (gate.waiting.load(Ordering::SeqCst) == 1).then_some(())
    });
    // The engine sends frame after frame without waiting for their Acks.
    for frame in 10..=40 {
        let built = tl_remote::delta::encode(None, &snapshot(frame, 100), frame);
        server.send(&ServerMsg::Snapshot(Box::new(built)));
    }
    wait_step("the last Ack queued", &steps, |s| {
        (*s == Observed::AckQueued(40)).then_some(())
    });
    assert_eq!(client.status(), LinkStatus::Connected);
    client.send(Command::ResetBaselines).unwrap();
    gate.set(false);
    assert!(is_command(&server.recv(), |c| matches!(
        c,
        Command::SetupStatus
    )));
    // One Ack, for the newest frame, and then the next command: the older Acks were replaced.
    assert!(matches!(server.recv(), ClientMsg::Ack { frame: 40 }));
    assert!(is_command(&server.recv(), |c| matches!(
        c,
        Command::ResetBaselines
    )));
}

#[test]
fn journal_forwarder_ends_with_its_session() {
    let (client, server, handle) = open_journal();
    let steps = client.observe();
    // The connection drops while the UI keeps the handle.
    drop(server);
    wait_step("the stream's forwarder to end", &steps, |s| {
        (*s == Observed::JournalForwarderEnded(StreamId(1))).then_some(())
    });
    let events = handle.events();
    wait_for("the stream to close", || events.is_closed().then_some(()));
    // The handle outlived its forwarder: a control from it is dropped.
    handle.set_follow(false);
}

#[test]
fn repeated_finals_for_one_target_leave_the_others_room() {
    let (client, conns) = client();
    let events = client.action_events();
    let mut server = Server::connect(&conns, "home", 1);
    server.publish(&snapshot(1, 100));
    server.ack();
    let target = |pid: u32| {
        ActionTarget::Process(ProcessKey {
            start_ticks: 1,
            boot_id: BootId(7),
            pid,
        })
    };
    client
        .send(Command::Action(ActionRequest {
            id: ActionId(8),
            kind: ActionKind::Signal(Signal::Term),
            targets: [target(10), target(11)].into_iter().collect(),
            privileged: false,
        }))
        .unwrap();
    assert!(matches!(server.recv(), ClientMsg::Command(_)));
    let event = |target: Option<u16>| {
        ServerMsg::Action(ActionEvent {
            id: ActionId(8),
            target,
            state: ActionState::Succeeded,
        })
    };
    // Target 0 ends three times, an index past the targets once, then target 1 and the
    // summary, which also comes twice.
    for _ in 0..3 {
        server.send(&event(Some(0)));
    }
    server.send(&event(Some(2)));
    server.send(&event(Some(1)));
    server.send(&event(None));
    server.send(&event(None));
    // Messages are read in order: once this snapshot is acknowledged, all events were read.
    server.publish(&snapshot(2, 101));
    server.ack();

    let mut all = Vec::new();
    while let Ok(ev) = events.try_recv() {
        all.push(ev.target);
    }
    assert_eq!(all, vec![Some(0), Some(1), None]);
}

fn fleet_sample() -> tl_model::fleet::FleetSnapshot {
    use tl_model::fleet::*;
    FleetSnapshot {
        header: tl_model::snapshot::ComponentHeader {
            version: 1,
            ..Default::default()
        },
        engine_instance: 1,
        machine_id: Arc::from("m1"),
        boot_id: BootId(7),
        sample_ns: 150,
        cpu_pct: Some(12.0),
        ram_total_bytes: Some(1024),
        ram_used_bytes: Some(700),
        ram_available_bytes: Some(324),
        installed_count: Some(1),
        inventory_complete: true,
        devices: Arc::from([FleetGpu {
            key: Arc::from("pci:1"),
            index: tl_model::ids::DeviceIdx(9),
            label: Arc::from("Discrete GPU"),
            utilization_pct: None,
            memory_kind: MemoryKind::Dedicated,
            vram_used_bytes: Some(17),
            vram_total_bytes: Some(32),
        }]),
        health: Some(Arc::new(FleetHealth {
            tone: FleetTone::Hot,
            since_ns: 120,
            rules: Arc::from([FleetRule {
                source: RuleSource::GpuThrottle,
                device_key: Some(Arc::from("pci:1")),
                tone: FleetTone::Hot,
                value: RuleValue::Flag(true),
                since_ns: 120,
            }]),
            coverage: Arc::from([(RuleSource::Cpu, None)]),
            window_complete: false,
            cpu_max_pct: Some(40.0),
            gpu_max_pct: Arc::from([(Arc::from("pci:1"), None)]),
        })),
        units: Some(Arc::new(FleetUnits {
            workload_units: FleetDemand::default().workload_units,
            sample_ns: 100,
            total_matches: Some(1),
            active: Arc::from([FleetUnit {
                name: Arc::from("job-123.service"),
                slice: Arc::from("builds.slice"),
                active_since_ns: 50,
                cpu_time_ns: None,
            }]),
        })),
    }
}

fn fleet_server(to: &mpsc::Sender<Connection>, hidden: u32) -> Server {
    let (stream, theirs) = UnixStream::pair().unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    to.send(Connection::unix(theirs).unwrap()).unwrap();
    let mut frames = FrameReader::new().unwrap();
    frames.hide_capabilities(hidden);
    let mut writer = FrameWriter::new().unwrap();
    let (_, (), caps) = tl_remote::server::handshake(
        &mut &stream,
        &mut stream.try_clone().unwrap(),
        &frames,
        |_| {
            Ok((
                HostIdentity {
                    host_name: Arc::from("home"),
                    machine_id: Arc::from("m1"),
                    boot_id: BootId(7),
                    engine_instance: 1,
                },
                (),
            ))
        },
    )
    .unwrap();
    frames.capabilities = caps;
    writer.capabilities = caps;
    Server {
        stream,
        frames,
        writer,
        encoder: DeltaEncoder::with_capabilities(tl_remote::delta::FRAME_LIMIT, caps),
    }
}

#[test]
fn fleet_reconnect_renegotiates_and_replays_demand() {
    use tl_model::remote_proto::Capabilities;
    let (client, conns) = client();
    let requested = Demand {
        fleet: Some(Default::default()),
        ..Default::default()
    };
    client.set_demand(requested.clone());
    let mut snap = snapshot(1, 100);
    snap.fleet = Some(Arc::new(fleet_sample()));
    for flags in [14, 0, 2, 6, 10, 4, 8, 12, 14] {
        let mut server = fleet_server(&conns, !flags);
        let caps = Capabilities::ALL.negotiate(flags);
        assert_eq!(caps.flags(), if flags & 2 == 0 { 0 } else { flags });
        let ClientMsg::SetDemand(d) = server.recv() else {
            panic!("expected demand")
        };
        assert_eq!(client.capabilities(), caps);
        assert_eq!(d.fleet.is_some(), caps.fleet_summary_v1());
        if let Some(f) = d.fleet {
            assert_eq!(f.for_minutes, 15);
            assert_eq!(!f.workload_units.is_empty(), caps.fleet_units_v1());
        }
        assert_eq!(server.publish(&snap), (1, 0));
        server.ack();
        let latest = client.latest();
        assert_eq!(latest.fleet.is_some(), caps.fleet_summary_v1());
        if let Some(f) = &latest.fleet {
            assert_eq!(f.health.is_some(), caps.fleet_health_v1());
            assert_eq!(f.units.is_some(), caps.fleet_units_v1());
        }
    }
}

#[test]
fn fleet_full_delta_withdrawal_and_restoration() {
    use tl_model::snapshot::ComponentMask;
    let (client, conns) = client();
    let mut server = fleet_server(&conns, 0);
    let mut snap = snapshot(1, 100);
    let mut sample = fleet_sample();
    let mut previous = client.latest();
    for (i, version) in [Some(1), Some(1), Some(2), None, Some(2)]
        .into_iter()
        .enumerate()
    {
        let d = Demand {
            fleet: version.map(|_| Default::default()),
            ..Default::default()
        };
        if matches!(i, 0 | 3 | 4) {
            client.set_demand(d.clone());
            assert!(matches!(server.recv(), ClientMsg::SetDemand(got) if got == d));
        }
        snap.fleet = version.map(|v| {
            sample.header.version = v;
            sample.cpu_pct = Some(v as f32);
            Arc::new(sample.clone())
        });
        assert_eq!(server.publish(&snap), (i as u64 + 1, i as u64));
        server.ack();
        let latest = client.latest();
        assert_eq!(latest.fleet, snap.fleet);
        let changed = latest.changed_since(&previous, &mut Default::default());
        assert_eq!(changed.contains(ComponentMask::FLEET), i != 1);
        if i == 1 {
            assert!(Arc::ptr_eq(
                latest.fleet.as_ref().unwrap(),
                previous.fleet.as_ref().unwrap()
            ));
        }
        previous = latest;
    }
}

#[test]
fn invalid_fleet_demand_keeps_the_live_session_and_replays_the_last_valid_request() {
    let (client, conns) = client();
    let mut server = fleet_server(&conns, 0);
    let valid = Demand {
        fleet: Some(Default::default()),
        ..Default::default()
    };
    client.set_demand(valid.clone());
    assert!(matches!(server.recv(), ClientMsg::SetDemand(d) if d == valid));

    let mut invalid = valid.clone();
    invalid.fleet.as_mut().unwrap().for_minutes = 0;
    client.set_demand(invalid);
    assert!(server.settle(&client, &snapshot(1, 100)).is_empty());
    assert_eq!(client.status(), LinkStatus::Connected);
    drop(server);

    let mut reconnected = fleet_server(&conns, 0);
    assert!(matches!(reconnected.recv(), ClientMsg::SetDemand(d) if d == valid));
}

#[test]
fn fleet_limits_apply_during_deserialization_and_before_transmission() {
    use tl_model::fleet::*;
    use tl_model::remote_proto::{
        Capabilities, HEADER_LEN, ProtoError, decode_payload, encode_message,
    };

    fn rejected(edit: impl FnOnce(&mut FleetSnapshot)) {
        let mut sample = fleet_sample();
        edit(&mut sample);
        // Bypass sender checks. The part itself must reject the input before
        // the connection's semantic checks run.
        let mut raw = Vec::new();
        encode_message(&sample, &mut raw).unwrap();
        assert!(decode_payload::<FleetSnapshot>(&raw[HEADER_LEN..]).is_err());

        let mut snap = snapshot(1, 100);
        snap.fleet = Some(Arc::new(sample));
        let frame = tl_remote::delta::encode(None, &snap, 1);
        assert!(matches!(
            Capabilities::ALL.snapshot_len(&frame),
            Err(ProtoError::InvalidFleet)
        ));
    }

    rejected(|f| f.devices = vec![f.devices[0].clone(); MAX_GPUS + 1].into());
    rejected(|f| {
        let h = Arc::make_mut(f.health.as_mut().unwrap());
        h.rules = vec![h.rules[0].clone(); MAX_HEALTH_ENTRIES + 1].into();
    });
    rejected(|f| {
        let h = Arc::make_mut(f.health.as_mut().unwrap());
        h.coverage = vec![(RuleSource::Cpu, None); MAX_HEALTH_ENTRIES + 1].into();
    });
    rejected(|f| {
        let h = Arc::make_mut(f.health.as_mut().unwrap());
        h.gpu_max_pct = vec![h.gpu_max_pct[0].clone(); MAX_GPUS + 1].into();
    });
    rejected(|f| {
        let units = Arc::make_mut(f.units.as_mut().unwrap());
        units.active = vec![units.active[0].clone(); MAX_UNITS + 1].into();
    });
    rejected(|f| {
        let units = Arc::make_mut(f.units.as_mut().unwrap());
        units.workload_units = vec![units.workload_units[0].clone(); MAX_PAIRS + 1].into();
    });
    rejected(|f| {
        let units = Arc::make_mut(f.units.as_mut().unwrap());
        Arc::make_mut(&mut units.workload_units)[0].1 = "x".repeat(MAX_NAME_BYTES + 1).into();
    });
    let long: Arc<str> = "x".repeat(MAX_DEVICE_BYTES + 1).into();
    rejected(|f| f.machine_id = "x".repeat(MAX_MACHINE_ID_BYTES + 1).into());
    rejected(|f| Arc::make_mut(&mut f.devices)[0].label = long.clone());
    rejected(|f| Arc::make_mut(&mut f.devices)[0].key = long.clone());
    rejected(|f| {
        let h = Arc::make_mut(f.health.as_mut().unwrap());
        Arc::make_mut(&mut h.rules)[0].device_key = Some(long.clone());
    });
    rejected(|f| {
        let h = Arc::make_mut(f.health.as_mut().unwrap());
        Arc::make_mut(&mut h.coverage)[0].1 = Some(long.clone());
    });
    rejected(|f| {
        let h = Arc::make_mut(f.health.as_mut().unwrap());
        Arc::make_mut(&mut h.gpu_max_pct)[0].0 = long.clone();
    });
    rejected(|f| {
        let units = Arc::make_mut(f.units.as_mut().unwrap());
        Arc::make_mut(&mut units.active)[0].name = "ø".repeat(MAX_NAME_BYTES / 2 + 1).into();
    });
    rejected(|f| {
        let units = Arc::make_mut(f.units.as_mut().unwrap());
        Arc::make_mut(&mut units.active)[0].slice = "x".repeat(MAX_NAME_BYTES + 1).into();
    });
}

#[test]
fn fleet_bytes_force_trimming_and_history_returns_after_ack() {
    let (client, conns) = client();
    let mut server = fleet_server(&conns, 0);
    let caps = server.writer.capabilities;
    let mut snap = snapshot(1, 100);
    Arc::make_mut(&mut snap.device_history).boots = (0..512).collect();

    // The full frame fits exactly until the fleet reading arrives.
    let limit = caps
        .snapshot_len(&tl_remote::delta::encode(None, &snap, 1))
        .unwrap();
    let mut without = DeltaEncoder::with_capabilities(limit, caps);
    assert!(!without.next_frame(&snap, 0).unwrap().unwrap().trimmed);
    server.encoder = DeltaEncoder::with_capabilities(limit, caps);
    snap.fleet = Some(Arc::new(fleet_sample()));
    let first = server.encoder.next_frame(&snap, 0).unwrap().unwrap();
    assert!(first.trimmed);
    assert!(first.frame.device_history.is_none() && first.frame.process_series.is_none());
    assert!(caps.snapshot_len(&first.frame).unwrap() <= limit);
    server.send(&ServerMsg::Snapshot(Box::new(first.frame)));
    server.ack();
    let latest = client.latest();
    assert_eq!(latest.fleet, snap.fleet);
    assert!(latest.device_history.boots.is_empty());

    assert_eq!(server.publish(&snap), (2, 1));
    server.ack();
    let latest = client.latest();
    assert_eq!(latest.device_history, snap.device_history);
    assert_eq!(latest.fleet, snap.fleet);
}
