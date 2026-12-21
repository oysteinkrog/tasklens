//! `RemoteClient`: the window's `EngineClient` over the engine protocol (ADR-018 Queues and
//! back-pressure, Identity and reconnects, Journal, Implementation contracts "Reconnect").
//!
//! One connection thread per client connects through a `Connector`, sends `Hello`, reads
//! `Welcome` and then reads the session's messages:
//! - a snapshot frame is applied to the installed snapshot (`delta::apply`), stored with its
//!   session number, and then the wake token is sent with `try_send`. `Ack { frame }` goes out
//!   after that, so the server never builds on a frame the client has not installed;
//! - action events go to `action_events`, request ends to `request_events`, journal batches to
//!   their stream's handle. Only progress (`Started`) is dropped when the UI falls behind. An
//!   action event goes on only while its action is open, and each open action passes at most
//!   one final state per target and one summary, so the engine cannot fill the queue, and
//!   repeats for one target cannot use up another target's place.
//!
//! A journal stream holds `JOURNAL_EVENTS` events for the UI, plus one place kept for its last
//! event, `JournalError::Overflow`, so that error always reaches the UI. A stream ends with it in
//! two cases: the server sends it (the server's queue for the stream was full and the server
//! stopped the stream), or an event comes for a stream the UI is `JOURNAL_EVENTS` behind on, as
//! the in-process engine does. Then the UI gets the error, the events close and `JournalClose`
//! goes to the server, which keeps a stopped stream until that close. Other errors, such as a
//! page that timed out, do not end the stream and wait in the queue like a batch.
//!
//! A writer thread per connection sends what the client queues, in this order: the newest `Ack`;
//! the control path (`JournalClose`), which has no limit, so it works when the command queue is
//! full; the newest demand; then the command queue of `COMMAND_QUEUE` messages. The `Ack` waits in
//! a slot of one: a newer frame's `Ack` replaces one not yet written, so an engine that sends
//! frames and reads nothing cannot grow the client's queue. A conforming engine has one frame in
//! flight, so it never sees the difference. `send` never blocks: a full
//! queue is `Err(Busy)`, no connection is `Err(EngineStopped)`. A `JournalClose` that overtakes
//! its stream's `JournalOpen` is held back by the writer, which then sends neither.
//!
//! A host settings change goes on the command queue too. Its reply is passed to the channel
//! `set_host_settings` returned; the server answers them in order, so the oldest one waiting
//! takes it. When the connection drops, those channels close with no reply.
//!
//! Every action, scan, handle search, eject and history query sent is tracked by `IdKind` and id
//! until its `RequestEvent` arrives. When the connection drops, each one still open ends here
//! instead: an action gets an `OutcomeUnknown("connection to <host> lost")` summary and then
//! `Lost`, every other kind gets `Lost`. So each request ends exactly once. Commands are never
//! replayed. The newest demand and table queries are session state, not commands: they are sent
//! again on each new connection.
//!
//! Protocol mismatches report `Incompatible` and retry at the slowest step.
//! Other failures before the first snapshot set the status to
//! `Failed` with the reason, and the backoff keeps growing. When the engine runs another tasklens
//! version, the reason names both versions (`mismatch_text`). Each new reason goes once to
//! `ClientConfig::on_failed`, so the app logs it. An engine that takes `Hello` and sends no
//! `Welcome` within `WELCOME_DEADLINE` fails the attempt too: the client ends the connection
//! through its `shutdown`, so it does not stay `Connecting`.
//!
//! After a drop the client connects again after 1, 2, 4, 8, 16, then every 30 s. Each new
//! session starts from a complete frame. Its component versions are the new session's, so each
//! snapshot is stored together with its session's generation, and the hub compares nothing
//! across two of them. Until that first snapshot `latest` keeps the last data.
//!
//! The client's generation goes up when a connection opens and again the moment it is lost
//! (ADR-018 Generations). So from the drop on, `generation()` is newer than the stored
//! snapshot's, and the window knows that snapshot's session has ended before the next one
//! sends anything. A session's snapshots carry the generation it opened with.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use arc_swap::ArcSwap;
use tl_model::actions::{ActionEvent, ActionId, ActionState};
use tl_model::client::EngineClient;
use tl_model::command::{Command, CommandError, DeviceCommand};
use tl_model::demand::Demand;
use tl_model::journal::{JournalControl, JournalError, JournalEvent, JournalHandle, JournalQuery};
use tl_model::remote_proto::{
    APP_VERSION, BootPrefix, Capabilities, ClientMsg, Hello, HelloTail, HostIdentity,
    HostSettingsChanges, PROTO, ProtoError, ServerBootstrap, ServerMsg, SetHostSettingsReply,
    StreamId, Welcome, decode_server_bootstrap, encode_hello, mismatch_text,
};
use tl_model::request::{IdKind, RequestEnd, RequestEvent};
use tl_model::settings::EngineSettings;
use tl_model::snapshot::Snapshot;
use tl_model::table::{SysTableQuery, TableQuery};
use tl_model::time::BootId;

use crate::delta;
use crate::envelope::{EnvelopeError, FrameReader, FrameWriter};

/// Commands queued for the writer at most. One more is `Err(Busy)`.
pub const COMMAND_QUEUE: usize = 64;
/// Action events waiting for the UI, as in the in-process engine. Beyond this a progress event
/// (`Started`) is dropped. A final state of an open action is never dropped: an action's summary
/// must reach the UI. Final states are limited per action instead (`State::finals`).
pub const ACTION_EVENTS: usize = 256;
/// Journal events waiting for the UI per stream, the server's per-stream batch queue. The
/// channel holds one more, kept for the `JournalError::Overflow` that ends the stream.
pub const JOURNAL_EVENTS: usize = 64;
/// Journal control messages waiting per stream. A full channel drops the message, as
/// `JournalHandle` documents.
const JOURNAL_CONTROLS: usize = 8;
/// How long the client waits for the engine's `Welcome` after it sent `Hello`. Longer than the
/// ssh connector's own `SSH_DEADLINE`, so its more exact reason comes first over ssh.
pub const WELCOME_DEADLINE: Duration = Duration::from_secs(30);
/// Waits before each reconnect, in order. The last one repeats.
pub const BACKOFF: [Duration; 6] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(30),
];

