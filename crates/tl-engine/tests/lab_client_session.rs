//! LabRuntime tests for client sessions (q4x76.4, ADR-018): each session has its own table
//! and system table queries and gets its own views; the local session alone behaves as before.
//! Sessions opened with a `PortState` (q4x76.5) close and take demand through that state.
//! Every session, shown or hidden, carries the host settings (q4x76.23).
//!
//! Each `run` call gets its own task. The messages are queued before the task starts and the
//! sender is dropped, so `run` drains the queue and then returns.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use asupersync::channel::{mpsc, watch};
use asupersync::types::Budget;
use asupersync::{Cx, LabConfig, LabRuntime};
use tl_engine::client_session::{
    ClientMsg, ClientSessionId, ClientSessions, OpenError, PortState, SESSIONS_MAX, SessionLink,
    combine,
};
use tl_engine::reducer::{Publisher, Reducer};
use tl_engine::source::WorkerControl;
use tl_engine::update::{EngineMsg, ProcessSweep, ServicesUpdate, SourceUpdate};
use tl_model::command::Command;
use tl_model::demand::{
    ColumnSet, CpuDemand, Demand, DetailDemand, DeviceHistoryRequest, DeviceRange, TrayDemand,
};
use tl_model::details::{DetailTab, DetailTarget};
use tl_model::health::ManagerState;
use tl_model::ids::{ColumnId, GraphTarget, GroupKey, ProcessKey};
use tl_model::process::{ProcFlags, ProcState, ProcessExtras, ProcessMeta, ProcessRecord};
use tl_model::remote_proto::HostSettings;
use tl_model::snapshot::{
    InventorySnapshot, ServiceBackend, ServiceStatus, Snapshot, StartupType, UnitRecord,
};
use tl_model::table::{
    Manager, SortSpec, SysColumnId, SysNodeId, SysSortSpec, SysTable, SysTableQuery, TableMode,
    TableQuery, Total, UnitRef, UnitType,
};
use tl_model::time::BootId;
use tl_model::validity::{FieldValidity, Validity};

const BOOT: BootId = BootId(0x1234);
const REMOTE: ClientSessionId = ClientSessionId(7);

struct Rig {
    lab: LabRuntime,
    root: asupersync::types::RegionId,
    reducer: Option<Reducer>,
    publisher: Option<Publisher>,
    wake_rx: async_channel::Receiver<()>,
}

type RunOutput = Arc<Mutex<Option<(Reducer, Publisher)>>>;

impl Rig {
    fn new() -> Self {
        let (control_tx, _control_rx) = watch::channel(WorkerControl::default());
        let (events_tx, _events_rx) = async_channel::bounded(64);
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        let publisher = Publisher {
            latest: Arc::new(ArcSwap::from_pointee(Snapshot::empty(BOOT, 1))),
            wake_tx,
            stop_publishing: false,
        };
        let mut lab = LabRuntime::new(LabConfig::new(42).max_steps(100_000));
        let root = lab.state.create_root_region(Budget::INFINITE);
        Rig {
            lab,
            root,
            reducer: Some(Reducer::new(1, BOOT, control_tx, events_tx)),
            publisher: Some(publisher),
            wake_rx,
        }
    }

    fn reducer(&self) -> &Reducer {
        self.reducer.as_ref().expect("the reducer is back")
    }

    /// Queues `msgs` as one batch, runs the loop until the channel closes and returns the
    /// local session's last snapshot.
    fn run(&mut self, msgs: Vec<EngineMsg>) -> Arc<Snapshot> {
        let (tx, mut rx) = mpsc::channel::<EngineMsg>(msgs.len().max(1));
        for msg in msgs {
            tx.try_send(msg)
                .expect("the channel has room for every message");
        }
        drop(tx);
        let mut reducer = self.reducer.take().expect("one run at a time");
        let mut publisher = self.publisher.take().expect("one run at a time");
        let out: RunOutput = Arc::default();
        let slot = Arc::clone(&out);
        let (task, _handle) = self
            .lab
            .state
            .create_task(self.root, Budget::INFINITE, async move {
                let cx = Cx::current().expect("task has a Cx");
                reducer
                    .run(&cx, &mut rx, &mut publisher)
                    .await
                    .expect("no invariant violation");
                *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some((reducer, publisher));
            })
            .expect("task is created");
        self.lab.scheduler.lock().schedule(task, 0);
        self.lab.run_until_idle();
        let (reducer, publisher) = out
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .expect("run returned");
        let latest = publisher.latest.load_full();
        self.reducer = Some(reducer);
        self.publisher = Some(publisher);
        latest
    }
}

/// A link and the wake receiver that keeps it open.
fn link() -> (SessionLink, async_channel::Receiver<()>) {
    let (wake_tx, wake_rx) = async_channel::bounded(1);
    // Nothing here sends actions, so the events receiver may go.
    let (events_tx, _events_rx) = async_channel::bounded(1);
    let (requests_tx, _requests_rx) = async_channel::unbounded();
    let link = SessionLink {
        latest: Arc::new(ArcSwap::from_pointee(Snapshot::empty(BOOT, 1))),
        wake_tx,
        events_tx,
        requests_tx,
    };
    (link, wake_rx)
}

fn open(id: ClientSessionId, link: &SessionLink) -> EngineMsg {
    EngineMsg::Client(ClientMsg::Open {
        id,
        link: link.clone(),
    })
}

fn demand(id: ClientSessionId, demand: Demand) -> EngineMsg {
    EngineMsg::Client(ClientMsg::Demand {
        id,
        demand: Box::new(demand),
    })
}

/// A window that shows the Processes, Services, Startup and Connections tables. A session
/// gets only the parts its demand asks for, so the tests that read those parts send this first.
fn every_table() -> Demand {
    Demand {
        any_surface_visible: true,
        process_table: true,
        services: true,
        startup: true,
        connections: true,
        ..Demand::default()
    }
}

/// A host tab that is not shown: the title bar value only (ADR-018 Sessions).
fn hidden_host() -> Demand {
    Demand {
        cpu: CpuDemand::Total,
        ..Demand::default()
    }
}

fn on(id: ClientSessionId, cmd: Command) -> EngineMsg {
    if id == ClientSessionId::LOCAL {
        EngineMsg::Command(cmd)
    } else {
        EngineMsg::Client(ClientMsg::Command {
            id,
            cmd: Box::new(cmd),
        })
    }
}

/// A flat table filtered by `filter`. Digits match PIDs by prefix.
fn table_query(generation: u64, filter: &str) -> Command {
    Command::SetTableQuery(TableQuery {
        generation,
        mode: TableMode::Flat,
        sort: SortSpec {
            column: ColumnId::Pid,
            ascending: true,
        },
        filter: Arc::from(filter),
        ..TableQuery::default()
    })
}