/// One step of the client, reported by `RemoteClient::observe` (`test-hooks`). A test waits for
/// the exact step it then asserts on.
///
/// Each step is reported before the store, queue push, channel send or write that lets another
/// thread act on it. So a step another thread takes because of it is always reported later.
/// `SessionEnded` and `JournalForwarderEnded` are reported after their effects, because a test
/// waits for them and then checks them.
#[cfg(feature = "test-hooks")]
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Observed {
    /// A frame was applied and is about to be stored; the wake token and the `Ack` follow.
    SnapshotInstalled { generation: u64, frame: u64 },
    /// The first snapshot of session `generation` is about to be stored. `generation()` has
    /// returned that value since the session opened; `latest_with_generation` returns it once
    /// the snapshot is stored.
    Generation(u64),
    /// `Ack { frame }` is about to be put in the writer's Ack slot. The reader holds the client's
    /// state lock from this report until the Ack is in the slot and the writer is rung, so any
    /// client call that takes the lock and returns after this report finds the Ack queued.
    AckQueued(u64),
    /// `Ack { frame }` is about to be written to the stream.
    AckWritten(u64),
    /// A request end is about to be passed to `request_events`.
    RequestEnded(RequestEvent),
    /// The session with this generation lost its link, the client's generation went up, and
    /// the ends of its open requests were passed on.
    SessionEnded(u64),
    /// The forwarder thread of this journal stream has closed the stream and is about to exit.
    /// Reported after its effects, like `SessionEnded`.
    JournalForwarderEnded(StreamId),
}

/// The queue behind `RemoteClient::observe` (`test-hooks`).
#[cfg(feature = "test-hooks")]
#[derive(Clone)]
struct Observer {
    tx: async_channel::Sender<Observed>,
    rx: async_channel::Receiver<Observed>,
}

/// Reports a step to the client's `Observer`. Compiles to nothing without `test-hooks`.
macro_rules! observe {
    ($observer:expr, $step:expr) => {
        #[cfg(feature = "test-hooks")]
        {
            let _ = $observer.tx.try_send($step);
        }
    };
}

/// One open connection to an engine: the two halves of one byte stream.
pub struct Connection {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    /// Ends the stream so a read or write blocked on it returns, for example
    /// `UnixStream::shutdown`. Called when the client drops and when the session ends.
    pub shutdown: Arc<dyn Fn() + Send + Sync>,
}

impl Connection {
    /// A connection over one Unix stream socket.
    pub fn unix(stream: UnixStream) -> io::Result<Self> {
        let writer = stream.try_clone()?;
        let control = stream.try_clone()?;
        Ok(Self {
            reader: Box::new(stream),
            writer: Box::new(writer),
            shutdown: Arc::new(move || {
                let _ = control.shutdown(std::net::Shutdown::Both);
            }),
        })
    }
}

/// Opens connections to one engine. Called from the client's connection thread, once at start
/// and once per reconnect.
pub trait Connector: Send + Sync + 'static {
    fn connect(&self) -> io::Result<Connection>;
}

impl<F> Connector for F
where
    F: Fn() -> io::Result<Connection> + Send + Sync + 'static,
{
    fn connect(&self) -> io::Result<Connection> {
        self()
    }
}

/// Gets the reason of a failed attempt, once per new reason. tl-remote does not log, so the app
/// logs here. The default does nothing.
#[derive(Clone)]
pub struct FailureLog(pub Arc<dyn Fn(&str) + Send + Sync>);

impl Default for FailureLog {
    fn default() -> Self {
        Self(Arc::new(|_| {}))
    }
}

impl std::fmt::Debug for FailureLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FailureLog")
    }
}

/// What a `RemoteClient` sends and how it waits.
#[derive(Clone, Debug)]
pub struct ClientConfig {
    /// The `Hello` tail: pid, app id, the bridge flag and what the client wants.
    pub hello: HelloTail,
    /// Waits before each reconnect; the last repeats. `BACKOFF` in the app. Must not be empty.
    pub backoff: Vec<Duration>,
    /// The host's name as the window shows it (the tab name). Failure reasons use it.
    pub host: Arc<str>,
    /// Gets each new failure reason once.
    pub on_failed: FailureLog,
}

/// How one connection ended.
enum SessionEnd {
    Incompatible(BootPrefix),
    /// The session's first snapshot was installed, then the stream ended.
    Up,
    /// The handshake or the session before its first snapshot failed for this reason.
    Failed(Arc<str>),
}

/// Where the client's connection is.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum LinkStatus {
    Incompatible {
        engine: BootPrefix,
        needs: u16,
    },
    /// Connecting, or connected and waiting for the session's first snapshot. Pages keep their
    /// last data and actions are disabled (ADR-018 Reconnect).
    Connecting,
    /// The session's first snapshot is installed.
    Connected,
    /// The last attempt failed for this reason. The next one follows the backoff.
    Failed(Arc<str>),
}

/// An `EngineClient` that talks to an engine over a `Connector` (ADR-018).
pub struct RemoteClient {
    shared: Arc<Shared>,
    /// Dropped with the client, which ends the connection thread's backoff wait at once.
    _stop: mpsc::Sender<()>,
}

struct Shared {
    latest: ArcSwap<Installed>,
    stopped: AtomicBool,
    wake_tx: async_channel::Sender<()>,
    wake_rx: async_channel::Receiver<()>,
    events_tx: async_channel::Sender<ActionEvent>,
    events_rx: async_channel::Receiver<ActionEvent>,
    requests_tx: async_channel::Sender<RequestEvent>,
    requests_rx: async_channel::Receiver<RequestEvent>,
    state: Mutex<State>,
    #[cfg(feature = "test-hooks")]
    observer: Observer,
}

/// The stored snapshot with the session it came from, swapped as one value so a reader never
/// pairs a snapshot with another session's generation.
struct Installed {
    /// The session number; 0 before the first snapshot.
    generation: u64,
    snap: Arc<Snapshot>,
}

#[derive(Default)]
struct State {
    /// The writer's queues while a session is open.
    link: Option<Link>,
    /// The client's generation: raised when a connection opens and again when it is lost. It
    /// is the current session's while `link` is set; while `link` is unset no snapshot has it.
    generation: u64,
    /// Requests sent and not yet ended, by kind and id, with how many are open.
    pending: HashMap<(IdKind, u64), u32>,
    /// The final action states each open action has passed to the UI, by action id. Others are
    /// dropped, so the event queue has a limit although final states are never dropped for
    /// queue length.
    finals: HashMap<u64, Finals>,
    /// One sender per host settings change sent and not yet answered, oldest first.
    host_replies: VecDeque<async_channel::Sender<SetHostSettingsReply>>,
    demand: Option<Demand>,
    table_query: Option<TableQuery>,
    /// The newest query per system table.
    sys_queries: Vec<SysTableQuery>,
    /// The session's open journal streams.
    journals: HashMap<StreamId, Journal>,
    next_stream: u32,
    status: Option<LinkStatus>,
    host: Option<HostIdentity>,
    /// The current connection's `Connection::shutdown`.
    shutdown: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// The client's ends of one open journal stream.
struct Journal {
    /// Passes events to the handle. Dropping it closes the handle's events.
    events: async_channel::Sender<JournalEvent>,
    /// The forwarder's control receiver. Closing it ends the forwarder thread, also while the
    /// handle lives on.
    control: async_channel::Receiver<JournalControl>,
}

impl Journal {
    /// Closes the handle's events after what they hold, and ends the forwarder.
    fn end(self) {
        self.control.close();
    }
}

/// The final states of one open action: each target index and the summary may pass once per
/// send of the action's id.
#[derive(Default)]
struct Finals {
    /// Sends of the id that are open.
    sends: u32,
    /// The most targets one of those sends had. A final state for a higher index is dropped.
    targets: usize,
    /// Final states passed per target index.
    done: HashMap<u16, u32>,
    /// Summaries passed.
    summaries: u32,
}

impl Finals {
    /// Whether a final state for `target` (`None`: the summary) passes, and counts it if so.
    fn take(&mut self, target: Option<u16>) -> bool {
        let passed = match target {
            None => &mut self.summaries,
            Some(i) if usize::from(i) < self.targets => self.done.entry(i).or_insert(0),
            Some(_) => return false,
        };
        if *passed >= self.sends {
            return false;
        }
        *passed += 1;
        true
    }
}

/// The writer's inputs for one session.
struct Link {
    capabilities: Capabilities,
    /// The newest frame to acknowledge, not yet written.
    ack: Arc<Mutex<Option<u64>>>,
    control: async_channel::Sender<ClientMsg>,
    commands: async_channel::Sender<ClientMsg>,
    demand: Arc<Mutex<Option<Demand>>>,
    /// One token: there is something to write. Closing it stops the writer.
    doorbell: async_channel::Sender<()>,
}

impl Link {
    fn ring(&self) {
        let _ = self.doorbell.try_send(());
    }

    /// Queues `msg` on the control path without waking the writer; `ring` does that.
    fn queue_control(&self, msg: ClientMsg) {
        // Unbounded: only a closed channel refuses, and then the writer is gone.
        let _ = self.control.try_send(msg);
    }

    fn control(&self, msg: ClientMsg) {
        self.queue_control(msg);
        self.ring();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl RemoteClient {
    /// Starts the connection thread, which connects at once. `latest` is an empty snapshot with
    /// sequence 0 until the first frame is installed.
    pub fn start(connector: impl Connector, config: ClientConfig) -> io::Result<Self> {
        Self::start_with_welcome_deadline(connector, config, WELCOME_DEADLINE)
    }

    /// `start` with `welcome` in place of `WELCOME_DEADLINE`, for tests.
    pub fn start_with_welcome_deadline(
        connector: impl Connector,
        config: ClientConfig,
        welcome: Duration,
    ) -> io::Result<Self> {
        assert!(!config.backoff.is_empty(), "backoff must not be empty");
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        // Unbounded so final states always fit; `send_event` caps progress at `ACTION_EVENTS`,
        // and `State::finals` caps final states at what the client's own actions can have.
        let (events_tx, events_rx) = async_channel::unbounded();
        let (requests_tx, requests_rx) = async_channel::unbounded();
        let shared = Arc::new(Shared {
            latest: ArcSwap::from_pointee(Installed {
                generation: 0,
                snap: Arc::new(Snapshot::empty(BootId(0), 0)),
            }),
            stopped: AtomicBool::new(false),
            wake_tx,
            wake_rx,
            events_tx,
            events_rx,
            requests_tx,
            requests_rx,
            state: Mutex::new(State {
                next_stream: 1,
                status: Some(LinkStatus::Connecting),
                ..State::default()
            }),
            #[cfg(feature = "test-hooks")]
            observer: {
                let (tx, rx) = async_channel::unbounded();
                Observer { tx, rx }
            },
        });
        let (stop_tx, stop_rx) = mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("tl-remote-conn".into())
            .spawn(move || {
                connection_loop(&thread_shared, &connector, &config, welcome, &stop_rx);
            })?;
        Ok(Self {
            shared,
            _stop: stop_tx,
        })
    }

    pub fn status(&self) -> LinkStatus {
        lock(&self.shared.state)
            .status
            .clone()
            .unwrap_or(LinkStatus::Connecting)
    }

    /// The engine of the newest session, from its `Welcome`.
    pub fn host(&self) -> Option<HostIdentity> {
        lock(&self.shared.state).host.clone()
    }

    /// Every step the client takes from its start, in order. Each receiver shares one queue,
    /// so a step goes to one of them.
    #[cfg(feature = "test-hooks")]
    pub fn observe(&self) -> async_channel::Receiver<Observed> {
        self.shared.observer.rx.clone()
    }
}

impl Drop for RemoteClient {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        let shutdown = {
            let mut st = lock(&self.shared.state);
            st.link = None;
            st.shutdown.take()
        };
        if let Some(shutdown) = shutdown {
            shutdown();
        }
    }
}

impl EngineClient for RemoteClient {
    fn capabilities(&self) -> Capabilities {
        lock(&self.shared.state)
            .link
            .as_ref()
            .map(|l| l.capabilities)
            .unwrap_or_default()
    }