/// The Services table with the User group open, filtered by `filter`.
fn services_query(generation: u64, filter: &str) -> Command {
    Command::SetSysTableQuery(SysTableQuery {
        table: SysTable::Services,
        generation,
        sort: SysSortSpec {
            column: SysColumnId::all(SysTable::Services)[0],
            ascending: true,
        },
        filter: Arc::from(filter),
        expanded: Arc::from([SysNodeId::ServiceGroup(Manager::User)]),
        services: None,
    })
}

fn proc_record(pid: u32) -> ProcessRecord {
    ProcessRecord {
        key: ProcessKey {
            start_ticks: u64::from(pid) * 10,
            boot_id: BOOT,
            pid,
        },
        ppid: 1,
        uid: 1000,
        meta: Arc::new(ProcessMeta {
            comm: "x".into(),
            name: "x".into(),
            exe: None,
            cmdline: None,
            user: "user".into(),
            cgroup: None,
            app_id: None,
            icon: None,
            description: None,
            desktop_path: None,
            search_lower: "x user".into(),
        }),
        group: GroupKey(0),
        state: ProcState::Sleeping,
        flags: ProcFlags::empty(),
        nice: 0,
        threads: 1,
        cpu_pct: 0.0,
        rss_anon_bytes: 0,
        rss_bytes: 0,
        pss_bytes: 0,
        uss_bytes: 0,
        swap_bytes: 0,
        io_read_bps: 0.0,
        io_write_bps: 0.0,
        net_rx_bps: 0.0,
        net_tx_bps: 0.0,
        gpu_util_pct: 0.0,
        gpu_mem_bytes: 0,
        euid: None,
        net_shared: false,
        cancelled_write_bps: 0.0,
        validity: FieldValidity::all(Validity::Valid),
    }
}

fn proc_extras() -> ProcessExtras {
    ProcessExtras {
        exe_name: "x".into(),
        exe_path: "/usr/bin/x".into(),
        state_letter: b'S',
        ..ProcessExtras::default()
    }
}

/// A sweep that sees the processes `pids`, with index aligned extras.
fn sweep(t_ns: u64, pids: &[u32]) -> EngineMsg {
    EngineMsg::Source(SourceUpdate::Processes(ProcessSweep {
        observed_start: t_ns,
        observed_end: t_ns,
        records: pids.iter().map(|&pid| proc_record(pid)).collect(),
        extras: pids.iter().map(|_| proc_extras()).collect(),
        extras_p2: Vec::new(),
        app_stats: Vec::new(),
        app_names: Vec::new(),
        unit_stats: Vec::new(),
        system_threads: 0,
        file_nr: None,
        online_cpus: 1,
        low_memory: None,
        cpu: None,
    }))
}

fn missing<T: Default>() -> Total<T> {
    Total {
        value: T::default(),
        validity: Validity::Missing,
    }
}

fn unit_rec(name: &str) -> UnitRecord {
    UnitRecord {
        unit: UnitRef {
            manager: Manager::User,
            name: Arc::from(name),
        },
        kind: UnitType::Service,
        description: Arc::from(""),
        status: ServiceStatus::Running,
        sub_state: Arc::from("running"),
        load_state: Arc::from("loaded"),
        startup: StartupType::Enabled,
        main_pid: 0,
        user: Arc::from("user"),
        path: Arc::from(""),
        unit_file: None,
        active_since_us: None,
        triggered_by: Arc::from([]),
        control_group: None,
        can_reload: false,
        has_cgroup_procs: false,
        cgroup_pids: Arc::from([]),
        cpu_pct: missing(),
        memory_bytes: missing(),
        disk_bps: missing(),
        tasks: missing(),
    }
}

/// The user manager's units `names`.
fn services(names: &[&str]) -> EngineMsg {
    EngineMsg::Source(SourceUpdate::Services(ServicesUpdate {
        user_starts_us: Vec::new(),
        manager: Manager::User,
        state: ManagerState::Connected,
        units: names.iter().map(|n| unit_rec(n)).collect(),
        details: Vec::new(),
        backend: ServiceBackend::Systemd,
        validity: Validity::Valid,
    }))
}

/// The PIDs of the table's process rows.
fn pids(snap: &Snapshot) -> Vec<u32> {
    snap.table
        .rows
        .iter()
        .filter_map(|r| r.record)
        .map(|i| snap.processes.records[i as usize].key.pid)
        .collect()
}

/// The unit names of the Services rows.
fn units(snap: &Snapshot) -> Vec<String> {
    snap.services
        .rows
        .iter()
        .filter_map(|r| match &r.node {
            SysNodeId::Unit(u) => Some(u.name.to_string()),
            _ => None,
        })
        .collect()
}

/// The data every test feeds: PIDs 10, 11 and 20, and units alpha, beta and beta2.
fn data() -> Vec<EngineMsg> {
    vec![
        sweep(1_000_000_000, &[10, 11, 20]),
        services(&["alpha.service", "beta.service", "beta2.service"]),
    ]
}

#[test]
fn two_sessions_get_their_own_table_and_services_views() {
    let mut rig = Rig::new();
    let (remote, _remote_wake) = link();
    let mut msgs = vec![open(REMOTE, &remote), demand(REMOTE, every_table())];
    msgs.extend(data());
    msgs.extend([
        on(ClientSessionId::LOCAL, table_query(3, "1")),
        on(REMOTE, table_query(8, "2")),
        on(ClientSessionId::LOCAL, services_query(4, "alpha")),
        on(REMOTE, services_query(9, "beta")),
    ]);
    let local = rig.run(msgs);
    let other = remote.latest.load_full();

    assert_eq!(local.sequence, other.sequence, "one publish feeds both");
    assert_eq!(local.table.query_generation, 3);
    assert_eq!(pids(&local), [10, 11]);
    assert_eq!(other.table.query_generation, 8);
    assert_eq!(pids(&other), [20]);
    assert_eq!(local.services.query_generation, 4);
    assert_eq!(units(&local), ["alpha.service"]);
    assert_eq!(local.services.manager_counts, [0, 1]);
    assert_eq!(other.services.query_generation, 9);
    assert_eq!(units(&other), ["beta.service", "beta2.service"]);
    assert_eq!(other.services.manager_counts, [0, 2]);
    // Shared data is the same `Arc` in both snapshots.
    assert!(Arc::ptr_eq(&local.processes, &other.processes));
    assert!(Arc::ptr_eq(&local.services.units, &other.services.units));

    // A query change in one session leaves the other's parts as they were.
    let local_before = Arc::clone(&local);
    let other_before = Arc::clone(&other);
    let local = rig.run(vec![
        on(REMOTE, table_query(10, "")),
        on(REMOTE, services_query(11, "")),
    ]);
    let other = remote.latest.load_full();
    assert!(Arc::ptr_eq(&local.table, &local_before.table));
    assert!(Arc::ptr_eq(&local.services, &local_before.services));
    assert_eq!(pids(&other), [10, 11, 20]);
    assert_eq!(units(&other).len(), 3);
    assert!(other.table.header.version > other_before.table.header.version);
    assert!(other.services.header.version > other_before.services.header.version);

    // New shared data reaches both, each through its own query.
    let local = rig.run(vec![services(&["alpha.service", "beta.service"])]);
    let other = remote.latest.load_full();
    assert_eq!(units(&local), ["alpha.service"]);
    assert_eq!(units(&other), ["alpha.service", "beta.service"]);
    assert_eq!(local.services.query_generation, 4);
    assert_eq!(other.services.query_generation, 11);
    assert!(local.services.header.version > local_before.services.header.version);
}

#[test]
fn a_new_session_starts_with_default_queries_over_current_data() {
    let mut rig = Rig::new();
    let mut msgs = data();
    msgs.extend([
        on(ClientSessionId::LOCAL, table_query(3, "1")),
        on(ClientSessionId::LOCAL, services_query(4, "alpha")),
    ]);
    rig.run(msgs);
    let (remote, _remote_wake) = link();
    let local = rig.run(vec![open(REMOTE, &remote), demand(REMOTE, every_table())]);
    let other = remote.latest.load_full();
    assert_eq!(pids(&local), [10, 11]);
    assert_eq!(other.table.query_generation, 0);
    assert_eq!(other.table.total, 3);
    assert_eq!(other.services.query_generation, 0);
    assert_eq!(other.services.units.len(), 3);
    assert!(other.table.header.version >= 1);
    assert!(other.services.header.version >= 1);
    assert!(other.startup.header.version >= 1);
    assert!(other.connections.header.version >= 1);
}

/// One session behaves as before: the local snapshot is the same whether or not another
/// session is open and sending its own queries.
#[test]
fn local_session_is_unchanged_by_another_session() {
    let local_msgs = || {
        let mut msgs = data();
        msgs.extend([
            on(ClientSessionId::LOCAL, table_query(3, "1")),
            on(ClientSessionId::LOCAL, services_query(4, "alpha")),
        ]);
        msgs
    };
    let mut alone = Rig::new();
    let a1 = alone.run(local_msgs());
    let a2 = alone.run(vec![
        services(&["alpha.service"]),
        sweep(2_000_000_000, &[10]),
    ]);
    assert_eq!(alone.reducer().clients.len(), 1);

    let mut shared = Rig::new();
    let (remote, _remote_wake) = link();
    let mut msgs = vec![open(REMOTE, &remote)];
    msgs.extend(local_msgs());
    msgs.extend([
        on(REMOTE, table_query(8, "2")),
        on(REMOTE, services_query(9, "beta")),
    ]);
    let s1 = shared.run(msgs);
    let s2 = shared.run(vec![
        services(&["alpha.service"]),
        sweep(2_000_000_000, &[10]),
        on(REMOTE, table_query(12, "")),
    ]);
    assert_eq!(shared.reducer().clients.len(), 2);

    for (a, s) in [(&a1, &s1), (&a2, &s2)] {
        assert_eq!(a.sequence, s.sequence);
        for (x, y) in [
            (&a.table.header, &s.table.header),
            (&a.services.header, &s.services.header),
            (&a.startup.header, &s.startup.header),
            (&a.connections.header, &s.connections.header),
        ] {
            assert_eq!((x.version, x.validity), (y.version, y.validity));
        }
        assert_eq!(a.table.query_generation, s.table.query_generation);
        assert_eq!(a.table.rows, s.table.rows);
        assert_eq!(a.services.query_generation, s.services.query_generation);
        assert_eq!(a.services.rows, s.services.rows);
        assert_eq!(a.services.counts, s.services.counts);
        assert_eq!(a.services.manager_counts, s.services.manager_counts);
    }
}

/// The host settings are the same `Arc` in the local snapshot and in a hidden session's, and a
/// new revision reaches both at the next publish (ADR-018 Settings).
#[test]
fn every_session_carries_the_host_settings() {
    let mut rig = Rig::new();
    let first = HostSettings {
        rev: 5,
        ..HostSettings::default()
    };
    rig.reducer().host_settings.store(Arc::new(first.clone()));
    let (remote, _remote_wake) = link();
    let local = rig.run(vec![open(REMOTE, &remote), demand(REMOTE, hidden_host())]);
    let hidden = remote.latest.load_full();
    assert_eq!(*local.host_settings, first);
    assert!(Arc::ptr_eq(&hidden.host_settings, &local.host_settings));

    let mut next = first;
    next.rev = 6;
    next.values.interval_ms = 5000;
    rig.reducer().host_settings.store(Arc::new(next.clone()));
    let local = rig.run(vec![EngineMsg::Client(ClientMsg::Wake)]);
    assert_eq!(*local.host_settings, next);
    assert_eq!(*remote.latest.load_full().host_settings, next);
}