    fn latest(&self) -> Arc<Snapshot> {
        Arc::clone(&self.shared.latest.load().snap)
    }

    fn wake(&self) -> async_channel::Receiver<()> {
        self.shared.wake_rx.clone()
    }

    fn action_events(&self) -> async_channel::Receiver<ActionEvent> {
        self.shared.events_rx.clone()
    }

    fn request_events(&self) -> async_channel::Receiver<RequestEvent> {
        self.shared.requests_rx.clone()
    }

    /// Newer than the stored snapshot's generation from the moment its connection is lost, and
    /// while a new connection waits for its first snapshot.
    fn generation(&self) -> u64 {
        lock(&self.shared.state).generation
    }

    fn latest_with_generation(&self) -> (u64, Arc<Snapshot>) {
        let installed = self.shared.latest.load();
        (installed.generation, Arc::clone(&installed.snap))
    }

    fn set_demand(&self, demand: Demand) {
        if demand.fleet.as_ref().is_some_and(|f| !f.is_valid()) {
            return;
        }
        let mut st = lock(&self.shared.state);
        if st.demand.as_ref() == Some(&demand) {
            return;
        }
        if let Some(link) = &st.link {
            *lock(&link.demand) = Some(demand.clone());
            link.ring();
        }
        st.demand = Some(demand);
    }

    /// The engine settings are host settings, which `set_host_settings` changes (ADR-018
    /// Settings), so nothing is sent.
    fn set_settings(&self, _settings: EngineSettings) {}

    fn send(&self, cmd: Command) -> Result<(), CommandError> {
        let mut st = lock(&self.shared.state);
        match &cmd {
            Command::SetTableQuery(q) => st.table_query = Some(q.clone()),
            Command::SetSysTableQuery(q) => {
                st.sys_queries.retain(|old| old.table != q.table);
                st.sys_queries.push(q.clone());
            }
            _ => {}
        }
        let request = request_id(&cmd);
        let action_targets = match &cmd {
            Command::Action(req) => Some((req.id.0, req.targets.len())),
            _ => None,
        };
        let Some(link) = &st.link else {
            return Err(CommandError::EngineStopped);
        };
        match link.commands.try_send(ClientMsg::Command(cmd)) {
            Ok(()) => {
                link.ring();
                // Under the lock, so the reader cannot see the end before the request is
                // counted, and a drop cannot miss it.
                if let Some(key) = request {
                    *st.pending.entry(key).or_insert(0) += 1;
                }
                if let Some((id, targets)) = action_targets {
                    let finals = st.finals.entry(id).or_default();
                    finals.sends += 1;
                    finals.targets = finals.targets.max(targets);
                }
                Ok(())
            }
            Err(async_channel::TrySendError::Full(_)) => Err(CommandError::Busy),
            Err(async_channel::TrySendError::Closed(_)) => Err(CommandError::EngineStopped),
        }
    }

    /// Queues `SetHostSettings` behind the commands already queued. The server checks
    /// `base_rev`, so a change made from older values comes back as `Conflict`. A `generation`
    /// that is not the current connection's means the write was made from an earlier
    /// connection's snapshot, perhaps of another engine instance with the same revision: it is
    /// not sent, and its channel is closed. That holds from the moment a new connection opens,
    /// before its first snapshot.
    fn set_host_settings(
        &self,
        generation: u64,
        base_rev: u64,
        changes: HostSettingsChanges,
    ) -> Result<async_channel::Receiver<SetHostSettingsReply>, CommandError> {
        let mut st = lock(&self.shared.state);
        let Some(link) = &st.link else {
            return Err(CommandError::EngineStopped);
        };
        if generation != st.generation {
            return Ok(async_channel::bounded(1).1);
        }
        match link
            .commands
            .try_send(ClientMsg::SetHostSettings { base_rev, changes })
        {
            Ok(()) => {
                link.ring();
                let (tx, rx) = async_channel::bounded(1);
                // Under the lock, so the reader cannot take the reply before the sender waits.
                st.host_replies.push_back(tx);
                Ok(rx)
            }
            Err(async_channel::TrySendError::Full(_)) => Err(CommandError::Busy),
            Err(async_channel::TrySendError::Closed(_)) => Err(CommandError::EngineStopped),
        }
    }