/// Leader decision on tasklens-q4x76.15: a session's snapshot carries only what its demand
/// asks for. Hidden, it keeps the system part and nothing else changes from one publish to the
/// next; shown again, its first snapshot has the whole table of the processes it carries.
#[test]
fn a_session_gets_only_the_parts_its_demand_asks_for() {
    let mut rig = Rig::new();
    // The local window is hidden too, so a sweep while the remote session is hidden only
    // feeds device history and builds no table (`processes::history_only`), as in the service.
    let (_local_tx, local_rx) = watch::channel(Demand::default());
    rig.reducer.as_mut().expect("the reducer is back").demand_rx = Some(local_rx);
    let (remote, _remote_wake) = link();
    let mut msgs = vec![open(REMOTE, &remote), demand(REMOTE, every_table())];
    msgs.extend(data());
    msgs.extend([
        on(REMOTE, table_query(8, "")),
        on(REMOTE, services_query(9, "")),
    ]);
    let local = rig.run(msgs);
    let shown = remote.latest.load_full();
    assert_eq!(pids(&shown), [10, 11, 20]);
    assert_eq!(units(&shown).len(), 3);
    assert!(Arc::ptr_eq(&shown.processes, &local.processes));
    assert!(Arc::ptr_eq(&shown.system, &local.system));

    // Hidden: the system part is the shared one, every other part is empty.
    let local = rig.run(vec![
        demand(REMOTE, hidden_host()),
        sweep(2_000_000_000, &[10, 11, 20, 21]),
    ]);
    let hidden = remote.latest.load_full();
    assert_eq!(hidden.sequence, local.sequence);
    assert!(Arc::ptr_eq(&hidden.system, &local.system));
    assert_eq!(local.processes.records.len(), 4);
    assert!(hidden.processes.records.is_empty());
    assert!(hidden.table.rows.is_empty());
    assert_eq!(hidden.table.header.version, 0);
    assert!(hidden.services.rows.is_empty() && hidden.services.units.is_empty());
    assert!(hidden.health.version == 0 && hidden.devices.version == 0);

    // A later publish changes nothing but the system part, so a frame carries nothing else.
    // PIDs 21 and 22 started and 11 exits, so the table built before no longer matches.
    let local = rig.run(vec![
        sweep(3_000_000_000, &[10, 20, 21, 22]),
        services(&["alpha.service", "gamma.service"]),
    ]);
    let later = remote.latest.load_full();
    assert_eq!(later.sequence, local.sequence);
    assert!(later.sequence > hidden.sequence);
    let empty = Snapshot {
        sequence: later.sequence,
        published_ns: later.published_ns,
        system: Arc::clone(&later.system),
        ..(*hidden).clone()
    };
    assert_eq!(
        *later, empty,
        "only the system part and the header fields differ"
    );
    assert!(Arc::ptr_eq(&later.table, &hidden.table));
    assert!(Arc::ptr_eq(&later.processes, &hidden.processes));
    assert!(Arc::ptr_eq(&later.services, &hidden.services));
    assert!(Arc::ptr_eq(&later.series, &hidden.series));

    // Shown again with no sweep in between: the first snapshot has a table built from the
    // processes it carries, not the one from before the session was hidden.
    let local = rig.run(vec![demand(REMOTE, every_table())]);
    let back = remote.latest.load_full();
    assert!(Arc::ptr_eq(&back.processes, &local.processes));
    let mut carried: Vec<u32> = back.processes.records.iter().map(|r| r.key.pid).collect();
    carried.sort_unstable();
    assert!(carried.contains(&22), "the processes are the current ones");
    let mut rows = pids(&back);
    rows.sort_unstable();
    assert_eq!(
        rows, carried,
        "one row for each process the snapshot carries"
    );
    assert_eq!(back.table.total as usize, carried.len());
    assert!(back.table.header.version > shown.table.header.version);
    assert_eq!(units(&back), ["alpha.service", "gamma.service"]);

    // A publish with no new processes keeps that table.
    rig.run(vec![services(&["alpha.service"])]);
    let kept = remote.latest.load_full();
    assert!(Arc::ptr_eq(&kept.table, &back.table));
}

/// tasklens-6rm6x: the local window hides its table, a history-only sweep replaces the
/// processes, and the window shows the table again before the next full sweep. The local
/// snapshot pairs its table with the current processes, so the table must be rebuilt from them.
#[test]
fn local_session_shown_again_gets_a_current_table() {
    let mut rig = Rig::new();
    let (local_tx, local_rx) = watch::channel(every_table());
    rig.reducer.as_mut().expect("the reducer is back").demand_rx = Some(local_rx);
    let mut msgs = data();
    msgs.push(on(ClientSessionId::LOCAL, table_query(3, "")));
    let shown = rig.run(msgs);
    assert_eq!(pids(&shown), [10, 11, 20]);

    // Hidden: this sweep only feeds device history and builds no table. PID 11 exits and 21
    // and 22 start, so the old table's record indexes no longer match.
    local_tx
        .send(Demand::default())
        .expect("the reducer holds the receiver");
    let hidden = rig.run(vec![sweep(2_000_000_000, &[10, 20, 21, 22])]);
    assert!(!Arc::ptr_eq(&hidden.processes, &shown.processes));
    assert!(
        Arc::ptr_eq(&hidden.table, &shown.table),
        "the history-only sweep built no table"
    );

    // Shown again with no sweep in between.
    local_tx
        .send(every_table())
        .expect("the reducer holds the receiver");
    let back = rig.run(vec![services(&["alpha.service"])]);
    let mut carried: Vec<u32> = back.processes.records.iter().map(|r| r.key.pid).collect();
    carried.sort_unstable();
    assert!(carried.contains(&22), "the processes are the current ones");
    let mut rows = pids(&back);
    rows.sort_unstable();
    assert_eq!(
        rows, carried,
        "one row for each process the snapshot carries"
    );
}

/// A gated part of a session's snapshot: its name and whether two snapshots hold the same
/// `Arc` for it.
type GatedPart = (&'static str, fn(&Snapshot, &Snapshot) -> bool);

macro_rules! part {
    ($field:ident) => {
        (stringify!($field), |a: &Snapshot, b: &Snapshot| {
            Arc::ptr_eq(&a.$field, &b.$field)
        })
    };
}

/// Every part `ClientSession::snapshot` gates. `system`, `history` and the header fields always
/// go out.
fn gated_parts() -> [GatedPart; 14] {
    [
        part!(series),
        part!(devices),
        part!(health),
        part!(processes),
        part!(process_series),
        part!(table),
        part!(inventory),
        part!(windows),
        part!(services),
        part!(startup),
        part!(connections),
        part!(details),
        part!(device_details),
        part!(device_history),
    ]
}

/// One case per `Demand` field: the demand with only that field set and the parts it gates.
fn gate_cases() -> Vec<(&'static str, Demand, &'static [&'static str])> {
    // Lists every field, so a new `Demand` field does not build until it has a case here.
    let Demand {
        any_surface_visible: _,
        cpu: _,
        cpu_fast: _,
        memory: _,
        disks: _,
        nets: _,
        gpus: _,
        sensors: _,
        process_table: _,
        process_top: _,
        process_columns: _,
        detail_keys: _,
        gpu_process: _,
        connections: _,
        services: _,
        startup: _,
        inventory: _,
        details: _,
        affinity_targets: _,
        service_cgroup_stats: _,
        unit_details: _,
        remote_host_cookies: _,
        connections_all_netns: _,
        tray: _,
        graph_targets: _,
        recording: _,
        device_history: _,
        device_history_range: _,
        device_timeline: _,
        fleet: _,
    } = Demand::default();
    let key = proc_record(10).key;
    let only = |set: &dyn Fn(&mut Demand)| {
        let mut d = Demand::default();
        set(&mut d);
        d
    };
    let tray = |set: &dyn Fn(&mut TrayDemand)| {
        only(&|d| {
            set(&mut d.tray);
        })
    };
    const WINDOW: &[&str] = &[
        "series",
        "devices",
        "health",
        "processes",
        "inventory",
        "windows",
        "device_details",
        "device_history",
    ];
    const TRAY_GRAPH: &[&str] = &["series", "devices", "health"];
    vec![
        (
            "any_surface_visible",
            only(&|d| d.any_surface_visible = true),
            WINDOW,
        ),
        ("cpu", only(&|d| d.cpu = CpuDemand::PerCore), &[]),
        ("cpu_fast", only(&|d| d.cpu_fast = true), &[]),
        ("memory", only(&|d| d.memory = true), &[]),
        ("disks", only(&|d| d.disks = true), &[]),
        ("nets", only(&|d| d.nets = true), &[]),
        ("gpus", only(&|d| d.gpus = true), &[]),
        ("sensors", only(&|d| d.sensors = true), &[]),
        (
            "process_table",
            only(&|d| d.process_table = true),
            &["processes", "table", "services"],
        ),
        ("process_top", only(&|d| d.process_top = true), &[]),
        (
            "process_columns",
            only(&|d| d.process_columns.insert(ColumnId::Cpu)),
            &[],
        ),
        (
            "detail_keys",
            only(&|d| d.detail_keys = Arc::from([key])),
            &[],
        ),
        ("gpu_process", only(&|d| d.gpu_process = true), &[]),
        (
            "connections",
            only(&|d| d.connections = true),
            &["connections"],
        ),
        (
            "services",
            only(&|d| d.services = true),
            &["processes", "table", "services"],
        ),
        ("startup", only(&|d| d.startup = true), &["startup"]),
        ("inventory", only(&|d| d.inventory = true), &["inventory"]),
        (
            "details",
            only(&|d| {
                d.details = Arc::from([DetailDemand {
                    target: DetailTarget::Process(key),
                    tab: DetailTab::General,
                }]);
            }),
            &["processes", "table", "details"],
        ),
        (
            "affinity_targets",
            only(&|d| d.affinity_targets = Arc::from([key])),
            &["details"],
        ),
        (
            "service_cgroup_stats",
            only(&|d| d.service_cgroup_stats = true),
            &["services"],
        ),
        (
            "unit_details",
            only(&|d| {
                d.unit_details = Arc::from([UnitRef {
                    manager: Manager::User,
                    name: Arc::from("alpha.service"),
                }]);
            }),
            &["services"],
        ),
        (
            "remote_host_cookies",
            only(&|d| d.remote_host_cookies = Arc::from([1u64])),
            &[],
        ),
        (
            "connections_all_netns",
            only(&|d| d.connections_all_netns = true),
            &["connections"],
        ),
        ("tray.icons_shown", tray(&|t| t.icons_shown = true), &[]),
        ("tray.cpu", tray(&|t| t.cpu = true), TRAY_GRAPH),
        ("tray.memory", tray(&|t| t.memory = true), TRAY_GRAPH),
        ("tray.disks", tray(&|t| t.disks = true), TRAY_GRAPH),
        ("tray.nets", tray(&|t| t.nets = true), TRAY_GRAPH),
        ("tray.gpus", tray(&|t| t.gpus = true), TRAY_GRAPH),
        (
            "graph_targets",
            only(&|d| d.graph_targets = Arc::from([(GraphTarget::Process(key), ColumnId::Cpu)])),
            &["processes", "process_series"],
        ),
        ("recording", only(&|d| d.recording = true), &[]),
        ("device_history", only(&|d| d.device_history = true), &[]),
        (
            "device_history_range",
            only(&|d| {
                d.device_history_range = Some(DeviceHistoryRequest {
                    range: DeviceRange::H1,
                    end_realtime_ns: None,
                });
            }),
            &["device_history"],
        ),
        ("device_timeline", only(&|d| d.device_timeline = true), &[]),
    ]
}

/// Leader decision on tasklens-q4x76.15 (second hold): each part goes out only while the
/// narrowest `Demand` field that names it is set, or the field of a page that reads it
/// (`process_table` for `services`, `services` for `table`), and window visibility gates only
/// the parts no field names and `inventory`. A session with one field set gets exactly the
/// parts that field gates; every other gated part is its empty one, the same `Arc` as while it
/// asks for nothing.
#[test]
fn each_demand_field_alone_sends_exactly_the_parts_it_gates() {
    let parts = gated_parts();
    for (field, want, on) in gate_cases() {
        let mut rig = Rig::new();
        let (remote, _remote_wake) = link();
        let mut msgs = vec![open(REMOTE, &remote)];
        msgs.extend(data());
        // A device history answer, so the session's own device history is not its empty one.
        msgs.push(EngineMsg::Source(SourceUpdate::DeviceHistory(Arc::from(
            Vec::new(),
        ))));
        rig.run(msgs);
        let hidden = remote.latest.load_full();
        let local = rig.run(vec![demand(REMOTE, want)]);
        let got = remote.latest.load_full();
        assert!(got.sequence > hidden.sequence, "{field}: a new publish");
        assert!(Arc::ptr_eq(&got.system, &local.system), "{field}: system");
        for (name, same) in parts {
            if on.contains(&name) {
                assert!(!same(&got, &hidden), "{field} must send {name}");
            } else {
                assert!(same(&got, &hidden), "{field} must not send {name}");
            }
        }
    }

    // With every field set, every gated part goes out, so each case above can tell the part
    // it sends from the empty one.
    let mut rig = Rig::new();
    let (remote, _remote_wake) = link();
    let mut msgs = vec![open(REMOTE, &remote)];
    msgs.extend(data());
    msgs.push(EngineMsg::Source(SourceUpdate::DeviceHistory(Arc::from(
        Vec::new(),
    ))));
    rig.run(msgs);
    let hidden = remote.latest.load_full();
    let mut all = Demand::default();
    for (_, d, _) in gate_cases() {
        all = combine(&[&all, &d]);
    }
    // `combine` keeps the first part's range.
    all.device_history_range = Some(DeviceHistoryRequest {
        range: DeviceRange::H1,
        end_realtime_ns: None,
    });
    rig.run(vec![demand(REMOTE, all)]);
    let got = remote.latest.load_full();
    for (name, same) in parts {
        assert!(!same(&got, &hidden), "every field sends {name}");
    }
}

/// Each page's demand as the UI sends it, with no field added for the test, and the parts that
/// page reads. A part a page reads must reach a session that shows only that page.
fn page_demands() -> Vec<(&'static str, Demand, &'static [&'static str])> {
    let key = proc_record(10).key;
    let mut columns = ColumnSet::EMPTY;
    columns.insert(ColumnId::Name);
    columns.insert(ColumnId::Cpu);
    vec![
        (
            // `ProcessesDelegate::demand_part`: Start time reads `inventory`, the unit tooltip
            // and the row menu read `services`.
            "Processes tab",
            Demand {
                any_surface_visible: true,
                process_table: true,
                process_columns: columns,
                detail_keys: Arc::from([key]),
                ..Demand::default()
            },
            &["processes", "table", "services", "inventory"],
        ),
        (
            // The CPU page and its sidebar: card titles and the max MHz read `inventory`.
            "Performance CPU page",
            Demand {
                any_surface_visible: true,
                cpu: CpuDemand::PerCore,
                memory: true,
                disks: true,
                nets: true,
                ..Demand::default()
            },
            &["series", "devices", "inventory"],
        ),
        (
            // The About window has no demand part of its own and reads `inventory`.
            "About window",
            Demand {
                any_surface_visible: true,
                ..Demand::default()
            },
            &["inventory"],
        ),
    ]
}

/// Review of tasklens-q4x76.15: a session that shows one page gets every part that page reads,
/// even the parts its demand has no field for.
#[test]
fn each_page_gets_the_parts_it_reads_from_the_demand_it_sends() {
    let parts = gated_parts();
    for (page, want, reads) in page_demands() {
        let mut rig = Rig::new();
        let (remote, _remote_wake) = link();
        let mut msgs = vec![open(REMOTE, &remote)];
        msgs.extend(data());
        rig.run(msgs);
        let hidden = remote.latest.load_full();
        rig.run(vec![demand(REMOTE, want)]);
        let got = remote.latest.load_full();
        for (name, same) in parts {
            if reads.contains(&name) {
                assert!(!same(&got, &hidden), "{page} reads {name}");
            }
        }
        if reads.contains(&"services") {
            assert_eq!(got.services.units.len(), 3, "{page}: every unit record");
        }
    }
}

/// Leader decision, round 6 of tasklens-q4x76.15: Processes Start time is not 1970 in service
/// mode. A linked session that shows only the Processes tab computes Start time as the UI does
/// (`tl-ui` `processes::cells::boot_time_s` plus `start_boot_ns`). The engine leaves
/// `SystemSnapshot.boot_time_s` at 0, so without the inventory the date is 1970.
#[test]
fn processes_start_time_is_not_1970_in_service_mode() {
    const BOOT_UNIX_S: i64 = 1_793_400_000; // 2026-10-31
    const STARTED_AFTER_BOOT_S: u64 = 3_600;
    let mut rig = Rig::new();
    let (remote, _remote_wake) = link();
    let mut started = sweep(1_000_000_000, &[10, 11, 20]);
    if let EngineMsg::Source(SourceUpdate::Processes(s)) = &mut started {
        s.extras[0].start_boot_ns = STARTED_AFTER_BOOT_S * 1_000_000_000;
    }
    let mut inventory = InventorySnapshot::default();
    inventory.system.boot_time_s = Total {
        value: BOOT_UNIX_S,
        validity: Validity::Valid,
    };
    rig.run(vec![
        open(REMOTE, &remote),
        started,
        EngineMsg::Source(SourceUpdate::Inventory(Box::new(inventory))),
    ]);
    let (_, processes_tab, _) = page_demands().swap_remove(0);
    rig.run(vec![demand(REMOTE, processes_tab)]);
    let got = remote.latest.load_full();

    // `cells::boot_time_s`: the inventory value when valid and above 0, else the system one.
    let inv = &got.inventory.system.boot_time_s;
    let boot = if inv.validity.is_valid() && inv.value > 0 {
        inv.value
    } else {
        got.system.boot_time_s
    };
    let row = got
        .processes
        .records
        .iter()
        .position(|r| r.key.pid == 10)
        .expect("PID 10 is in the session's processes");
    let start_s = boot
        + i64::try_from(got.processes.extras[row].start_boot_ns / 1_000_000_000)
            .expect("fits in i64");
    assert!(
        inv.validity.is_valid(),
        "the boot time comes from the inventory"
    );
    assert_eq!(start_s, BOOT_UNIX_S + 3_600, "Start time is boot plus 1 h");
}

#[test]
fn registry_limits() {
    let empty = Snapshot::empty(BOOT, 1);
    let mut clients = ClientSessions::new(&empty);
    assert_eq!(clients.len(), 1);
    assert_eq!(clients.local().id(), ClientSessionId::LOCAL);
    let mut wakes = Vec::new();
    for i in 1..SESSIONS_MAX as u32 {
        let (l, w) = link();
        wakes.push(w);
        clients
            .open(ClientSessionId(i), l, &empty)
            .expect("room for 8 beside the local session");
    }
    let (l, _w) = link();
    assert_eq!(
        clients.open(ClientSessionId(1), l.clone(), &empty).err(),
        Some(OpenError::Duplicate)
    );
    assert_eq!(
        clients.open(ClientSessionId(99), l.clone(), &empty).err(),
        Some(OpenError::Full)
    );
    assert!(!clients.close(ClientSessionId::LOCAL), "local stays open");
    assert!(clients.close(ClientSessionId(3)));
    assert!(!clients.close(ClientSessionId(3)));
    clients
        .open(ClientSessionId(99), l, &empty)
        .expect("a closed session frees its place");
    let order: Vec<u32> = clients.iter().map(|s| s.id().0).collect();
    assert_eq!(
        order,
        [0, 1, 2, 4, 5, 6, 7, 8, 99],
        "connect order, local first"
    );
}

#[test]
fn closed_or_gone_sessions_stop_getting_snapshots() {
    let mut rig = Rig::new();
    let (kept, _kept_wake) = link();
    let (gone, gone_wake) = link();
    let gone_id = ClientSessionId(8);
    rig.run(vec![open(REMOTE, &kept), open(gone_id, &gone)]);
    assert_eq!(rig.reducer().clients.len(), 3);

    // A session whose wake receiver is gone is closed at the next publish.
    drop(gone_wake);
    rig.run(data());
    assert_eq!(rig.reducer().clients.len(), 2);
    assert!(rig.reducer().clients.get(gone_id).is_none());

    // A command from a closed session is dropped; the local session is not touched.
    let before = kept.latest.load_full();
    let local = rig.run(vec![
        EngineMsg::Client(ClientMsg::Close(REMOTE)),
        on(REMOTE, table_query(5, "2")),
    ]);
    assert_eq!(rig.reducer().clients.len(), 1);
    assert_eq!(local.table.query_generation, 0);
    assert!(Arc::ptr_eq(&kept.latest.load_full(), &before));
}

fn open_port(id: ClientSessionId, link: &SessionLink, port: &Arc<PortState>) -> EngineMsg {
    EngineMsg::Client(ClientMsg::OpenPort {
        id,
        link: link.clone(),
        port: Arc::clone(port),
    })
}

#[test]
fn a_dropped_port_closes_its_session_without_a_close_message() {
    let mut rig = Rig::new();
    let (l, _wake) = link();
    let port = Arc::new(PortState::default());
    rig.run(vec![open_port(REMOTE, &l, &port)]);
    assert!(rig.reducer().clients.get(REMOTE).is_some());
    assert!(!port.is_ended());

    // The port's drop only sets the flag. No `Close` and no `Wake` reaches the queue, as when
    // the queue was full; the next pass for any other message closes the session.
    port.close();
    rig.run(data());
    assert!(rig.reducer().clients.get(REMOTE).is_none());
    assert!(port.is_ended(), "the slot is free again");
}

#[test]
fn a_port_closed_before_its_open_is_never_opened() {
    let mut rig = Rig::new();
    let (l, _wake) = link();
    let port = Arc::new(PortState::default());
    port.close();
    rig.run(vec![open_port(REMOTE, &l, &port)]);
    assert!(rig.reducer().clients.get(REMOTE).is_none());
    assert!(port.is_ended());
    assert_eq!(port.admission(), Some(Err(OpenError::Closed)));
}

#[test]
fn an_open_port_is_admitted() {
    let mut rig = Rig::new();
    let (l, _wake) = link();
    let port = Arc::new(PortState::default());
    assert_eq!(port.admission(), None);
    rig.run(vec![open_port(REMOTE, &l, &port)]);
    assert!(rig.reducer().clients.get(REMOTE).is_some());
    assert_eq!(port.admission(), Some(Ok(())));
}

#[test]
fn a_waiter_learns_the_refusal() {
    let empty = Snapshot::empty(BOOT, 1);
    let mut clients = ClientSessions::new(&empty);
    let mut wakes = Vec::new();
    for i in 1..SESSIONS_MAX as u32 {
        let (l, w) = link();
        wakes.push(w);
        clients
            .open_port(
                ClientSessionId(i),
                l,
                Arc::new(PortState::default()),
                &empty,
            )
            .expect("room");
    }
    let refused = Arc::new(PortState::default());
    let waiter = {
        let refused = Arc::clone(&refused);
        std::thread::spawn(move || {
            refused.wait_admission(
                Instant::now() + Duration::from_secs(10),
                Duration::from_millis(10),
                || false,
            )
        })
    };
    let (l, _w) = link();
    assert!(
        clients
            .open_port(ClientSessionId(99), l, refused, &empty)
            .is_err()
    );
    assert_eq!(
        waiter.join().expect("waiter"),
        Some(Err(OpenError::Full)),
        "the refusal reaches the waiter, not only the log"
    );

    // No answer: the wait ends at the deadline, or as soon as the engine is gone.
    let silent = PortState::default();
    let begin = Instant::now();
    assert_eq!(
        silent.wait_admission(
            begin + Duration::from_millis(50),
            Duration::from_millis(10),
            || false
        ),
        None
    );
    assert!(begin.elapsed() >= Duration::from_millis(50));
    assert_eq!(
        silent.wait_admission(
            Instant::now() + Duration::from_secs(10),
            Duration::from_millis(10),
            || true
        ),
        None
    );
}

#[test]
fn port_demand_is_level_state() {
    let empty = Snapshot::empty(BOOT, 1);
    let mut clients = ClientSessions::new(&empty);
    let (l, _wake) = link();
    let port = Arc::new(PortState::default());
    let first = Demand {
        memory: true,
        ..Demand::default()
    };
    port.set_demand(first.clone());
    let session = clients
        .open_port(REMOTE, l, Arc::clone(&port), &empty)
        .expect("room");
    assert_eq!(
        session.demand, first,
        "the demand set before the open is the first"
    );

    // Two demands between passes: the newer one wins, and nothing is queued.
    port.set_demand(Demand::default());
    let last = Demand {
        memory: true,
        disks: true,
        ..Demand::default()
    };
    port.set_demand(last.clone());
    assert!(!clients.sync_ports());
    assert_eq!(clients.get(REMOTE).expect("open").demand, last);
}

#[test]
fn refused_and_dropped_sessions_end_their_ports() {
    let empty = Snapshot::empty(BOOT, 1);
    let mut clients = ClientSessions::new(&empty);
    let mut wakes = Vec::new();
    let mut ports = Vec::new();
    for i in 1..SESSIONS_MAX as u32 {
        let (l, w) = link();
        wakes.push(w);
        let port = Arc::new(PortState::default());
        clients
            .open_port(ClientSessionId(i), l, Arc::clone(&port), &empty)
            .expect("room for 8 beside the local session");
        ports.push(port);
    }
    let (l, _w) = link();
    let refused = Arc::new(PortState::default());
    assert_eq!(
        clients
            .open_port(ClientSessionId(99), l, Arc::clone(&refused), &empty)
            .err(),
        Some(OpenError::Full)
    );
    assert!(
        refused.is_ended(),
        "a refused port learns it got no session"
    );
    assert_eq!(refused.admission(), Some(Err(OpenError::Full)));
    assert!(ports.iter().all(|p| p.admission() == Some(Ok(()))));

    assert!(clients.close(ClientSessionId(1)));
    assert!(ports[0].is_ended());
    assert!(!ports[1].is_ended());

    // A reducer restart drops its registry; every port of it ends.
    drop(clients);
    assert!(ports.iter().all(|p| p.is_ended()));
}

fn fleet() -> Demand {
    Demand {
        fleet: Some(Default::default()),
        ..Demand::default()
    }
}

#[test]
fn fleet_collects_at_one_hz_without_a_process_sweep() {
    use tl_engine::workers::{cpu, disk, gpu_drm, gpu_nvidia, memory, net, processes, sensors};
    let d = combine(&[&fleet()]);
    let s = tl_model::settings::EngineSettings::default();
    assert!(!d.any_surface_visible && !d.cpu_fast && d.cpu == CpuDemand::Total);
    assert!(d.memory && d.gpus && d.sensors && d.disks && d.nets);
    for period in [
        cpu::cpu_period,
        disk::disk_period,
        gpu_drm::gpu_period,
        memory::memory_period,
        net::net_period,
        sensors::sensors_period,
    ] {
        assert_eq!(period(&d, &s), Some(Duration::from_secs(1)));
    }
    assert_eq!(gpu_nvidia::wanted(&d), (true, false));
    assert!(!gpu_drm::wants_processes(&d));
    assert_eq!(processes::processes_period(&d, &s), None);
    let recording = combine(&[
        &fleet(),
        &Demand {
            recording: true,
            ..Default::default()
        },
    ]);
    assert!(processes::processes_period(&recording, &s).is_some());
}

#[test]
fn fleet_projects_the_user_listing_again_when_filters_change() {
    let mut rig = Rig::new();
    let (remote, _wake) = link();
    let EngineMsg::Source(SourceUpdate::Services(mut listing)) =
        services(&["job-a.service", "job-b.service", "run-c.service"])
    else {
        unreachable!()
    };
    for (record, slice) in
        listing
            .units
            .iter_mut()
            .zip(["builds.slice", "other.slice", "builds.slice"])
    {
        let name = &record.unit.name;
        record.control_group = Some(format!("/user.slice/{slice}/{name}").into());
        listing.user_starts_us.push((name.clone(), 1));
    }
    rig.run(vec![
        open(REMOTE, &remote),
        demand(REMOTE, fleet()),
        EngineMsg::Source(SourceUpdate::Services(listing)),
        EngineMsg::Tick,
    ]);
    let result = || {
        remote
            .latest
            .load()
            .fleet
            .as_ref()
            .unwrap()
            .units
            .clone()
            .unwrap()
    };
    let first = result();
    assert_eq!(first.total_matches, Some(1));
    assert_eq!(&*first.active[0].name, "job-a.service");
    for (pattern, expected) in [("run-*", Some("run-c.service")), ("none-*", None)] {
        let mut next = fleet();
        let pairs = Arc::from([("builds.slice".into(), pattern.into())]);
        next.fleet.as_mut().unwrap().workload_units = Arc::clone(&pairs);
        rig.run(vec![demand(REMOTE, next), EngineMsg::Tick]);
        let units = result();
        assert_eq!(units.workload_units, pairs);
        assert_eq!(units.total_matches, Some(u32::from(expected.is_some())));
        assert_eq!(units.active.first().map(|u| &*u.name), expected);
    }
}

#[test]
fn fleet_gates_and_one_sample_per_tick() {
    let mut rig = Rig::new();
    let (remote, _wake) = link();
    let (page, _page_wake) = link();
    let id = ClientSessionId(8);
    let mut msgs = vec![
        open(REMOTE, &remote),
        open(id, &page),
        demand(id, every_table()),
        demand(REMOTE, fleet()),
    ];
    msgs.extend(data());
    msgs.push(on(id, table_query(1, "")));
    rig.run(msgs);
    assert_eq!(pids(&page.latest.load()), [10, 11, 20]);
    assert!(page.latest.load().fleet.is_none());
    let first = remote.latest.load_full();
    assert!(first.fleet.is_some());
    assert_eq!(
        *first,
        Snapshot {
            sequence: first.sequence,
            published_ns: first.published_ns,
            fleet: first.fleet.clone(),
            ..Snapshot::empty(BOOT, 1)
        }
    );
    rig.run(data());
    assert!(Arc::ptr_eq(&first, &remote.latest.load_full()));
    for _ in 0..3 {
        let old = remote.latest.load_full();
        rig.run(vec![EngineMsg::Tick]);
        let new = remote.latest.load_full();
        let a = old.fleet.as_ref().unwrap();
        let b = new.fleet.as_ref().unwrap();
        assert!(b.header.version > a.header.version && b.sample_ns > a.sample_ns);
        assert!(new.processes.records.is_empty());
    }
    let tray = TrayDemand {
        icons_shown: true,
        cpu: true,
        ..Default::default()
    };
    for (name, request, window, graphs) in [
        (
            "visible fleet",
            Demand {
                any_surface_visible: true,
                ..fleet()
            },
            false,
            false,
        ),
        (
            "tray",
            Demand {
                any_surface_visible: true,
                tray,
                ..fleet()
            },
            false,
            true,
        ),
        (
            "recording",
            Demand {
                recording: true,
                ..fleet()
            },
            false,
            false,
        ),
        (
            "page",
            Demand {
                fleet: fleet().fleet,
                ..every_table()
            },
            true,
            true,
        ),
        ("hidden", Demand::default(), false, false),
        (
            "legacy",
            Demand {
                any_surface_visible: true,
                ..hidden_host()
            },
            true,
            true,
        ),
    ] {
        let wants_fleet = request.fleet.is_some();
        let local = rig.run(vec![demand(REMOTE, request)]);
        let got = remote.latest.load_full();
        assert_eq!(got.fleet.is_some(), wants_fleet, "{name}");
        assert_eq!(
            Arc::ptr_eq(&got.processes, &local.processes),
            window,
            "{name}"
        );
        assert_eq!(Arc::ptr_eq(&got.series, &local.series), graphs, "{name}");
    }
}

#[test]
fn local_and_linked_fleet_wake_only_on_new_samples() {
    let mut rig = Rig::new();
    let (remote, wake) = link();
    let (chart, _chart_wake) = link();
    let id = ClientSessionId(8);
    let mut local = rig.run(vec![
        demand(ClientSessionId::LOCAL, fleet()),
        open(REMOTE, &remote),
        demand(REMOTE, fleet()),
        open(id, &chart),
        demand(
            id,
            Demand {
                any_surface_visible: true,
                cpu: CpuDemand::Total,
                cpu_fast: true,
                ..Default::default()
            },
        ),
    ]);
    for _ in 0..3 {
        assert!(local.fleet.is_some());
        assert_eq!(rig.wake_rx.try_recv(), Ok(()));
        assert_eq!(wake.try_recv(), Ok(()));
        let linked = remote.latest.load_full();
        for _ in 0..10 {
            let before = chart.latest.load_full();
            let next = rig.run(vec![EngineMsg::Client(ClientMsg::Wake)]);
            assert!(chart.latest.load().sequence > before.sequence);
            assert!(Arc::ptr_eq(&local, &next));
            assert!(Arc::ptr_eq(&linked, &remote.latest.load_full()));
            assert!(rig.wake_rx.is_empty() && wake.is_empty());
        }
        local = rig.run(vec![EngineMsg::Tick]);
        assert!(local.sequence > linked.sequence);
    }
}

#[test]
fn hiding_the_window_withdraws_fleet_even_with_background_collection() {
    let mut rig = Rig::new();
    let (remote, _wake) = link();
    let background = Demand {
        recording: true,
        ..Default::default()
    };
    let combined = |rig: &Rig| {
        rig.reducer()
            .clients
            .combined(&Demand::default(), &background)
    };
    rig.run(vec![
        open(REMOTE, &remote),
        demand(REMOTE, fleet()),
        EngineMsg::Tick,
    ]);
    assert!(combined(&rig).fleet.is_some());
    assert!(remote.latest.load().fleet.is_some());
    rig.run(vec![demand(REMOTE, Demand::default()), EngineMsg::Tick]);
    let hidden = combined(&rig);
    assert!(hidden.recording);
    assert!(hidden.fleet.is_none());
    assert!(remote.latest.load().fleet.is_none());
}