    /// Opens the stream on the server. While disconnected, or when the command queue is full,
    /// the handle's events are closed at once. Dropping the handle sends `JournalClose` on the
    /// control path.
    fn journal(&self, query: JournalQuery) -> JournalHandle {
        // One more than `JOURNAL_EVENTS`: the place kept for the Overflow that ends the stream.
        let (events_tx, events_rx) = async_channel::bounded(JOURNAL_EVENTS + 1);
        let (control_tx, control_rx) = async_channel::bounded(JOURNAL_CONTROLS);
        let handle = JournalHandle::new(events_rx, control_tx);
        let mut st = lock(&self.shared.state);
        let Some(link) = &st.link else {
            return handle;
        };
        let stream = StreamId(st.next_stream);
        if link
            .commands
            .try_send(ClientMsg::JournalOpen { stream, query })
            .is_err()
        {
            return handle;
        }
        link.ring();
        st.next_stream += 1;
        st.journals.insert(
            stream,
            Journal {
                events: events_tx,
                control: control_rx.clone(),
            },
        );
        let session = st.generation;
        drop(st);
        let shared = Arc::clone(&self.shared);
        let spawned = thread::Builder::new()
            .name("tl-remote-journal".into())
            .spawn(move || forward_journal(&shared, session, stream, &control_rx));
        if spawned.is_err() {
            // Without its forwarder the stream could never close: close it now.
            let mut st = lock(&self.shared.state);
            close_stream(&mut st, session, stream);
        }
        handle
    }
}

/// The request a command starts, if it is one that ends with a `RequestEvent`.
fn request_id(cmd: &Command) -> Option<(IdKind, u64)> {
    match cmd {
        Command::Action(req) => Some((IdKind::Action, req.id.0)),
        Command::StringScan { scan, .. } => Some((IdKind::Scan, scan.0)),
        Command::HandleSearch { search, .. } => Some((IdKind::Search, search.0)),
        Command::Device(DeviceCommand::Eject { seq, .. }) => Some((IdKind::Eject, *seq)),
        Command::HistoryQuery { id, .. } => Some((IdKind::History, *id)),
        _ => None,
    }
}

/// Sends the handle's control messages until the handle drops or the stream ends here (session
/// end, overflow), then closes the stream if it is still open.
fn forward_journal(
    shared: &Shared,
    session: u64,
    stream: StreamId,
    control_rx: &async_channel::Receiver<JournalControl>,
) {
    while let Ok(control) = control_rx.recv_blocking() {
        let st = lock(&shared.state);
        // Closing the receiver keeps what it holds, so a control can come after the stream
        // ended here: it is not sent, and it takes no place in the command queue.
        if !stream_open(&st, session, stream) {
            break;
        }
        if let Some(link) = &st.link {
            // A full queue drops it, as for the in-process engine's control channel.
            if link
                .commands
                .try_send(ClientMsg::JournalCtl { stream, control })
                .is_ok()
            {
                link.ring();
            }
        }
    }
    let mut st = lock(&shared.state);
    close_stream(&mut st, session, stream);
    drop(st);
    // After its effects: a test waits for this step.
    observe!(shared.observer, Observed::JournalForwarderEnded(stream));
}

/// Whether `stream` of `session` is still open on this client.
fn stream_open(st: &State, session: u64, stream: StreamId) -> bool {
    st.generation == session && st.journals.contains_key(&stream)
}

/// Forgets `stream` and sends `JournalClose`, if `session` is still open and the stream was not
/// closed already. A later session may use the same stream number, so nothing is touched then.
fn close_stream(st: &mut State, session: u64, stream: StreamId) {
    if st.generation != session {
        return;
    }
    if let Some(link) = &st.link
        && let Some(journal) = st.journals.remove(&stream)
    {
        journal.end();
        link.control(ClientMsg::JournalClose { stream });
    }
}

/// Passes a journal event to its stream's handle. `JournalError::Overflow` from the server, or
/// any event that finds `JOURNAL_EVENTS` waiting, ends the stream: the UI gets
/// `JournalError::Overflow` as its last event, in the place kept for it, and the server gets
/// `JournalClose`.
fn pass_journal(st: &mut State, stream: StreamId, event: JournalEvent) {
    let Some(journal) = st.journals.get(&stream) else {
        return;
    };
    let stopped = matches!(event, JournalEvent::Error(JournalError::Overflow));
    if !stopped && journal.events.len() < JOURNAL_EVENTS {
        let _ = journal.events.try_send(event);
        return;
    }
    if let Some(journal) = st.journals.remove(&stream) {
        let _ = journal
            .events
            .try_send(JournalEvent::Error(JournalError::Overflow));
        journal.end();
    }
    if let Some(link) = &st.link {
        link.control(ClientMsg::JournalClose { stream });
    }
}

/// Connects, runs sessions and waits out the backoff until the client drops.
fn connection_loop(
    shared: &Shared,
    connector: &dyn Connector,
    config: &ClientConfig,
    welcome: Duration,
    stop: &mpsc::Receiver<()>,
) {
    let mut attempt = 0usize;
    // The reason last passed to `on_failed`, so a reason that repeats is logged once.
    let mut logged: Option<Arc<str>> = None;
    loop {
        if shared.stopped.load(Ordering::Acquire) {
            return;
        }
        set_status(shared, LinkStatus::Connecting);
        let mut incompatible = None;
        let failed = match connector.connect() {
            Ok(conn) => match run_session(shared, conn, config, welcome) {
                SessionEnd::Up => {
                    attempt = 0;
                    logged = None;
                    set_status(shared, LinkStatus::Connecting);
                    None
                }
                SessionEnd::Incompatible(engine) => {
                    let reason = format!(
                        "{} runs tasklens {} (protocol {}), this window needs protocol {PROTO}",
                        config.host, engine.app_version, engine.proto
                    );
                    incompatible = Some(engine);
                    Some(Arc::from(reason))
                }
                SessionEnd::Failed(reason) => Some(reason),
            },
            Err(e) => Some(Arc::from(e.to_string())),
        };
        if let Some(reason) = failed {
            if let Some(engine) = incompatible {
                attempt = config.backoff.len() - 1;
                set_status(
                    shared,
                    LinkStatus::Incompatible {
                        engine,
                        needs: PROTO,
                    },
                );
            } else {
                set_status(shared, LinkStatus::Failed(Arc::clone(&reason)));
            }
            // A failure caused by the client's own drop is not news.
            if !shared.stopped.load(Ordering::Acquire) && logged.as_deref() != Some(&*reason) {
                (config.on_failed.0)(&reason);
                logged = Some(reason);
            }
        }
        let wait = config.backoff[attempt.min(config.backoff.len() - 1)];
        attempt = attempt.saturating_add(1);
        match stop.recv_timeout(wait) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn set_status(shared: &Shared, status: LinkStatus) {
    lock(&shared.state).status = Some(status);
}

/// Runs one connection: the handshake, then the session until the stream ends. `Up` when the
/// session's first snapshot was installed. `Failed` with the reason when the handshake failed or
/// the session ended before its first snapshot. A `Welcome` that does not come within `welcome`
/// ends the connection and fails the attempt.
fn run_session(
    shared: &Shared,
    conn: Connection,
    config: &ClientConfig,
    welcome: Duration,
) -> SessionEnd {
    let Connection {
        mut reader,
        mut writer,
        shutdown,
    } = conn;
    {
        let mut st = lock(&shared.state);
        st.shutdown = Some(Arc::clone(&shutdown));
    }
    // The client may have dropped before the shutdown was stored.
    if shared.stopped.load(Ordering::Acquire) {
        shutdown();
        return SessionEnd::Failed(Arc::from("client closed"));
    }
    let mut frames = match FrameReader::new() {
        Ok(frames) => frames,
        Err(e) => return SessionEnd::Failed(Arc::from(e.to_string())),
    };
    let watchdog = match Watchdog::start(welcome, Arc::clone(&shutdown)) {
        Ok(watchdog) => watchdog,
        Err(e) => {
            shutdown();
            lock(&shared.state).shutdown = None;
            return SessionEnd::Failed(Arc::from(e.to_string()));
        }
    };
    let answer = handshake(&mut reader, &mut writer, &frames, &config.hello);
    // A watchdog that fired first has ended the connection: its reason wins over the read error.
    let answer = if watchdog.finish() {
        Err(SessionEnd::Failed(Arc::from(format!(
            "{} did not answer within {} s",
            config.host,
            welcome.as_secs_f32()
        ))))
    } else {
        answer
    };
    let (identity, prefix) = match answer {
        Ok(welcome) => welcome,
        Err(reason) => {
            shutdown();
            lock(&shared.state).shutdown = None;
            return reason;
        }
    };
    let their_version = prefix.app_version;
    frames.capabilities = Capabilities::ALL.negotiate(prefix.flags);
    let host_name = Arc::clone(&identity.host_name);
    let (session, link_inputs) = open_link(shared, identity, frames.capabilities);
    spawn_writer(writer, link_inputs, Arc::clone(&shutdown));

    // Ends with the first read, decode or apply error, EOF included. Before the first snapshot
    // that error is why the attempt failed.
    // 0 until the session's first frame, so that frame must be complete.
    let mut installed_frame = 0u64;
    let mut first = true;
    let ended: SessionError = loop {
        let raw = match frames.read_frame(&mut reader) {
            Ok(raw) => raw,
            Err(EnvelopeError::Proto(ProtoError::Eof)) => break SessionError::Closed,
            Err(e) => break SessionError::Bad(e.to_string()),
        };
        let msg = match frames.decode_server(&raw) {
            Ok(msg) => msg,
            Err(e) => break SessionError::Bad(e.to_string()),
        };
        match msg {
            ServerMsg::Snapshot(frame) => {
                let installed = Arc::clone(&shared.latest.load().snap);
                let snap =
                    match delta::apply(&installed, installed_frame, &frame, installed.sequence + 1)
                    {
                        Ok(snap) => snap,
                        Err(e) => break SessionError::Bad(e.to_string()),
                    };
                let first_of_session = std::mem::replace(&mut first, false);
                // Reported before the store that lets the UI read the snapshot.
                observe!(
                    shared.observer,
                    Observed::SnapshotInstalled {
                        generation: session,
                        frame: frame.frame,
                    }
                );
                if first_of_session {
                    observe!(shared.observer, Observed::Generation(session));
                }
                // One store for both, so the hub never sees this session's number with the last
                // session's data (ADR-018 Delta flow).
                shared.latest.store(Arc::new(Installed {
                    generation: session,
                    snap: Arc::new(snap),
                }));
                let _ = shared.wake_tx.try_send(());
                installed_frame = frame.frame;
                let mut st = lock(&shared.state);
                if first_of_session {
                    st.status = Some(LinkStatus::Connected);
                }
                if let Some(link) = &st.link {
                    // Reported before the store: a writer already in its loop can take the Ack
                    // without waiting for `ring`, so `AckWritten` must not be able to come first.
                    observe!(shared.observer, Observed::AckQueued(frame.frame));
                    *lock(&link.ack) = Some(frame.frame);
                    link.ring();
                }
            }
            ServerMsg::Action(ev) => {
                let st = &mut *lock(&shared.state);
                if open_action_event(&st.pending, &mut st.finals, &ev) {
                    send_event(shared, ev);
                }
            }
            ServerMsg::Request(ev) => {
                let mut st = lock(&shared.state);
                if take_pending(&mut st.pending, (ev.kind, ev.id)) {
                    if ev.kind == IdKind::Action && !st.pending.contains_key(&(ev.kind, ev.id)) {
                        st.finals.remove(&ev.id);
                    }
                    // Reported before the send that lets the UI read the end.
                    observe!(shared.observer, Observed::RequestEnded(ev));
                    let _ = shared.requests_tx.try_send(ev);
                }
            }
            ServerMsg::Journal { stream, event } => {
                pass_journal(&mut lock(&shared.state), stream, event);
            }
            ServerMsg::SetHostSettings(reply) => {
                let waiting = lock(&shared.state).host_replies.pop_front();
                if let Some(tx) = waiting {
                    let _ = tx.try_send(reply);
                }
            }
            // The client reads host settings from the snapshot and never sends
            // `GetHostSettings`.
            ServerMsg::HostSettings(_) => {}
        }
    };
    shutdown();
    end_session(shared, &host_name);
    // After its effects: a test waits for this step and then checks that the link is gone and
    // the ends were sent. The next session's steps come from this thread, so they follow it.
    observe!(shared.observer, Observed::SessionEnded(session));
    if !first {
        return SessionEnd::Up;
    }
    let host = &*config.host;
    SessionEnd::Failed(Arc::from(if &*their_version != APP_VERSION {
        // Another version that passed the handshake, as 1.5.7 and 1.5.8 did with proto 1.
        mismatch_text(host, &their_version)
    } else {
        match ended {
            SessionError::Closed => format!("{host} closed the connection"),
            SessionError::Bad(e) => format!("bad data from {host}: {e}"),
        }
    }))
}

/// Why a session's read loop ended.
enum SessionError {
    /// The engine closed the stream between frames.
    Closed,
    /// A read, decode or apply error.
    Bad(String),
}

/// Ends a connection whose handshake takes longer than its deadline, through the connection's
/// `shutdown`, which works for every transport.
struct Watchdog {
    state: Arc<Mutex<WatchdogState>>,
    /// Dropped by `finish`, which wakes the watchdog thread at once.
    done: mpsc::Sender<()>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WatchdogState {
    Waiting,
    Finished,
    Fired,
}

impl Watchdog {
    fn start(deadline: Duration, shutdown: Arc<dyn Fn() + Send + Sync>) -> io::Result<Self> {
        let state = Arc::new(Mutex::new(WatchdogState::Waiting));
        let (done, done_rx) = mpsc::channel::<()>();
        let thread_state = Arc::clone(&state);
        thread::Builder::new()
            .name("tl-remote-hello".into())
            .spawn(move || {
                if done_rx.recv_timeout(deadline) == Err(RecvTimeoutError::Timeout) {
                    let mut st = lock(&thread_state);
                    // Under the lock, so `finish` either sees it fired or stops it.
                    if *st == WatchdogState::Waiting {
                        *st = WatchdogState::Fired;
                        shutdown();
                    }
                }
            })?;
        Ok(Self { state, done })
    }

    /// Stops the watchdog. True when it fired first and ended the connection.
    fn finish(self) -> bool {
        let fired = {
            let mut st = lock(&self.state);
            let fired = *st == WatchdogState::Fired;
            *st = WatchdogState::Finished;
            fired
        };
        drop(self.done);
        fired
    }
}

/// Sends `Hello` and reads the server's answer: the engine's identity and its app version.
fn handshake(
    reader: &mut Box<dyn Read + Send>,
    writer: &mut Box<dyn Write + Send>,
    frames: &FrameReader,
    hello: &HelloTail,
) -> Result<(HostIdentity, BootPrefix), SessionEnd> {
    let mut out = Vec::new();
    encode_hello(
        &Hello {
            prefix: BootPrefix {
                flags: Capabilities::ALL.flags(),
                ..BootPrefix::ours()
            },
            tail: Some(hello.clone()),
        },
        &mut out,
    )
    .map_err(|e| SessionEnd::Failed(Arc::from(e.to_string())))?;
    writer
        .write_all(&out)
        .and_then(|()| writer.flush())
        .map_err(|e| SessionEnd::Failed(Arc::from(e.to_string())))?;
    // A transport names its own read failures (the ssh connector says "ssh needs a key for
    // home"), so an i/o error is shown as its own text.
    let frame = frames.read_frame(reader).map_err(|e| {
        SessionEnd::Failed(match e {
            EnvelopeError::Proto(ProtoError::Io(e)) => Arc::from(e.to_string()),
            e => Arc::from(e.to_string()),
        })
    })?;
    match decode_server_bootstrap(&frame)
        .map_err(|e| SessionEnd::Failed(Arc::from(e.to_string())))?
    {
        ServerBootstrap::Welcome(Welcome {
            prefix,
            tail: Some(identity),
        }) => Ok((identity, prefix)),
        ServerBootstrap::Welcome(Welcome { prefix, .. }) => Err(SessionEnd::Incompatible(prefix)),
        ServerBootstrap::Refused(r)
            if !r.prefix.is_compatible()
                || r.reason == tl_model::remote_proto::RefuseReason::Proto =>
        {
            Err(SessionEnd::Incompatible(r.prefix))
        }
        ServerBootstrap::Refused(r) => Err(SessionEnd::Failed(r.text)),
    }
}

/// The writer's ends of one session's queues.
struct WriterInputs {
    capabilities: Capabilities,
    ack: Arc<Mutex<Option<u64>>>,
    control: async_channel::Receiver<ClientMsg>,
    commands: async_channel::Receiver<ClientMsg>,
    demand: Arc<Mutex<Option<Demand>>>,
    doorbell: async_channel::Receiver<()>,
    #[cfg(feature = "test-hooks")]
    observer: Observer,
}

/// Opens session state for a new connection and queues the session state to send first: the
/// demand and the table queries. Raises the client's generation and returns it: the session's
/// snapshots carry it.
fn open_link(
    shared: &Shared,
    identity: HostIdentity,
    capabilities: Capabilities,
) -> (u64, WriterInputs) {
    let (control_tx, control) = async_channel::unbounded();
    let (commands_tx, commands) = async_channel::bounded(COMMAND_QUEUE);
    let (doorbell_tx, doorbell) = async_channel::bounded(1);
    let mut st = lock(&shared.state);
    let demand = Arc::new(Mutex::new(st.demand.clone()));
    let ack = Arc::new(Mutex::new(None));
    let link = Link {
        capabilities,
        ack: Arc::clone(&ack),
        control: control_tx,
        commands: commands_tx,
        demand: Arc::clone(&demand),
        doorbell: doorbell_tx,
    };
    // The queue is empty, so these fit: one table query and at most one per system table.
    if let Some(q) = &st.table_query {
        let _ = link
            .commands
            .try_send(ClientMsg::Command(Command::SetTableQuery(q.clone())));
    }
    for q in &st.sys_queries {
        let _ = link
            .commands
            .try_send(ClientMsg::Command(Command::SetSysTableQuery(q.clone())));
    }
    link.ring();
    st.generation += 1;
    st.next_stream = 1;
    st.host = Some(identity);
    st.link = Some(link);
    let session = st.generation;
    (
        session,
        WriterInputs {
            capabilities,
            ack,
            control,
            commands,
            demand,
            doorbell,
            #[cfg(feature = "test-hooks")]
            observer: shared.observer.clone(),
        },
    )
}

/// Closes the session's queues and ends every request still open: an action with an
/// `OutcomeUnknown` summary and then `Lost`, every other kind with `Lost`. Runs on the
/// connection thread after its last read, so no end from the server can follow. Raises the
/// client's generation at once, so the window stops treating the session's last snapshot as
/// current and no write made from it is sent (ADR-018 Generations).
fn end_session(shared: &Shared, host_name: &str) {
    let pending = {
        let mut st = lock(&shared.state);
        st.generation += 1;
        st.link = None;
        st.shutdown = None;
        // Closes each handle's events and ends its forwarder, and closes each host settings
        // reply.
        for (_, journal) in st.journals.drain() {
            journal.end();
        }
        st.host_replies.clear();
        st.finals.clear();
        std::mem::take(&mut st.pending)
    };
    let lost: Arc<str> = Arc::from(format!("connection to {host_name} lost"));
    for ((kind, id), count) in pending {
        for _ in 0..count {
            if kind == IdKind::Action {
                send_event(
                    shared,
                    ActionEvent {
                        id: ActionId(id),
                        target: None,
                        state: ActionState::OutcomeUnknown(Arc::clone(&lost)),
                    },
                );
            }
            let end = RequestEvent {
                kind,
                id,
                end: RequestEnd::Lost,
            };
            // Reported before the send that lets the UI read the end.
            observe!(shared.observer, Observed::RequestEnded(end));
            let _ = shared.requests_tx.try_send(end);
        }
    }
}

/// Passes an action event to the UI. Progress is dropped once `ACTION_EVENTS` wait; a final
/// state always goes, since the channel has no limit.
fn send_event(shared: &Shared, ev: ActionEvent) {
    if ev.state.is_final() || shared.events_tx.len() < ACTION_EVENTS {
        let _ = shared.events_tx.try_send(ev);
    }
}

/// Whether an action event from the engine goes to the UI: only for an action this client sent
/// and that has not ended, and a final state only once per target and once for the summary.
fn open_action_event(
    pending: &HashMap<(IdKind, u64), u32>,
    finals: &mut HashMap<u64, Finals>,
    ev: &ActionEvent,
) -> bool {
    if !pending.contains_key(&(IdKind::Action, ev.id.0)) {
        return false;
    }
    if !ev.state.is_final() {
        return true;
    }
    finals
        .get_mut(&ev.id.0)
        .is_some_and(|finals| finals.take(ev.target))
}

/// Counts one end of `key`. False when no such request is open.
fn take_pending(pending: &mut HashMap<(IdKind, u64), u32>, key: (IdKind, u64)) -> bool {
    match pending.get_mut(&key) {
        Some(1) => {
            pending.remove(&key);
            true
        }
        Some(n) => {
            *n -= 1;
            true
        }
        None => false,
    }
}

fn spawn_writer(
    writer: Box<dyn Write + Send>,
    inputs: WriterInputs,
    shutdown: Arc<dyn Fn() + Send + Sync>,
) {
    let on_error = Arc::clone(&shutdown);
    let spawned = thread::Builder::new()
        .name("tl-remote-writer".into())
        .spawn(move || {
            if write_loop(writer, &inputs).is_err() {
                // The reader then fails too, and the session ends.
                on_error();
            }
        });
    if spawned.is_err() {
        // Without a writer nothing would be sent: end the session.
        shutdown();
    }
}

/// Writes queued messages, the Ack and the control path first, until the session's link is
/// dropped.
fn write_loop(mut writer: Box<dyn Write + Send>, inputs: &WriterInputs) -> io::Result<()> {
    let mut frames = FrameWriter::new().map_err(io::Error::other)?;
    frames.capabilities = inputs.capabilities;
    let mut out = Vec::new();
    let mut streams = StreamOrder::default();
    while inputs.doorbell.recv_blocking().is_ok() {
        loop {
            let msg = if let Some(frame) = lock(&inputs.ack).take() {
                ClientMsg::Ack { frame }
            } else if let Ok(msg) = inputs.control.try_recv() {
                msg
            } else if let Some(demand) = lock(&inputs.demand).take() {
                ClientMsg::SetDemand(demand)
            } else if let Ok(msg) = inputs.commands.try_recv() {
                msg
            } else {
                break;
            };
            if !streams.pass(&msg) {
                continue;
            }
            out.clear();
            frames
                .encode_client(&msg, &mut out)
                .map_err(io::Error::other)?;
            // Reported before the write that lets the server answer the Ack.
            #[cfg(feature = "test-hooks")]
            if let ClientMsg::Ack { frame } = msg {
                let _ = inputs.observer.tx.try_send(Observed::AckWritten(frame));
            }
            writer.write_all(&out)?;
        }
        writer.flush()?;
    }
    Ok(())
}

/// Keeps one session's journal messages in order on the wire. `JournalOpen` and `JournalCtl`
/// wait in the command queue, `JournalClose` on the control path, so a handle dropped at once
/// can close its stream before the open is written. The server would then get the close for a
/// stream it does not know and keep the stream it opens next.
#[derive(Default)]
struct StreamOrder {
    /// Streams whose `JournalOpen` was written and that are not closed.
    open: HashSet<StreamId>,
    /// Streams closed before their `JournalOpen` was written.
    closed_early: HashSet<StreamId>,
}

impl StreamOrder {
    /// Whether to write `msg`. A close that comes before its open is held, and then neither is
    /// written. A control for a stream that is not open is not written either.
    fn pass(&mut self, msg: &ClientMsg) -> bool {
        match msg {
            ClientMsg::JournalOpen { stream, .. } => {
                if self.closed_early.remove(stream) {
                    return false;
                }
                self.open.insert(*stream);
                true
            }
            ClientMsg::JournalCtl { stream, .. } => self.open.contains(stream),
            ClientMsg::JournalClose { stream } => {
                if self.open.remove(stream) {
                    return true;
                }
                self.closed_early.insert(*stream);
                false
            }
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journal() -> Journal {
        Journal {
            events: async_channel::bounded(1).0,
            control: async_channel::bounded(1).1,
        }
    }

    #[test]
    fn a_control_goes_only_to_an_open_stream() {
        let mut st = State {
            generation: 3,
            ..State::default()
        };
        st.journals.insert(StreamId(1), journal());
        assert!(stream_open(&st, 3, StreamId(1)));
        // Another session's stream with the same number.
        assert!(!stream_open(&st, 2, StreamId(1)));
        // The stream ended here, by overflow or close, in the same session.
        st.journals.remove(&StreamId(1));
        assert!(!stream_open(&st, 3, StreamId(1)));
    }
}
