//! LabRuntime tests for the reducer loop and publish (E09-001, ADR-004, ADR-005, ADR-013).
//!
//! Each `run` call gets its own task. The messages are queued before the task starts, and the
//! sender is dropped unless a test keeps it, so `run` drains the queue and then returns.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use arc_swap::{ArcSwap, ArcSwapOption};
use asupersync::channel::{mpsc, watch};
use asupersync::types::Budget;
use asupersync::{Cx, LabConfig, LabRuntime};
use smallvec::SmallVec;
use tl_collect::SysRoot;
use tl_collect::counters::Clock;
use tl_collect::parse::stat::CpuTimes;
use tl_collect::proc::sweep::CpuWindow;
use tl_engine::client_session::ClientSessionId;
use tl_engine::reducer::{DRAIN_MAX, InvariantViolation, Publisher, Reducer};
use tl_engine::source::{Source, WorkerCommand, WorkerControl};
use tl_engine::update::{
    ConnectionsUpdate, CpuCoreSample, CpuSample, DetailsUpdate, DeviceDesc, DeviceDetailsUpdate,
    DeviceKinds, DeviceList, DiskSample, DrmProcessVram, EngineMsg, GpuInfoUpdate, GpuSample,
    GpuStaticInfo, HelperUpdate, HistoryUpdate, MemorySample, NetSample, ProcessSweep, PssEntry,
    SensorSample, ServicesUpdate, SourceUpdate, StartupUpdate, SweepCpu,
};
use tl_engine::workers::cpu::CpuSource;
use tl_engine::workers::history::{HistoryMsg, HistorySink, HistoryTx};
use tl_engine::workers::metric_history::{MetricMsg, MetricSink, MetricTx};
use tl_engine::workers::sensors::SensorsSource;
use tl_model::actions::{
    ActionEvent, ActionId, ActionKind, ActionRequest, ActionState, RejectReason, Signal,
};
use tl_model::command::{Command, DeviceCommand, HistoryWhat, KWinCommand, SetupStep};
use tl_model::demand::{CpuDemand, Demand, DetailDemand};
use tl_model::details::{
    AffinityInfo, DetailTab, DetailTarget, EnvDetail, HandlePhase, HandleSearchState, ScanId,
    SearchId, StringScanOpts, TabPayload,
};
use tl_model::devices::{AggregateKind, DeviceCatalog, DeviceIdentity, NetKind};
use tl_model::gpu_proto::{ApiVersions, GpuProcessSample, Reading};
use tl_model::health::{HelperState, ManagerState, SourceId, SourceState};
use tl_model::history::{
    HistoryMetric, HistoryPoint, HistoryRange, HistorySeries, HistoryView, RecordSink,
};
use tl_model::ids::{ColumnId, DeviceIdx, GroupKey, MetricId, ProcessKey, SeriesId};
use tl_model::process::{ProcFlags, ProcState, ProcessExtras, ProcessMeta, ProcessRecord};
use tl_model::series::{Sample, SampleFlags};
use tl_model::settings::EngineSettings;
use tl_model::snapshot::{BatteryDetails, ComponentMask, DiskDetails, ServiceBackend, Snapshot};
use tl_model::system::{
    CoreInfo, CoreKind, CpuSet, CpuTopology, CpuTotals, DiskTotals, GpuEngine, GpuTotals,
    KernelMemory, LinkState, MemGroupBand, MemoryTotals, Metric, NetTotals,
};
use tl_model::table::{
    Manager, SysColumnId, SysSortSpec, SysTable, SysTableQuery, TableQuery, Total,
};
use tl_model::time::{BootId, TimeNs, now_boot_ns};
use tl_model::validity::{FieldValidity, ProcessField, Validity};

const BOOT: BootId = BootId(0x1234);
const CPU_TOTAL: SeriesId = SeriesId {
    device: DeviceIdx(0),
    metric: MetricId::CPU_TOTAL,
};

struct Rig {
    lab: LabRuntime,
    root: asupersync::types::RegionId,
    reducer: Option<Reducer>,
    publisher: Option<Publisher>,
    wake_rx: Option<async_channel::Receiver<()>>,
    control_rx: watch::Receiver<WorkerControl>,
    events_rx: async_channel::Receiver<ActionEvent>,
}

type RunOutput = Arc<Mutex<Option<(Reducer, Publisher, Result<(), InvariantViolation>)>>>;

impl Rig {
    fn new() -> Self {
        let (control_tx, control_rx) = watch::channel(WorkerControl::default());
        let (events_tx, events_rx) = async_channel::bounded(64);
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        let publisher = Publisher {
            latest: Arc::new(ArcSwap::from_pointee(Snapshot::empty(BOOT, 1))),
            wake_tx,
            stop_publishing: false,
        };
        let mut lab = LabRuntime::new(LabConfig::new(42).max_steps(1_000_000));
        let root = lab.state.create_root_region(Budget::INFINITE);
        Rig {
            lab,
            root,
            reducer: Some(Reducer::new(1, BOOT, control_tx, events_tx)),
            publisher: Some(publisher),
            wake_rx: Some(wake_rx),
            control_rx,
            events_rx,
        }
    }

    fn reducer(&mut self) -> &mut Reducer {
        self.reducer
            .as_mut()
            .expect("the reducer is back from the last run")
    }

    fn latest(&self) -> Arc<Snapshot> {
        self.publisher
            .as_ref()
            .expect("the publisher is back from the last run")
            .latest
            .load_full()
    }

    /// Queues `msgs`, drops the sender and runs the loop until it returns.
    fn run(&mut self, msgs: Vec<EngineMsg>) -> Result<(), InvariantViolation> {
        let (tx, rx) = mpsc::channel::<EngineMsg>(msgs.len().max(1));
        for msg in msgs {
            tx.try_send(msg)
                .expect("the channel has room for every message");
        }
        drop(tx);
        let out = self.spawn_run(rx);
        self.finish(&out)
    }

    fn spawn_run(&mut self, mut rx: mpsc::Receiver<EngineMsg>) -> RunOutput {
        let mut reducer = self.reducer.take().expect("one run at a time");
        let mut publisher = self.publisher.take().expect("one run at a time");
        let out: RunOutput = Arc::default();
        let slot = Arc::clone(&out);
        let (task, _handle) = self
            .lab
            .state
            .create_task(self.root, Budget::INFINITE, async move {
                let cx = Cx::current().expect("task has a Cx");
                let result = reducer.run(&cx, &mut rx, &mut publisher).await;
                *slot.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some((reducer, publisher, result));
            })
            .expect("task is created");
        self.lab.scheduler.lock().schedule(task, 0);
        self.lab.run_until_idle();
        out
    }

    fn finish(&mut self, out: &RunOutput) -> Result<(), InvariantViolation> {
        let (reducer, publisher, result) = out
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .expect("run returned");
        self.reducer = Some(reducer);
        self.publisher = Some(publisher);
        result
    }
}

fn health_msg(i: u64) -> EngineMsg {
    EngineMsg::Source(SourceUpdate::Health {
        id: SourceId::Cpu,
        state: SourceState::Running,
        last_error: None,
        t_ns: i,
    })
}

fn health_msgs(n: u64) -> Vec<EngineMsg> {
    (0..n).map(health_msg).collect()
}

fn sweep_msg(t_ns: TimeNs) -> EngineMsg {
    EngineMsg::Source(SourceUpdate::Processes(ProcessSweep {
        observed_start: t_ns,
        observed_end: t_ns,
        records: Vec::new(),
        extras: Vec::new(),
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

#[test]
fn coalesces_100_messages_into_one_publish() {
    let mut rig = Rig::new();
    let before = rig.latest().sequence;
    rig.run(health_msgs(100)).expect("no invariant violation");
    assert_eq!(rig.latest().sequence, before + 1);
    let wake = rig.wake_rx.as_ref().expect("receiver kept");
    assert_eq!(wake.len(), 1, "one wake token");
}

#[test]
fn drain_cap_256_splits_publishes() {
    assert_eq!(DRAIN_MAX, 256);
    let mut rig = Rig::new();
    let before = rig.latest().sequence;
    rig.run(health_msgs(300)).expect("no invariant violation");
    assert_eq!(rig.latest().sequence, before + 2);
    assert_eq!(rig.reducer().sequence, before + 2);
}

#[test]
fn cpu_only_change_reuses_other_arcs() {
    let mut rig = Rig::new();
    rig.run(vec![health_msg(0)])
        .expect("no invariant violation");
    let prev = rig.latest();

    let r = rig.reducer();
    r.series.append(
        CPU_TOTAL,
        1_000_000_000,
        50.0,
        100_000_000,
        SampleFlags::VALID,
    );
    r.mark(ComponentMask::SERIES);
    rig.run(vec![health_msg(1)])
        .expect("no invariant violation");
    let next = rig.latest();

    assert_eq!(next.sequence, prev.sequence + 1);
    assert_eq!(next.series.header.version, prev.series.header.version + 1);
    assert!(!Arc::ptr_eq(&next.series, &prev.series));
    assert!(next.series.get(CPU_TOTAL).is_some());
    assert!(Arc::ptr_eq(&next.system, &prev.system));
    assert!(Arc::ptr_eq(&next.processes, &prev.processes));
    assert!(Arc::ptr_eq(&next.table, &prev.table));
    assert!(Arc::ptr_eq(&next.connections, &prev.connections));
    assert!(Arc::ptr_eq(&next.services, &prev.services));
    assert!(Arc::ptr_eq(&next.startup, &prev.startup));
    assert!(Arc::ptr_eq(&next.inventory, &prev.inventory));
    assert!(Arc::ptr_eq(&next.devices, &prev.devices));
    assert!(Arc::ptr_eq(&next.health, &prev.health));
    assert!(Arc::ptr_eq(&next.windows, &prev.windows));
    assert!(Arc::ptr_eq(&next.details, &prev.details));
    assert!(Arc::ptr_eq(&next.history, &prev.history));
    assert!(Arc::ptr_eq(&next.process_series, &prev.process_series));
    assert!(Arc::ptr_eq(&next.device_details, &prev.device_details));
    let mut changed = smallvec::SmallVec::new();
    assert_eq!(
        next.changed_since(&prev, &mut changed),
        ComponentMask::SERIES
    );
}

#[test]
fn fresh_windows_component_is_unsupported() {
    let mut rig = Rig::new();
    rig.run(vec![health_msg(0)])
        .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.windows.header.validity, Validity::Unsupported);
    assert_eq!(snap.system.header.validity, Validity::WarmingUp);
    assert_eq!((snap.epoch, snap.boot_id), (1, BOOT));
}

#[test]
fn publish_never_blocks_without_reader() {
    let mut rig = Rig::new();
    let mut publisher = rig.publisher.take().expect("publisher");
    for sequence in 1..=10_000 {
        let mut next = Snapshot::empty(BOOT, 1);
        next.sequence = sequence;
        publisher.publish(next);
    }
    assert_eq!(publisher.latest.load().sequence, 10_000);
    assert!(!publisher.stop_publishing);
    let wake = rig.wake_rx.as_ref().expect("receiver kept");
    assert_eq!(wake.len(), 1, "the wake channel holds one token");
}

#[test]
fn closed_wake_stops_publishing() {
    let mut rig = Rig::new();
    drop(rig.wake_rx.take());
    let (tx, rx) = mpsc::channel::<EngineMsg>(4);
    tx.try_send(health_msg(0)).expect("room");
    // The sender stays open, so only the closed wake channel can end the loop.
    let out = rig.spawn_run(rx);
    let result = rig.finish(&out);
    assert!(result.is_ok());
    let publisher = rig.publisher.as_ref().expect("publisher");
    assert!(publisher.stop_publishing);
    assert_eq!(publisher.latest.load().sequence, 1);
    drop(tx);
}

/// Counts each hook call: system samples, process sweeps, device catalogs.
struct CountingSink(Arc<[AtomicU32; 3]>);

impl RecordSink for CountingSink {
    fn on_system_sample(&mut self, _t_ns: TimeNs, _series: &[(SeriesId, Sample)]) {
        self.0[0].fetch_add(1, Ordering::Relaxed);
    }

    fn on_process_sweep(&mut self, _t_ns: TimeNs, _records: &Arc<[ProcessRecord]>) {
        self.0[1].fetch_add(1, Ordering::Relaxed);
    }

    fn on_device_catalog(&mut self, _catalog: &DeviceCatalog) {
        self.0[2].fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn record_sink_called_when_installed() {
    // Without a sink a sweep still applies and publishes.
    let mut rig = Rig::new();
    assert!(rig.reducer().record_sink.is_none());
    rig.run(vec![sweep_msg(1)]).expect("no invariant violation");
    assert_eq!(rig.latest().processes.header.version, 1);

    let counts: Arc<[AtomicU32; 3]> = Arc::default();
    let mut rig = Rig::new();
    rig.reducer().record_sink = Some(Box::new(CountingSink(Arc::clone(&counts))));
    rig.run(vec![sweep_msg(1), sweep_msg(2)])
        .expect("no invariant violation");
    assert_eq!(counts[1].load(Ordering::Relaxed), 2, "once per sweep");
    // Each sweep also records the memory group bands (D-036), even with no processes. The
    // first sweep adds the "Other apps" and "Shared and kernel" devices to the catalog.
    assert_eq!(counts[0].load(Ordering::Relaxed), 2);
    assert_eq!(counts[2].load(Ordering::Relaxed), 1);
}

/// What a `LogSink` saw: each system batch, the sweep count and each catalog's device count.
#[derive(Default)]
struct SinkLog {
    system: Vec<(TimeNs, Vec<(SeriesId, Sample)>)>,
    sweeps: u32,
    catalogs: Vec<usize>,
}

struct LogSink(Arc<Mutex<SinkLog>>);

impl LogSink {
    fn install(rig: &mut Rig) -> Arc<Mutex<SinkLog>> {
        let log: Arc<Mutex<SinkLog>> = Arc::default();
        rig.reducer()
            .set_record_sink(Some(Box::new(LogSink(Arc::clone(&log)))));
        log
    }
}

impl RecordSink for LogSink {
    fn on_system_sample(&mut self, t_ns: TimeNs, series: &[(SeriesId, Sample)]) {
        let mut log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        log.system.push((t_ns, series.to_vec()));
    }

    fn on_process_sweep(&mut self, _t_ns: TimeNs, _records: &Arc<[ProcessRecord]>) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).sweeps += 1;
    }

    fn on_device_catalog(&mut self, catalog: &DeviceCatalog) {
        let mut log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        log.catalogs.push(catalog.entries.len());
    }
}

/// A valid CPU sample with `cores` logical CPUs: 4 package series and 3 per core.
fn cpu_cores_msg(t_ns: TimeNs, cores: u16) -> EngineMsg {
    src(SourceUpdate::Cpu(CpuSample {
        t_ns,
        pressure_t_ns: t_ns,
        totals: CpuTotals {
            util_pct: Metric::valid(10.0),
            kernel_pct: Metric::valid(5.0),
            ..CpuTotals::default()
        },
        irq_pct: 0.0,
        per_cpu: (0..cores)
            .map(|cpu| CpuCoreSample {
                cpu,
                pct: 10.0,
                kernel_pct: 5.0,
                freq_mhz: Some(3000),
                validity: Validity::Valid,
            })
            .collect(),
        freq_mhz: Some(3000),
        temp_c: None,
        temp_validity: Validity::Unsupported,
        topology: None,
        validity: Validity::Valid,
    }))
}

#[test]
fn sink_system_sample_batches() {
    let mut rig = Rig::new();
    let log = LogSink::install(&mut rig);
    // 9 package series (total, kernel, frequency, temperature, package and core power, fastest
    // core, load average and CPU pressure) and 3 per core.
    let cores = 8;
    let expected = 9 + 3 * usize::from(cores);
    rig.run(vec![cpu_cores_msg(SEC, cores)])
        .expect("no invariant violation");
    {
        let log = log.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(log.system.len(), 1, "one call per batch");
        let (t, batch) = &log.system[0];
        assert_eq!(*t, SEC);
        assert_eq!(batch.len(), expected);
        let snap = rig.latest();
        for (id, sample) in batch {
            let view = snap.series.get(*id).expect("the series was appended");
            assert_eq!(view.samples.last(), Some(sample));
        }
    }

    // Another batch kind is its own call with only its own samples: 4 disk, 3 aggregate.
    rig.run(vec![disks_msg(
        2 * SEC,
        vec![(disk_id("nvme0n1", 0), disk_totals(10.0, 1e6))],
    )])
    .expect("no invariant violation");
    let log = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(log.system.len(), 2);
    assert_eq!(log.system[1].0, 2 * SEC);
    assert_eq!(log.system[1].1.len(), 4 + 3);
}

#[test]
fn sink_device_catalog() {
    let mut rig = Rig::new();
    rig.run(vec![health_msg(0)])
        .expect("no invariant violation");
    let log = LogSink::install(&mut rig);
    let disk = disk_id("sda", 1);
    rig.run(vec![src(SourceUpdate::Devices(DeviceList {
        t_ns: SEC,
        kinds: DeviceKinds::DISKS,
        entries: vec![DeviceDesc {
            identity: disk.clone(),
            display_name: Arc::from("sda"),
            parent: None,
            persistent_key: Arc::from("disk:sda"),
            net_kind: None,
            hot_c: None,
        }],
    }))])
    .expect("no invariant violation");
    assert!(rig.latest().devices.find(&disk).is_some());
    let log = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        log.catalogs,
        vec![rig.latest().devices.entries.len()],
        "one call with the published catalog"
    );
    assert!(log.system.is_empty());
}

#[test]
fn history_component_replaced() {
    let mut rig = Rig::new();
    rig.run(vec![health_msg(0)])
        .expect("no invariant violation");
    let prev = rig.latest();
    let points: Arc<[HistoryPoint]> = (0..1024u64)
        .map(|i| HistoryPoint {
            t_ns: i * SEC,
            min: 1.0,
            max: 2.0,
        })
        .collect();
    let series: Arc<[HistorySeries]> = [HistoryMetric::Cpu, HistoryMetric::Memory]
        .into_iter()
        .map(|metric| HistorySeries {
            key: None,
            metric,
            points: Arc::clone(&points),
        })
        .collect();
    // The query goes to the history worker under a new engine id; the answer names that id.
    let (tx, mut history_rx) = mpsc::channel(8);
    let slot = Arc::new(ArcSwapOption::from_pointee(HistoryTx { generation: 1, tx }));
    rig.reducer().history_cmd = Some(HistorySink::new(slot));
    rig.run(vec![cmd(Command::HistoryQuery {
        id: 7,
        range: HistoryRange::Live,
        what: HistoryWhat::TopAt {
            t: 0,
            metric: HistoryMetric::Cpu,
            n: 3,
        },
    })])
    .expect("no invariant violation");
    let engine = match history_rx.try_recv() {
        Ok(HistoryMsg::Query { owner, id, .. }) => {
            assert_eq!(owner, ClientSessionId::LOCAL);
            id
        }
        _ => panic!("the query reached the history worker"),
    };
    let view = Arc::new(HistoryView {
        query_id: engine,
        series: Arc::clone(&series),
        ..HistoryView::default()
    });
    rig.run(vec![src(SourceUpdate::History(HistoryUpdate::View {
        owner: ClientSessionId::LOCAL,
        answers: Some(engine),
        view: Arc::clone(&view),
    }))])
    .expect("no invariant violation");
    let next = rig.latest();
    // The reducer owns the header version, so the view's payload is published, not its `Arc`.
    assert!(Arc::ptr_eq(&next.history.series, &series));
    assert_eq!(next.history.series.len(), 2);
    assert!(next.history.series.iter().all(|s| s.points.len() == 1024));
    assert_eq!(next.history.query_id, 7);
    assert_eq!(next.history.header.validity, Validity::Valid);
    assert_eq!(next.history.header.version, prev.history.header.version + 1);
    let mut changed = SmallVec::new();
    assert_eq!(
        next.changed_since(&prev, &mut changed),
        ComponentMask::HISTORY
    );
}

#[test]
fn sink_removed_stops_calls() {
    let mut rig = Rig::new();
    let log = LogSink::install(&mut rig);
    rig.run(vec![sweep_msg(SEC), cpu_cores_msg(SEC, 2)])
        .expect("no invariant violation");
    let calls = |log: &Arc<Mutex<SinkLog>>| {
        let log = log.lock().unwrap_or_else(PoisonError::into_inner);
        (log.system.len(), log.sweeps, log.catalogs.len())
    };
    let (system, sweeps, catalogs) = calls(&log);
    // One system batch for the memory group bands of the sweep (D-036), one for the CPU.
    assert_eq!((system, sweeps), (2, 1));
    assert!(catalogs >= 1, "the first CPU sample adds its cores");

    rig.reducer().set_record_sink(None);
    assert!(rig.reducer().record_sink.is_none());
    rig.run(vec![
        sweep_msg(2 * SEC),
        cpu_cores_msg(2 * SEC, 4),
        disks_msg(
            2 * SEC,
            vec![(disk_id("nvme1n1", 2), disk_totals(1.0, 1.0))],
        ),
    ])
    .expect("no invariant violation");
    assert_eq!(calls(&log), (system, sweeps, catalogs));
    assert_eq!(rig.latest().processes.header.version, 2);
}

// ---- apply.rs (E09-007) ----

const MS: TimeNs = 1_000_000;

fn src(update: SourceUpdate) -> EngineMsg {
    EngineMsg::Source(update)
}

fn cmd(command: Command) -> EngineMsg {
    EngineMsg::Command(command)
}

fn cpus(n: u16) -> CpuSet {
    let mut set = CpuSet::empty();
    for id in 0..n {
        set.insert(id);
    }
    set
}

fn cpu_msg(t_ns: TimeNs, pct: f32, topology: bool) -> EngineMsg {
    let topology = topology.then(|| {
        Arc::new(CpuTopology {
            online: cpus(2),
            cores: Arc::from([]),
        })
    });
    src(SourceUpdate::Cpu(CpuSample {
        t_ns,
        pressure_t_ns: t_ns,
        totals: CpuTotals {
            util_pct: Metric::valid(pct),
            kernel_pct: Metric::valid(pct / 2.0),
            ..CpuTotals::default()
        },
        irq_pct: 0.0,
        per_cpu: (0..2)
            .map(|cpu| CpuCoreSample {
                cpu,
                pct,
                kernel_pct: 0.0,
                freq_mhz: Some(3000),
                validity: Validity::Valid,
            })
            .collect(),
        freq_mhz: Some(3000),
        temp_c: None,
        temp_validity: Validity::Unsupported,
        topology,
        validity: Validity::Valid,
    }))
}

fn disk_id(name: &str, minor: u32) -> DeviceIdentity {
    DeviceIdentity::Disk {
        major: 259,
        minor,
        name: Arc::from(name),
        wwn_or_serial: None,
    }
}

fn net_id(name: &str, ifindex: u32) -> DeviceIdentity {
    DeviceIdentity::Net {
        netns_ino: 1,
        ifindex,
        name: Arc::from(name),
    }
}

fn disk_totals(active: f32, read: f64) -> DiskTotals {
    DiskTotals {
        device: DeviceIdx(0),
        active_pct: Metric::valid(active),
        read_bps: Metric::valid(read),
        write_bps: Metric::valid(0.0),
        response_ms: Metric::valid(1.0),
        read_total: 0,
        written_total: 0,
        capacity: 0,
        temp_c: Metric::with(Validity::Unsupported),
    }
}

fn net_totals(rx: f64) -> NetTotals {
    NetTotals {
        device: DeviceIdx(0),
        rx_bps: Metric::valid(rx),
        tx_bps: Metric::valid(0.0),
        rx_total: 0,
        tx_total: 0,
        link_speed_mbps: Metric::with(Validity::Unsupported),
        state: LinkState::Up,
    }
}

fn disks_msg(t_ns: TimeNs, disks: Vec<(DeviceIdentity, DiskTotals)>) -> EngineMsg {
    src(SourceUpdate::Disks(DiskSample { t_ns, disks }))
}

fn battery(native_path: &str, pct: f32) -> BatteryDetails {
    BatteryDetails {
        kind: Arc::from("Battery"),
        vendor: Total::default(),
        model: Total::default(),
        serial: Total::default(),
        native_path: Arc::from(native_path),
        percentage: Total {
            value: pct,
            validity: Validity::Valid,
        },
        energy_wh: Total::default(),
        energy_rate_w: Total::default(),
        voltage_v: Total::default(),
        state: Arc::from("Discharging"),
        time_to_full_s: Total::default(),
        time_to_empty_s: Total::default(),
        charge_cycles: Total::default(),
        technology: Arc::from("Li-ion"),
        capacity_pct: Total::default(),
        energy_empty_wh: Total::default(),
        energy_full_wh: Total::default(),
        energy_full_design_wh: Total::default(),
        voltage_min_design_v: Total::default(),
        voltage_max_design_v: Total::default(),
        power_supply: true,
        charge_threshold: None,
        temperature_c: Total::default(),
        history: None,
    }
}

fn text(v: &str) -> Total<Arc<str>> {
    Total {
        value: Arc::from(v),
        validity: Validity::Valid,
    }
}

impl Rig {
    fn idx(&self, id: &DeviceIdentity) -> DeviceIdx {
        self.latest()
            .devices
            .find(id)
            .map(|e| e.idx)
            .expect("device in the catalog")
    }

    fn last_sample(&self, id: SeriesId) -> Sample {
        *self
            .latest()
            .series
            .get(id)
            .expect("series exists")
            .samples
            .last()
            .expect("series has a sample")
    }

    fn commands(&self) -> Arc<[tl_engine::source::QueuedCommand]> {
        self.control_rx.borrow_and_clone().commands
    }
}

#[test]
fn cpu_update_appends_series() {
    let mut rig = Rig::new();
    rig.run(vec![cpu_msg(100 * MS, 50.0, true)])
        .expect("no invariant violation");
    let mut prev = rig.latest();
    for step in 2..=5u64 {
        rig.run(vec![cpu_msg(step * 100 * MS, 50.0, false)])
            .expect("no invariant violation");
        let next = rig.latest();
        assert_eq!(next.series.header.version, prev.series.header.version + 1);
        let view = next.series.get(CPU_TOTAL).expect("CPU_TOTAL exists");
        assert_eq!(view.samples.len() as u64, step);
        let last = view.samples.last().expect("a sample");
        assert_eq!(last.value, 50.0);
        assert!(last.flags.contains(SampleFlags::VALID));
        assert!(!last.flags.contains(SampleFlags::GAP_BEFORE));
        prev = next;
    }
    let core = rig.idx(&DeviceIdentity::CpuLogical { id: 1 });
    assert_eq!(
        rig.last_sample(SeriesId {
            device: core,
            metric: MetricId::CPU_TOTAL
        })
        .value,
        50.0
    );
    assert_eq!(rig.latest().system.cpu_topology.online, cpus(2));
}

/// crw.83: the CPU source runs at 1 s without cores (Processes), stops (Services), and starts
/// again at 10 Hz with cores (Overview). The first core sample counts as 1 s, yet each core
/// series still holds the full 60 s once the samples come at 10 Hz.
#[test]
fn per_core_series_keep_60_s_after_slow_start() {
    let mut rig = Rig::new();
    rig.run(vec![cpu_cores_msg(SEC, 0), cpu_cores_msg(2 * SEC, 0)])
        .expect("no invariant violation");
    let start = 7 * SEC;
    let fast: Vec<_> = (0..700u64)
        .map(|k| cpu_cores_msg(start + k * 100 * MS, 2))
        .collect();
    rig.run(fast).expect("no invariant violation");
    let core = rig.idx(&DeviceIdentity::CpuLogical { id: 0 });
    let snap = rig.latest();
    let view = snap
        .series
        .get(SeriesId {
            device: core,
            metric: MetricId::CPU_TOTAL,
        })
        .expect("core 0 CPU_TOTAL");
    assert_eq!(view.samples.len(), 602);
    let first = view.samples.first().expect("a sample").t_ns;
    let last = view.samples.last().expect("a sample").t_ns;
    assert_eq!(last - first, 601 * 100 * MS, "60.1 s of history");
    rig.passed();
}

/// A CPU sample with the secondary chart's values: package and core watts and the fastest core.
fn cpu_secondary_msg(t_ns: TimeNs, pkg: Metric<f32>, core: Metric<f32>) -> EngineMsg {
    let mut msg = cpu_msg(t_ns, 50.0, false);
    if let EngineMsg::Source(SourceUpdate::Cpu(s)) = &mut msg {
        s.totals.package_power_w = pkg;
        s.totals.core_power_w = core;
        s.totals.freq_fastest_mhz = Metric::valid(5050);
    }
    msg
}

#[test]
fn cpu_secondary_series_fill() {
    let mut rig = Rig::new();
    rig.run(vec![cpu_msg(100 * MS, 50.0, true)])
        .expect("no invariant violation");
    let pkg = rig.idx(&DeviceIdentity::CpuPackage);
    let id = |metric| SeriesId {
        device: pkg,
        metric,
    };
    rig.run(vec![cpu_secondary_msg(
        200 * MS,
        Metric::valid(31.9),
        Metric::valid(18.2),
    )])
    .expect("no invariant violation");
    for (metric, want) in [
        (MetricId::CPU_POWER_PKG, 31.9),
        (MetricId::CPU_POWER_CORE, 18.2),
        (MetricId::CPU_CLOCK_MAX, 5050.0),
    ] {
        let last = rig.last_sample(id(metric));
        assert_eq!(last.value, want, "{metric:?}");
        assert!(last.flags.contains(SampleFlags::VALID), "{metric:?}");
    }

    // Restricted or Unsupported RAPL is a gap, never a measured zero.
    rig.run(vec![cpu_secondary_msg(
        300 * MS,
        Metric::with(Validity::Restricted),
        Metric::with(Validity::Unsupported),
    )])
    .expect("no invariant violation");
    for metric in [MetricId::CPU_POWER_PKG, MetricId::CPU_POWER_CORE] {
        let last = rig.last_sample(id(metric));
        assert!(!last.flags.contains(SampleFlags::VALID), "{metric:?}");
    }
    assert!(
        rig.last_sample(id(MetricId::CPU_CLOCK_MAX))
            .flags
            .contains(SampleFlags::VALID)
    );
}

/// A CPU sample of two cores with two SMT siblings each (CPUs 0-1 and 2-3) and `clocks` per
/// CPU. A `None` clock has no reading.
fn smt_clock_msg(t_ns: TimeNs, clocks: [Option<u32>; 4], bogomips: bool) -> EngineMsg {
    let core = |id: u16, logical: [u16; 2]| CoreInfo {
        id,
        logical: SmallVec::from_slice(&logical),
        l3_group: 0,
        kind: CoreKind::Standard,
    };
    src(SourceUpdate::Cpu(CpuSample {
        t_ns,
        pressure_t_ns: t_ns,
        totals: CpuTotals {
            util_pct: Metric::valid(50.0),
            freq_is_bogomips: bogomips,
            ..CpuTotals::default()
        },
        irq_pct: 0.0,
        per_cpu: (0..4)
            .map(|cpu| CpuCoreSample {
                cpu,
                pct: 50.0,
                kernel_pct: 0.0,
                freq_mhz: clocks[usize::from(cpu)],
                validity: Validity::Valid,
            })
            .collect(),
        freq_mhz: Some(3000),
        temp_c: None,
        temp_validity: Validity::Unsupported,
        topology: Some(Arc::new(CpuTopology {
            online: cpus(4),
            cores: Arc::from([core(0, [0, 1]), core(1, [2, 3])]),
        })),
        validity: Validity::Valid,
    }))
}

/// The `CPU_CORE_CLOCK` series of logical CPU `cpu`'s device, if the snapshot has one.
fn core_clock(rig: &Rig, cpu: u16) -> Option<Arc<[Sample]>> {
    let device = rig.idx(&DeviceIdentity::CpuLogical { id: cpu });
    rig.latest()
        .series
        .get(SeriesId {
            device,
            metric: MetricId::CPU_CORE_CLOCK,
        })
        .map(|view| Arc::clone(&view.samples))
}

#[test]
fn core_clock_is_the_fastest_smt_sibling() {
    let mut rig = Rig::new();
    rig.run(vec![
        smt_clock_msg(100 * MS, [Some(3000), Some(4500), None, Some(2000)], false),
        smt_clock_msg(200 * MS, [Some(3100), Some(2900), None, None], false),
    ])
    .expect("no invariant violation");
    // One series per core, on its lowest CPU; the siblings get none.
    let first = core_clock(&rig, 0).expect("core 0 series on CPU 0");
    let second = core_clock(&rig, 2).expect("core 1 series on CPU 2");
    assert!(core_clock(&rig, 1).is_none());
    assert!(core_clock(&rig, 3).is_none());
    let values = |samples: &[Sample]| -> Vec<Option<f32>> {
        samples
            .iter()
            .map(|s| s.flags.contains(SampleFlags::VALID).then_some(s.value))
            .collect()
    };
    assert_eq!(values(&first), [Some(4500.0), Some(3100.0)]);
    // A sibling without a reading does not count; no reading at all is a gap.
    assert_eq!(values(&second), [Some(2000.0), None]);
    rig.passed();
}

#[test]
fn core_clock_has_no_series_from_bogomips() {
    let mut rig = Rig::new();
    rig.run(vec![
        smt_clock_msg(100 * MS, [Some(6000); 4], true),
        smt_clock_msg(200 * MS, [Some(6000); 4], true),
    ])
    .expect("no invariant violation");
    for cpu in 0..4 {
        assert!(core_clock(&rig, cpu).is_none(), "CPU {cpu}");
    }
    // A running series that switches to BogoMIPS gets a gap, not a BogoMIPS value.
    rig.run(vec![
        smt_clock_msg(300 * MS, [Some(4000); 4], false),
        smt_clock_msg(400 * MS, [Some(6000); 4], true),
    ])
    .expect("no invariant violation");
    let samples = core_clock(&rig, 0).expect("core 0 series");
    let last = samples.last().expect("a sample");
    assert!(!last.flags.contains(SampleFlags::VALID));
    assert_eq!(samples.len(), 2);
    rig.passed();
}

/// Copies the fixture trees in `parts` over each other into a fresh dir.
fn cpu_fixture(name: &str, parts: &[&str]) -> PathBuf {
    fn copy_tree(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).expect("create fixture dir");
        for entry in fs::read_dir(src).expect("list fixture dir") {
            let entry = entry.expect("fixture dir entry");
            let to = dst.join(entry.file_name());
            if entry.file_type().expect("fixture file type").is_dir() {
                copy_tree(&entry.path(), &to);
            } else {
                fs::copy(entry.path(), &to).expect("copy fixture file");
            }
        }
    }
    let fixtures = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../tl-collect/tests/fixtures"
    ));
    let dst = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("lab-reducer-{name}"));
    if dst.exists() {
        fs::remove_dir_all(&dst).expect("remove old fixture copy");
    }
    for part in parts {
        copy_tree(&fixtures.join(part), &dst);
    }
    dst
}

/// The published `freq_is_bogomips` after one CPU worker sample of `dir`.
fn published_bogomips(dir: &Path) -> bool {
    let worker = CpuSource::new(SysRoot::at(dir)).expect("fixture topology reads");
    let clock = Clock {
        boot_ns: 100 * MS,
        mono_ns: 100 * MS,
    };
    let (_, update) = worker.sample_at(clock);
    assert!(matches!(update, SourceUpdate::Cpu(_)), "{update:?}");
    let mut rig = Rig::new();
    rig.run(vec![src(update)]).expect("no invariant violation");
    let bogomips = rig.latest().system.cpu.freq_is_bogomips;
    rig.passed();
    bogomips
}

#[test]
fn cpu_freq_source_bogomips_reaches_snapshot() {
    let bogo = cpu_fixture("bogomips", &["cpu-math/step0", "bogomips-only"]);
    assert!(published_bogomips(&bogo));
    let cpufreq = cpu_fixture("cpufreq", &["cpu-math/step0", "cpufreq-mixed"]);
    assert!(!published_bogomips(&cpufreq));
}

#[test]
fn cpu_per_cpu_clocks_reach_snapshot() {
    // policy0 (CPUs 0-1) reads cpuinfo_avg_freq 4200000 kHz, policy2 (CPUs 2-3)
    // scaling_cur_freq 2800000 kHz.
    let dir = cpu_fixture("per-cpu-clocks", &["cpu-math/step0", "cpufreq-mixed"]);
    let worker = CpuSource::new(SysRoot::at(&dir)).expect("fixture topology reads");
    let mut rig = Rig::new();
    // One slow tick per step, one second apart.
    fn sample(worker: CpuSource, rig: &mut Rig, step: u64) -> (CpuSource, Arc<[Metric<u32>]>) {
        let t = (100 + step * 1000) * MS;
        let (worker, update) = worker.sample_at(Clock {
            boot_ns: t,
            mono_ns: t,
        });
        rig.run(vec![src(update)]).expect("no invariant violation");
        (worker, Arc::clone(&rig.latest().system.cpu.per_cpu_mhz))
    }

    let (worker, first) = sample(worker, &mut rig, 0);
    assert_eq!(first.to_vec(), [4200, 4200, 2800, 2800].map(Metric::valid));

    // The same clocks one second later: the same Arc.
    let (worker, second) = sample(worker, &mut rig, 1);
    assert!(Arc::ptr_eq(&first, &second));

    // policy2 changes: a new Arc with CPUs 2 and 3 changed.
    let cur = dir.join("sys/devices/system/cpu/cpufreq/policy2/scaling_cur_freq");
    fs::write(&cur, "3100000\n").expect("write fixture copy");
    let (_, third) = sample(worker, &mut rig, 2);
    assert!(!Arc::ptr_eq(&second, &third));
    assert_eq!(third.to_vec(), [4200, 4200, 3100, 3100].map(Metric::valid));
    rig.passed();
}

#[test]
fn unknown_disk_identity_is_added() {
    let mut rig = Rig::new();
    let id = disk_id("nvme0n1", 0);
    rig.run(vec![disks_msg(
        SEC,
        vec![(id.clone(), disk_totals(10.0, 1e6))],
    )])
    .expect("no invariant violation");
    let idx = rig.idx(&id);
    let snap = rig.latest();
    assert!(
        snap.series
            .get(SeriesId {
                device: idx,
                metric: MetricId::DISK_READ
            })
            .is_some()
    );
    assert_eq!(snap.system.disks.len(), 1);
    assert_eq!(snap.system.disks[0].0, idx);
    assert_eq!(snap.system.disks[0].1.device, idx);
}

const SEC: TimeNs = 1_000_000_000;

fn query(generation: u64) -> EngineMsg {
    cmd(Command::SetTableQuery(TableQuery {
        generation,
        ..TableQuery::default()
    }))
}

#[test]
fn set_table_query_echoes_generation() {
    let mut rig = Rig::new();
    rig.run(vec![query(6)]).expect("no invariant violation");
    let prev = rig.latest();
    assert_eq!(prev.table.query_generation, 6);
    rig.run(vec![query(7)]).expect("no invariant violation");
    let next = rig.latest();
    assert_eq!(next.table.query_generation, 7);
    assert_eq!(next.table.rows, prev.table.rows);
    let mut changed = SmallVec::new();
    assert!(
        next.changed_since(&prev, &mut changed)
            .contains(ComponentMask::TABLE)
    );
}

#[test]
fn table_totals_follow_system_and_sweep() {
    let mut rig = Rig::new();
    let mut sweep = sweep_msg(SEC);
    if let EngineMsg::Source(SourceUpdate::Processes(s)) = &mut sweep {
        s.system_threads = 42;
        s.file_nr = Some(1234);
    }
    rig.run(vec![cpu_msg(SEC, 50.0, true), sweep])
        .expect("no invariant violation");
    let totals = rig.latest().table.totals.clone();
    assert_eq!(totals.cpu_pct.value, 50.0);
    assert_eq!(totals.cpu_pct.validity, Validity::Valid);
    assert_eq!(totals.threads.value, 42);
    assert_eq!(totals.handles.value, 1234);

    // A query change alone recomputes them too.
    rig.run(vec![cpu_msg(2 * SEC, 75.0, false), query(3)])
        .expect("no invariant violation");
    let table = &rig.latest().table;
    assert_eq!(table.totals.cpu_pct.value, 75.0);
    assert_eq!(table.query_generation, 3);
}

/// tasklens-9o0.36: Threads comes from the CPU worker's loadavg count. Without a sweep it still
/// reaches the system snapshot; with a sweep the header shows the same count, not the sweep's sum.
/// `table_totals_follow_system_and_sweep` covers the sweep fallback when the CPU count is not
/// readable.
#[test]
fn threads_from_loadavg_with_and_without_sweep() {
    let with_threads = |t_ns, threads| {
        let mut msg = cpu_msg(t_ns, 50.0, t_ns == SEC);
        if let EngineMsg::Source(SourceUpdate::Cpu(s)) = &mut msg {
            s.totals.threads = threads;
        }
        msg
    };
    let mut rig = Rig::new();
    rig.run(vec![with_threads(SEC, Metric::valid(6667))])
        .expect("no invariant violation");
    assert_eq!(rig.latest().system.cpu.threads, Metric::valid(6667));

    let mut sweep = sweep_msg(2 * SEC);
    if let EngineMsg::Source(SourceUpdate::Processes(s)) = &mut sweep {
        s.system_threads = 42;
    }
    rig.run(vec![with_threads(2 * SEC, Metric::valid(6668)), sweep])
        .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.system.cpu.threads, Metric::valid(6668));
    assert_eq!(snap.table.totals.threads.value, 6668);
    assert_eq!(snap.table.totals.threads.validity, Validity::Valid);

    // An unreadable loadavg stays Missing in the snapshot; the header falls back to the sweep.
    let mut sweep = sweep_msg(3 * SEC);
    if let EngineMsg::Source(SourceUpdate::Processes(s)) = &mut sweep {
        s.system_threads = 42;
    }
    rig.run(vec![
        with_threads(3 * SEC, Metric::with(Validity::Missing)),
        sweep,
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.system.cpu.threads.validity, Validity::Missing);
    assert_eq!(snap.table.totals.threads.value, 42);
}

#[test]
fn refresh_now_is_forwarded() {
    let mut rig = Rig::new();
    rig.run(vec![cmd(Command::RefreshNow(SourceId::Cpu))])
        .expect("no invariant violation");
    let before = rig.commands().last().expect("one command").seq;
    rig.run(vec![cmd(Command::RefreshNow(SourceId::Startup))])
        .expect("no invariant violation");
    let commands = rig.commands();
    let last = commands.last().expect("a command");
    assert_eq!(last.seq, before + 1);
    assert_eq!(last.target, SourceId::Startup);
    assert_eq!(last.command, WorkerCommand::RefreshNow);
}

#[test]
fn forward_queue_keeps_newest_64() {
    let mut rig = Rig::new();
    let progress = Arc::clone(&rig.control_rx.borrow_and_clone().progress);
    let msgs = (0..70)
        .map(|_| cmd(Command::RefreshNow(SourceId::Disk)))
        .collect();
    rig.run(msgs).expect("no invariant violation");
    let control = rig.control_rx.borrow_and_clone();
    let seqs: Vec<u64> = control.commands.iter().map(|c| c.seq).collect();
    assert_eq!(seqs, (7..=70).collect::<Vec<u64>>());
    // R-276: forwarding keeps the session's progress Arc.
    assert!(Arc::ptr_eq(&control.progress, &progress));
}

fn action(id: u64) -> ActionRequest {
    ActionRequest {
        id: ActionId(id),
        kind: ActionKind::Signal(Signal::Term),
        targets: SmallVec::new(),
        privileged: false,
    }
}

#[test]
fn action_without_gate_is_rejected_unsupported() {
    let mut rig = Rig::new();
    rig.run(vec![cmd(Command::Action(action(9)))])
        .expect("no invariant violation");
    let event = rig.events_rx.try_recv().expect("one event");
    assert_eq!(
        event,
        ActionEvent {
            id: ActionId(9),
            target: None,
            state: ActionState::Rejected(RejectReason::Unsupported),
        }
    );
    assert!(rig.events_rx.try_recv().is_err(), "exactly one event");
}

#[test]
fn resume_bumps_reset_and_gaps() {
    let mut rig = Rig::new();
    let disk = disk_id("sda", 0);
    rig.run(vec![
        cpu_msg(SEC, 10.0, true),
        disks_msg(SEC, vec![(disk.clone(), disk_totals(1.0, 1.0))]),
    ])
    .expect("no invariant violation");
    let before = rig.control_rx.borrow_and_clone().reset_generation;
    rig.run(vec![src(SourceUpdate::ResumeDetected {
        id: SourceId::Logind,
        t_ns: 2 * SEC,
    })])
    .expect("no invariant violation");
    assert_eq!(
        rig.control_rx.borrow_and_clone().reset_generation,
        before + 1
    );
    rig.run(vec![
        cpu_msg(3 * SEC, 10.0, false),
        disks_msg(3 * SEC, vec![(disk.clone(), disk_totals(1.0, 1.0))]),
    ])
    .expect("no invariant violation");
    let disk_idx = rig.idx(&disk);
    let snap = rig.latest();
    for view in snap.series.series.iter() {
        let last = view.samples.last().expect("a sample");
        assert!(
            last.flags.contains(SampleFlags::GAP_BEFORE),
            "{:?} has no gap",
            view.id
        );
    }
    assert!(
        snap.series
            .get(SeriesId {
                device: disk_idx,
                metric: MetricId::DISK_ACTIVE
            })
            .is_some()
    );
}

#[test]
fn aggregate_disk_max_and_sum() {
    let mut rig = Rig::new();
    rig.run(vec![disks_msg(
        SEC,
        vec![
            (disk_id("sda", 0), disk_totals(30.0, 1_000_000.0)),
            (disk_id("sdb", 16), disk_totals(70.0, 2_000_000.0)),
        ],
    )])
    .expect("no invariant violation");
    let agg = rig.idx(&DeviceIdentity::Aggregate(AggregateKind::Disks));
    let active = rig.last_sample(SeriesId {
        device: agg,
        metric: MetricId::DISK_ACTIVE,
    });
    let read = rig.last_sample(SeriesId {
        device: agg,
        metric: MetricId::DISK_READ,
    });
    assert_eq!(active.value, 70.0);
    assert_eq!(read.value, 3_000_000.0);
    assert!(read.flags.contains(SampleFlags::VALID));
}

fn net_desc(id: DeviceIdentity, kind: NetKind) -> DeviceDesc {
    DeviceDesc {
        identity: id,
        display_name: Arc::from("if"),
        parent: None,
        persistent_key: Arc::from("net:if"),
        net_kind: Some(kind),
        hot_c: None,
    }
}

/// The engine counts every adapter kind whatever a window shows: `aggregate:net` is the total of
/// all kinds and `aggregate:net:<kind>` the total of each kind, 0 for a kind with no adapter.
/// With no window open the history sink gets every one of them, under its persistent key
/// (tasklens-q4x76.22).
#[test]
fn aggregate_net_counts_every_kind_with_no_window() {
    let mut rig = Rig::new();
    let (tx, mut metric_rx) = mpsc::channel(64);
    let slot = Arc::new(ArcSwapOption::from_pointee(MetricTx { generation: 1, tx }));
    rig.reducer().metric_sink = Some(MetricSink::new(slot));
    let (eno1, wlan0, docker0) = (net_id("eno1", 2), net_id("wlan0", 3), net_id("docker0", 4));
    rig.run(vec![
        src(SourceUpdate::Devices(DeviceList {
            t_ns: SEC,
            kinds: DeviceKinds::NETS,
            entries: vec![
                net_desc(eno1.clone(), NetKind::Wired),
                net_desc(wlan0.clone(), NetKind::Wireless),
                net_desc(docker0.clone(), NetKind::Virtual),
            ],
        })),
        src(SourceUpdate::Nets(NetSample {
            t_ns: SEC,
            nets: vec![
                (eno1, net_totals(5000.0)),
                (wlan0, net_totals(300.0)),
                (docker0, net_totals(700.0)),
            ],
        })),
    ])
    .expect("no invariant violation");
    let rx_of = |rig: &Rig, kind: AggregateKind| {
        let device = rig.idx(&DeviceIdentity::Aggregate(kind));
        rig.last_sample(SeriesId {
            device,
            metric: MetricId::NET_RX,
        })
        .value
    };
    assert_eq!(rx_of(&rig, AggregateKind::Nets), 6000.0);
    assert_eq!(rx_of(&rig, AggregateKind::NetsOf(NetKind::Wired)), 5000.0);
    assert_eq!(rx_of(&rig, AggregateKind::NetsOf(NetKind::Wireless)), 300.0);
    assert_eq!(rx_of(&rig, AggregateKind::NetsOf(NetKind::Virtual)), 700.0);
    // A kind with no adapter has a valid total of 0.
    for kind in [NetKind::VpnTunnel, NetKind::Other] {
        let device = rig.idx(&DeviceIdentity::Aggregate(AggregateKind::NetsOf(kind)));
        let last = rig.last_sample(SeriesId {
            device,
            metric: MetricId::NET_RX,
        });
        assert_eq!(last.value, 0.0, "{kind:?}");
        assert!(last.flags.contains(SampleFlags::VALID), "{kind:?}");
    }

    // docker0 goes away. Its kind still gets a sample, 0, so a history bucket that holds both
    // samples has as many virtual samples as total samples: the total's mean (6000 + 5300) / 2
    // minus the virtual mean (700 + 0) / 2 is the mean of the other kinds, 5300.
    let (eno1, wlan0) = (net_id("eno1", 2), net_id("wlan0", 3));
    rig.run(vec![src(SourceUpdate::Nets(NetSample {
        t_ns: 2 * SEC,
        nets: vec![(eno1, net_totals(5000.0)), (wlan0, net_totals(300.0))],
    }))])
    .expect("no invariant violation");
    assert_eq!(rx_of(&rig, AggregateKind::Nets), 5300.0);
    assert_eq!(rx_of(&rig, AggregateKind::NetsOf(NetKind::Virtual)), 0.0);

    // What the history worker would store: the catalog keys and the samples.
    let mut keys = Vec::new();
    let mut stored: Vec<(SeriesId, f32)> = Vec::new();
    while let Ok(msg) = metric_rx.try_recv() {
        match msg {
            MetricMsg::Catalog(c) => {
                keys = c
                    .entries
                    .iter()
                    .map(|e| e.persistent_key.to_string())
                    .collect();
            }
            MetricMsg::System(batch) => {
                stored.extend(batch.iter().map(|(id, s)| (*id, s.value)));
            }
            _ => {}
        }
    }
    for key in [
        "aggregate:net",
        "aggregate:net:wired",
        "aggregate:net:wireless",
        "aggregate:net:vpn",
        "aggregate:net:virtual",
        "aggregate:net:other",
    ] {
        assert!(keys.iter().any(|k| k == key), "{key} not in {keys:?}");
    }
    let rx = |kind: AggregateKind| {
        let device = rig.idx(&DeviceIdentity::Aggregate(kind));
        stored
            .iter()
            .filter(|(id, _)| {
                *id == SeriesId {
                    device,
                    metric: MetricId::NET_RX,
                }
            })
            .map(|(_, v)| *v)
            .collect::<Vec<_>>()
    };
    // The sink drops what it gets before it has a catalog, so it may miss the first sample;
    // either way each kind has as many samples as the total.
    let total = rx(AggregateKind::Nets);
    assert_eq!(total.last(), Some(&5300.0), "{total:?}");
    let virt = rx(AggregateKind::NetsOf(NetKind::Virtual));
    assert_eq!(virt.len(), total.len(), "{virt:?}");
    assert_eq!(virt.last(), Some(&0.0));
    let vpn = rx(AggregateKind::NetsOf(NetKind::VpnTunnel));
    assert_eq!(vpn.len(), total.len(), "{vpn:?}");
    assert!(vpn.iter().all(|&v| v == 0.0), "{vpn:?}");
}

#[test]
fn battery_details_append_battery_pct() {
    let mut rig = Rig::new();
    let bat0 = DeviceIdentity::Battery {
        native_path: Arc::from("BAT0"),
    };
    rig.run(vec![health_msg(0)])
        .expect("no invariant violation");
    let prev = rig.latest();
    rig.run(vec![src(SourceUpdate::DeviceDetails(
        DeviceDetailsUpdate::Batteries(vec![(bat0.clone(), battery("BAT0", 81.0))]),
    ))])
    .expect("no invariant violation");
    let next = rig.latest();
    let idx = rig.idx(&bat0);
    let pct = rig.last_sample(SeriesId {
        device: idx,
        metric: MetricId::BATTERY_PCT,
    });
    assert_eq!(pct.value, 81.0);
    assert_eq!(next.device_details.batteries.len(), 1);
    let mut changed = SmallVec::new();
    assert!(
        next.changed_since(&prev, &mut changed)
            .contains(ComponentMask::DEVICE_DETAILS)
    );
}

#[test]
fn battery_power_is_signed_by_state() {
    let mut rig = Rig::new();
    let bat0 = DeviceIdentity::Battery {
        native_path: Arc::from("BAT0"),
    };
    let mouse = DeviceIdentity::Battery {
        native_path: Arc::from("hidpp_battery_0"),
    };
    rig.run(vec![health_msg(0)])
        .expect("no invariant violation");
    let with_rate = |path: &str, state: &str, supply: bool| {
        let mut b = battery(path, 50.0);
        b.energy_rate_w = Total {
            value: 12.4,
            validity: Validity::Valid,
        };
        b.state = Arc::from(state);
        b.power_supply = supply;
        b
    };
    let send = |rig: &mut Rig, state: &str| {
        rig.run(vec![src(SourceUpdate::DeviceDetails(
            DeviceDetailsUpdate::Batteries(vec![
                (bat0.clone(), with_rate("BAT0", state, true)),
                (mouse.clone(), with_rate("hidpp_battery_0", state, false)),
            ]),
        ))])
        .expect("no invariant violation");
        let idx = rig.idx(&bat0);
        rig.last_sample(SeriesId {
            device: idx,
            metric: MetricId::BATTERY_POWER,
        })
        .value
    };
    assert_eq!(send(&mut rig, "Discharging"), -12.4);
    assert_eq!(send(&mut rig, "Charging"), 12.4);
    assert_eq!(send(&mut rig, "Fully charged"), 0.0);
    let idx = rig.idx(&mouse);
    assert!(
        rig.latest()
            .series
            .get(SeriesId {
                device: idx,
                metric: MetricId::BATTERY_POWER,
            })
            .is_none(),
        "a peripheral has no power series"
    );
}

/// crw.107: a battery update hands its charge and power samples to the sinks as one system
/// batch, so the device metric history stores them.
#[test]
fn battery_samples_reach_the_sinks() {
    let mut rig = Rig::new();
    let log = LogSink::install(&mut rig);
    let bat0 = DeviceIdentity::Battery {
        native_path: Arc::from("BAT0"),
    };
    let mut b = battery("BAT0", 64.0);
    b.power_supply = true;
    b.state = Arc::from("Discharging");
    b.energy_rate_w = Total {
        value: 7.5,
        validity: Validity::Valid,
    };
    rig.run(vec![src(SourceUpdate::DeviceDetails(
        DeviceDetailsUpdate::Batteries(vec![(bat0.clone(), b)]),
    ))])
    .expect("no invariant violation");
    let idx = rig.idx(&bat0);
    let log = log.lock().unwrap_or_else(PoisonError::into_inner);
    let (_, batch) = log.system.last().expect("a battery batch");
    let got: Vec<(SeriesId, f32)> = batch.iter().map(|(id, s)| (*id, s.value)).collect();
    let id = |metric| SeriesId {
        device: idx,
        metric,
    };
    assert_eq!(
        got,
        [
            (id(MetricId::BATTERY_PCT), 64.0),
            (id(MetricId::BATTERY_POWER), -7.5)
        ]
    );
}

#[test]
fn on_battery_publishes_only_on_change() {
    let mut rig = Rig::new();
    rig.run(vec![health_msg(0)])
        .expect("no invariant violation");
    let on = |on| {
        src(SourceUpdate::DeviceDetails(DeviceDetailsUpdate::OnBattery(
            on,
        )))
    };
    let prev = rig.latest();
    rig.run(vec![on(Some(true))])
        .expect("no invariant violation");
    let next = rig.latest();
    assert_eq!(next.device_details.on_battery, Some(true));
    let mut changed = SmallVec::new();
    assert!(
        next.changed_since(&prev, &mut changed)
            .contains(ComponentMask::DEVICE_DETAILS)
    );
    rig.run(vec![on(Some(true))])
        .expect("no invariant violation");
    let same = rig.latest();
    assert!(
        Arc::ptr_eq(&same.device_details, &next.device_details),
        "an unchanged state keeps the component"
    );
}

#[test]
fn disk_details_merge_by_source() {
    let mut rig = Rig::new();
    let sda = disk_id("sda", 0);
    let from_udisks = DiskDetails {
        model: text("X"),
        ejectable: true,
        ..DiskDetails::default()
    };
    let from_sysfs = DiskDetails {
        model: text("Y"),
        scheduler: text("mq-deadline"),
        kind: Arc::from("SSD"),
        ..DiskDetails::default()
    };
    rig.run(vec![
        src(SourceUpdate::DeviceDetails(DeviceDetailsUpdate::Disks {
            from: SourceId::Udisks,
            entries: vec![(sda.clone(), from_udisks)],
        })),
        src(SourceUpdate::DeviceDetails(DeviceDetailsUpdate::Disks {
            from: SourceId::Disk,
            entries: vec![(sda.clone(), from_sysfs)],
        })),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    let [(idx, disk)] = &*snap.device_details.disks else {
        panic!("one disk record");
    };
    assert_eq!(*idx, rig.idx(&sda));
    assert_eq!(&*disk.model.value, "X");
    assert!(disk.ejectable);
    assert_eq!(&*disk.scheduler.value, "mq-deadline");
    assert_eq!(&*disk.kind, "SSD");

    // A UDisks list without the disk drops the UDisks fields.
    rig.run(vec![src(SourceUpdate::DeviceDetails(
        DeviceDetailsUpdate::Disks {
            from: SourceId::Udisks,
            entries: Vec::new(),
        },
    ))])
    .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(&*snap.device_details.disks[0].1.model.value, "Y");
    assert!(!snap.device_details.disks[0].1.ejectable);
}

#[test]
fn device_commands_forward_to_owner() {
    let mut rig = Rig::new();
    let disk: Arc<str> = Arc::from("sda");
    let cases = [
        (DeviceCommand::FetchPublicIp, SourceId::Inventory),
        (
            DeviceCommand::SmartRead {
                disk: disk.clone(),
                update: false,
            },
            SourceId::Udisks,
        ),
        (DeviceCommand::Eject { seq: 1, disk }, SourceId::Udisks),
        (
            DeviceCommand::BatteryHistory {
                native_path: Arc::from("BAT0"),
            },
            SourceId::UPower,
        ),
    ];
    for (device, target) in cases {
        rig.run(vec![cmd(Command::Device(device.clone()))])
            .expect("no invariant violation");
        let commands = rig.commands();
        let last = commands.last().expect("a command");
        assert_eq!(last.target, target);
        assert_eq!(last.command, WorkerCommand::Device(device));
    }
}

#[test]
fn helper_session_without_tx_is_dropped() {
    let mut rig = Rig::new();
    assert!(rig.reducer().helper_tx.is_none());
    rig.run(vec![
        cmd(Command::StartHelperSession),
        cmd(Command::EndHelperSession),
        cmd(Command::SetupStatus),
    ])
    .expect("no invariant violation");
    assert!(rig.commands().is_empty(), "nothing forwarded to workers");
}

#[test]
fn helper_session_with_tx_is_sent() {
    let mut rig = Rig::new();
    let (tx, mut rx) = mpsc::channel(4);
    rig.reducer().helper_tx = Some(tx);
    rig.run(vec![
        cmd(Command::StartHelperSession),
        cmd(Command::RunSetup {
            step: SetupStep::RaplEnable,
        }),
    ])
    .expect("no invariant violation");
    use tl_engine::reducer::HelperCommand;
    assert_eq!(rx.try_recv().ok(), Some(HelperCommand::Start));
    assert_eq!(
        rx.try_recv().ok(),
        Some(HelperCommand::RunSetup(SetupStep::RaplEnable))
    );
}

fn every_source_update() -> Vec<SourceUpdate> {
    vec![
        SourceUpdate::Health {
            id: SourceId::Connections,
            state: SourceState::Failed,
            last_error: Some(Arc::from("boom")),
            t_ns: 0,
        },
        SourceUpdate::ResumeDetected {
            id: SourceId::Logind,
            t_ns: 0,
        },
        SourceUpdate::Sleep {
            entering: true,
            t_ns: 0,
        },
        SourceUpdate::Cpu(CpuSample {
            t_ns: SEC,
            pressure_t_ns: SEC,
            totals: CpuTotals::default(),
            irq_pct: 0.0,
            per_cpu: Vec::new(),
            freq_mhz: None,
            temp_c: None,
            temp_validity: Validity::default(),
            topology: None,
            validity: Validity::WarmingUp,
        }),
        SourceUpdate::Memory(MemorySample {
            t_ns: SEC,
            totals: MemoryTotals {
                validity: Validity::Valid,
                committed: 5,
                ..MemoryTotals::default()
            },
            zram: Box::default(),
            swap_in_flags: SampleFlags::empty(),
            validity: Validity::Valid,
        }),
        SourceUpdate::Disks(DiskSample {
            t_ns: SEC,
            disks: vec![(disk_id("sda", 0), disk_totals(1.0, 1.0))],
        }),
        SourceUpdate::Nets(NetSample {
            t_ns: SEC,
            nets: vec![(net_id("eno1", 2), net_totals(1.0))],
        }),
        SourceUpdate::Sensors(SensorSample {
            t_ns: SEC,
            readings: Vec::new(),
        }),
        SourceUpdate::Devices(DeviceList {
            t_ns: SEC,
            kinds: DeviceKinds::DISKS,
            entries: Vec::new(),
        }),
        SourceUpdate::Gpu(GpuSample {
            t_ns: SEC,
            devices: vec![(
                DeviceIdentity::Gpu {
                    uuid: [0; 16],
                    pci_bus_id: Arc::from("0000:01:00.0"),
                },
                GpuTotals {
                    groups: Default::default(),
                    vram_groups: Default::default(),
                    device: DeviceIdx(0),
                    util_pct: Metric::valid(5.0),
                    mem_util_pct: Metric::default(),
                    mem_used: Metric::valid(1024),
                    mem_total: Metric::valid(4096),
                    shared_used: Metric::default(),
                    shared_total: Metric::default(),
                    enc_pct: Metric::default(),
                    dec_pct: Metric::default(),
                    mem_reserved: Metric::default(),
                    enc_sessions: Metric::default(),
                    enc_dec_shared: false,
                    temp_c: Metric::default(),
                    temp_edge_c: Metric::default(),
                    temp_junction_c: Metric::default(),
                    temp_mem_c: Metric::default(),
                    power_w: Metric::default(),
                    power_limit_w: Metric::default(),
                    clock_gfx_mhz: Metric::default(),
                    clock_mem_mhz: Metric::default(),
                    fan_pct: Metric::default(),
                    pcie_rx_bps: Metric::default(),
                    pcie_tx_bps: Metric::default(),
                    engines: Default::default(),
                    throttling: Default::default(),
                    fdinfo_partial: false,
                    energy_since_boot: Metric::default(),
                    clock_video_mhz: Metric::default(),
                    pstate: Metric::default(),
                    clock_event_reasons: Metric::default(),
                    fan_rpm: Metric::default(),
                    pcie_gen: Metric::default(),
                    pcie_width: Metric::default(),
                    info: Arc::default(),
                },
            )],
            processes: Some(Vec::new()),
            drm_processes: None,
        }),
        SourceUpdate::GpuInfo(GpuInfoUpdate {
            devices: vec![GpuStaticInfo {
                identity: DeviceIdentity::Gpu {
                    uuid: [0; 16],
                    pci_bus_id: Arc::from("0000:01:00.0"),
                },
                name: Arc::from("Card"),
                mem_total: 0,
                power_limit_mw: None,
                driver: Arc::from(""),
                nvml: Arc::from(""),
                supports_process_util: false,
                persistent_key: Arc::from("gpu:0000:01:00.0"),
                hot_c: None,
            }],
        }),
        SourceUpdate::GpuApiVersions(ApiVersions {
            devices: Vec::new(),
        }),
        SourceUpdate::Processes(ProcessSweep {
            observed_start: SEC,
            observed_end: SEC,
            records: Vec::new(),
            extras: Vec::new(),
            extras_p2: Vec::new(),
            app_stats: Vec::new(),
            app_names: Vec::new(),
            unit_stats: Vec::new(),
            system_threads: 0,
            file_nr: None,
            online_cpus: 1,
            low_memory: None,
            cpu: None,
        }),
        SourceUpdate::Details(tl_engine::update::DetailsUpdate::Pss {
            t_ns: 0,
            entries: Vec::new(),
        }),
        SourceUpdate::Connections(ConnectionsUpdate {
            t_ns: 0,
            records: Vec::new(),
            validity: Validity::default(),
            attribution: Default::default(),
        }),
        SourceUpdate::ConnectionsDestroySupport(true),
        SourceUpdate::Services(ServicesUpdate {
            user_starts_us: Vec::new(),
            manager: Manager::System,
            state: ManagerState::default(),
            units: Vec::new(),
            details: Vec::new(),
            backend: ServiceBackend::Systemd,
            validity: Validity::default(),
        }),
        SourceUpdate::Startup(StartupUpdate {
            entries: Vec::new(),
            validity: Validity::default(),
        }),
        SourceUpdate::Inventory(Box::default()),
        SourceUpdate::Windows(Box::default()),
        SourceUpdate::History(HistoryUpdate::Started { generation: 1 }),
        SourceUpdate::DeviceDetails(DeviceDetailsUpdate::Cpu(Arc::default())),
        SourceUpdate::DeviceDetails(DeviceDetailsUpdate::Memory(Arc::default())),
        SourceUpdate::DeviceDetails(DeviceDetailsUpdate::Nets {
            from: SourceId::NetworkManager,
            entries: Vec::new(),
        }),
        SourceUpdate::Helper(HelperUpdate {
            state: HelperState::default(),
            start: None,
        }),
        SourceUpdate::Setup(Arc::default()),
        SourceUpdate::ColorScheme(1),
    ]
}

fn every_command() -> Vec<Command> {
    let key = ProcessKey {
        start_ticks: 100,
        boot_id: BOOT,
        pid: 7,
    };
    vec![
        Command::SetTableQuery(TableQuery::default()),
        Command::SetSysTableQuery(SysTableQuery {
            table: SysTable::Startup,
            generation: 1,
            sort: SysSortSpec {
                column: SysColumnId::all(SysTable::Startup)[0],
                ascending: true,
            },
            filter: Arc::from(""),
            expanded: Arc::from([]),
            services: None,
        }),
        Command::Action(action(1)),
        Command::RefreshNow(SourceId::Cpu),
        Command::ResetBaselines,
        Command::ReprobeSource(SourceId::Sensors),
        Command::KWin(KWinCommand::Pick { seq: 1 }),
        Command::DetailRefresh {
            target: DetailTarget::Process(key),
            tab: DetailTab::General,
        },
        Command::ComputeHashes(key),
        Command::VerifyPackage(key),
        Command::StringScan {
            scan: ScanId(1),
            key,
            opts: StringScanOpts::default(),
        },
        Command::CancelStringScan(ScanId(1)),
        Command::HandleSearch {
            search: SearchId(1),
            pattern: Arc::from("libc"),
            include_maps: false,
            privileged: false,
        },
        Command::CancelHandleSearch(SearchId(1)),
        Command::HistoryQuery {
            id: 1,
            range: HistoryRange::Live,
            what: HistoryWhat::TopAt {
                t: 0,
                metric: HistoryMetric::Cpu,
                n: 3,
            },
        },
        Command::HistoryDelete {
            keys: Arc::from([key]),
        },
        Command::SetupStatus,
        Command::RunSetup {
            step: SetupStep::RaplEnable,
        },
        Command::Device(DeviceCommand::FetchPublicIp),
        Command::StartHelperSession,
        Command::EndHelperSession,
    ]
}

#[test]
fn every_variant_applies_without_panic() {
    let mut rig = Rig::new();
    let mut msgs: Vec<EngineMsg> = every_source_update().into_iter().map(src).collect();
    msgs.extend(every_command().into_iter().map(cmd));
    msgs.push(EngineMsg::ActionFinished { id: ActionId(1) });
    msgs.push(EngineMsg::Tick);
    rig.run(msgs).expect("no invariant violation");
    let snap = rig.latest();
    // The Connections update after the Failed health carries its own validity (E09-027).
    assert_eq!(snap.connections.header.validity, Validity::WarmingUp);
    assert_eq!(snap.system.color_scheme, 1);
    assert_eq!(snap.inventory.memory.peak_committed_bytes.value, 5);
    // 11 forwarded variants, plus `RefreshNow` to Disk, Net and Sensors from the resume. The
    // two history commands go to the history sink instead, which this rig does not install.
    assert_eq!(
        rig.commands().len(),
        14,
        "one queued command per forwarded variant"
    );
}

// ---- Sequence, versions and Tick effects (E09, ADR-005, ADR-008, ADR-013) ----

impl Rig {
    /// Runs the lab to quiescence and checks its oracles.
    fn passed(mut self) {
        let report = self.lab.run_until_quiescent_with_report();
        assert!(report.lab_test_passed(), "{report:?}");
    }
}

/// xorshift64, so the message mix is the same on every run.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn proc_key(pid: u32) -> ProcessKey {
    ProcessKey {
        start_ticks: u64::from(pid) * 10,
        boot_id: BOOT,
        pid,
    }
}

fn proc_record(pid: u32) -> ProcessRecord {
    ProcessRecord {
        key: proc_key(pid),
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

/// A sweep at `t_ns` that sees the processes `pids`, with index aligned extras.
fn sweep_of(t_ns: TimeNs, pids: &[u32]) -> EngineMsg {
    let mut sweep = sweep_msg(t_ns);
    if let EngineMsg::Source(SourceUpdate::Processes(s)) = &mut sweep {
        s.records = pids.iter().map(|&pid| proc_record(pid)).collect();
        s.extras = pids.iter().map(|_| proc_extras()).collect();
    }
    sweep
}

fn ticks(n: u64) -> Vec<EngineMsg> {
    (0..n).map(|_| EngineMsg::Tick).collect()
}

#[test]
fn sequence_strictly_increases_over_1000_mixed_messages() {
    let mut rig = Rig::new();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut prev = rig.latest().sequence;
    let mut sent = 0u64;
    let mut publishes = 0u64;
    while sent < 1000 {
        // Batches of 1 to 4 messages, each batch one publish.
        let size = (1 + rng.below(4)).min(1000 - sent);
        let mut batch = Vec::new();
        for _ in 0..size {
            sent += 1;
            let t = sent * 100 * MS;
            batch.push(match rng.below(4) {
                0 => cpu_msg(t, rng.below(100) as f32, sent == 1),
                1 => sweep_of(t, &[1, 2 + (rng.below(3) as u32)]),
                2 => query(sent),
                _ => EngineMsg::Tick,
            });
        }
        rig.run(batch).expect("no invariant violation");
        let next = rig.latest().sequence;
        assert_eq!(next, prev + 1, "publish after {sent} messages");
        assert_eq!(rig.reducer().sequence, next);
        prev = next;
        publishes += 1;
    }
    assert!(publishes >= 250, "{publishes} publishes");
    rig.passed();
}

#[test]
fn component_versions_bump_only_when_changed() {
    let mut rig = Rig::new();
    rig.run(vec![cpu_msg(SEC, 50.0, true), sweep_of(SEC, &[1])])
        .expect("no invariant violation");
    let prev = rig.latest();
    assert!(prev.series.header.version > 0);

    rig.run(vec![sweep_of(2 * SEC, &[1, 2])])
        .expect("no invariant violation");
    let next = rig.latest();
    assert!(next.processes.header.version > prev.processes.header.version);
    assert!(next.table.header.version > prev.table.header.version);
    // A sweep appends only the memory group series (D-036); the CPU series keeps its `Arc`.
    let cpu = |snap: &Snapshot| Arc::clone(snap.series.get(CPU_TOTAL).expect("CPU series"));
    assert!(Arc::ptr_eq(&cpu(&next), &cpu(&prev)));
    assert!(
        next.series
            .series
            .iter()
            .filter(|v| v.id.metric != MetricId::MEM_GROUP)
            .all(|v| prev.series.get(v.id).is_some_and(|p| Arc::ptr_eq(p, v)))
    );
    assert_eq!(next.processes.records.len(), 2);
    rig.passed();
}

/// The reducer reads CLOCK_BOOTTIME on `Tick`, so the test places the last CPU sample `n`
/// seconds in the past: the same as `n` one-second ticks after the source stopped. Returns
/// the newest `CPU_TOTAL` flags and the CPU health state after `n` ticks.
fn after_cpu_stops(n: u64) -> (SampleFlags, SourceState) {
    let mut rig = Rig::new();
    let last = now_boot_ns() - n * SEC;
    rig.run(vec![
        health_msg(0),
        cpu_msg(last - 2 * SEC, 50.0, true),
        cpu_msg(last - SEC, 50.0, false),
        cpu_msg(last, 50.0, false),
    ])
    .expect("no invariant violation");
    assert!(
        !rig.last_sample(CPU_TOTAL)
            .flags
            .contains(SampleFlags::STALE)
    );
    assert_eq!(
        rig.latest().health.get(SourceId::Cpu).state,
        SourceState::Running
    );

    rig.run(ticks(n)).expect("no invariant violation");
    let flags = rig.last_sample(CPU_TOTAL).flags;
    let state = rig.latest().health.get(SourceId::Cpu).state;
    rig.passed();
    (flags, state)
}

#[test]
fn tick_marks_stale_series_and_health() {
    // Stale after max(3 × 1 s, 1.5 s) without data (ADR-008).
    let (flags, state) = after_cpu_stops(1);
    assert!(!flags.contains(SampleFlags::STALE));
    assert_eq!(state, SourceState::Running);

    let (flags, state) = after_cpu_stops(4);
    assert!(flags.contains(SampleFlags::STALE));
    assert_eq!(state, SourceState::Stale);
}

/// Fresh data clears both marks again, and the health change is published.
#[test]
fn fresh_data_clears_stale() {
    let mut rig = Rig::new();
    let last = now_boot_ns() - 4 * SEC;
    rig.run(vec![
        health_msg(0),
        cpu_msg(last - SEC, 50.0, true),
        cpu_msg(last, 50.0, false),
        EngineMsg::Tick,
    ])
    .expect("no invariant violation");
    assert_eq!(
        rig.latest().health.get(SourceId::Cpu).state,
        SourceState::Stale
    );
    rig.run(vec![cpu_msg(now_boot_ns(), 50.0, false), EngineMsg::Tick])
        .expect("no invariant violation");
    assert!(
        !rig.last_sample(CPU_TOTAL)
            .flags
            .contains(SampleFlags::STALE)
    );
    assert_eq!(
        rig.latest().health.get(SourceId::Cpu).state,
        SourceState::Running
    );
    rig.passed();
}

/// Process 2 exits in a sweep `n` seconds before now, as if `n` one-second ticks followed
/// it (see `after_cpu_stops`). Returns whether its record is in the snapshot after them.
fn exited_present_after(n: u64) -> bool {
    assert_eq!(EngineSettings::default().interval_ms, 1000);
    let mut rig = Rig::new();
    let exit = now_boot_ns() - n * SEC;
    rig.run(vec![sweep_of(exit - SEC, &[1, 2]), sweep_of(exit, &[1])])
        .expect("no invariant violation");
    let gone = proc_key(2);
    let snap = rig.latest();
    let record = snap
        .processes
        .records
        .iter()
        .find(|r| r.key == gone)
        .expect("the exited record is published at once");
    assert!(record.flags.contains(ProcFlags::EXITED));

    rig.run(ticks(n)).expect("no invariant violation");
    let snap = rig.latest();
    let present = snap.processes.records.iter().any(|r| r.key == gone);
    assert!(snap.processes.records.iter().any(|r| r.key == proc_key(1)));
    rig.passed();
    present
}

#[test]
fn tick_drops_exited_after_linger() {
    // Linger is clamp(2 × 1000 ms, 1 s, 3 s) = 2 s (R-041).
    assert!(exited_present_after(1), "present after 1 tick");
    assert!(!exited_present_after(3), "gone after 3 ticks");
}

#[test]
fn set_table_query_older_generation_still_applied() {
    let mut rig = Rig::new();
    rig.run(vec![query(7)]).expect("no invariant violation");
    assert_eq!(rig.latest().table.query_generation, 7);
    // The UI drops tables older than its newest query; the engine applies them in order.
    rig.run(vec![query(5)]).expect("no invariant violation");
    assert_eq!(rig.latest().table.query_generation, 5);
    rig.passed();
}

// ---- GPU process rows and PSS (E09-006) ----

/// `sweep_of` with PSS and USS `WarmingUp`, as a sweep that did not read `smaps_rollup`.
fn sweep_without_pss(t_ns: TimeNs, pids: &[u32]) -> EngineMsg {
    let mut sweep = sweep_of(t_ns, pids);
    if let EngineMsg::Source(SourceUpdate::Processes(s)) = &mut sweep {
        for r in &mut s.records {
            r.validity.set(ProcessField::Pss, Validity::WarmingUp);
            r.validity.set(ProcessField::Uss, Validity::WarmingUp);
        }
    }
    sweep
}

fn gpu_info(uuid: [u8; 16], supports_process_util: bool) -> EngineMsg {
    src(SourceUpdate::GpuInfo(GpuInfoUpdate {
        devices: vec![GpuStaticInfo {
            identity: DeviceIdentity::Gpu {
                uuid,
                pci_bus_id: Arc::from("0000:01:00.0"),
            },
            name: Arc::from("Card"),
            mem_total: 0,
            power_limit_mw: None,
            driver: Arc::from(""),
            nvml: Arc::from(""),
            supports_process_util,
            persistent_key: Arc::from("gpu:0000:01:00.0"),
            hot_c: None,
        }],
    }))
}

fn pss_msg(keys: &[ProcessKey], pss_bytes: u64) -> EngineMsg {
    src(SourceUpdate::Details(DetailsUpdate::Pss {
        t_ns: now_boot_ns(),
        entries: keys
            .iter()
            .map(|&key| PssEntry {
                key,
                pss_bytes,
                uss_bytes: pss_bytes / 2,
                swap_bytes: 0,
                validity: Validity::Valid,
            })
            .collect(),
    }))
}

fn record_of(snap: &Snapshot, key: ProcessKey) -> ProcessRecord {
    snap.processes
        .records
        .iter()
        .find(|r| r.key == key)
        .expect("the record is published")
        .clone()
}

#[test]
fn gpu_rows_reach_records() {
    let mut rig = Rig::new();
    let uuid = [7; 16];
    let gpu = src(SourceUpdate::Gpu(GpuSample {
        t_ns: now_boot_ns(),
        devices: Vec::new(),
        processes: Some(vec![GpuProcessSample {
            uuid,
            pid: 2,
            sm_pct: Reading::Ok(40),
            mem_pct: Reading::Ok(0),
            enc_pct: Reading::Ok(55),
            dec_pct: Reading::Unsupported,
            mem_used: Reading::Ok(4096),
        }]),
        drm_processes: None,
    }));
    rig.run(vec![
        gpu_info(uuid, true),
        sweep_without_pss(now_boot_ns(), &[1, 2]),
        gpu,
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    let busy = record_of(&snap, proc_key(2));
    assert_eq!(busy.validity.get(ProcessField::GpuUtil), Validity::Valid);
    assert!(
        (busy.gpu_util_pct - 55.0).abs() < f32::EPSILON,
        "max of sm, enc, dec"
    );
    assert_eq!(busy.gpu_mem_bytes, 4096);
    let idle = record_of(&snap, proc_key(1));
    assert_eq!(idle.validity.get(ProcessField::GpuUtil), Validity::Valid);
    assert!(idle.gpu_util_pct.abs() < f32::EPSILON);
    rig.passed();
}

#[test]
fn pss_coverage_published() {
    let mut rig = Rig::new();
    let key = proc_key(2);
    rig.run(vec![sweep_without_pss(now_boot_ns(), &[1, 2])])
        .expect("no invariant violation");
    assert!(rig.latest().processes.coverage.pss_uss.is_empty());
    rig.run(vec![pss_msg(&[key], 8192)])
        .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(&*snap.processes.coverage.pss_uss, &[key]);
    let record = record_of(&snap, key);
    assert_eq!(record.validity.get(ProcessField::Pss), Validity::Valid);
    assert_eq!(record.pss_bytes, 8192);
    assert_eq!(
        record_of(&snap, proc_key(1))
            .validity
            .get(ProcessField::Pss),
        Validity::WarmingUp
    );
    rig.passed();
}

// ---- Power estimate (E09-030) ----

/// `sweep_of` with `utime_ticks` set per process.
fn sweep_ticks(t_ns: TimeNs, rows: &[(u32, u64)]) -> EngineMsg {
    let pids: Vec<u32> = rows.iter().map(|&(pid, _)| pid).collect();
    let mut sweep = sweep_of(t_ns, &pids);
    if let EngineMsg::Source(SourceUpdate::Processes(s)) = &mut sweep {
        for (e, &(_, ticks)) in s.extras.iter_mut().zip(rows) {
            e.utime_ticks = ticks;
        }
    }
    sweep
}

/// A CPU sample with RAPL package power `watts`.
fn cpu_power_msg(t_ns: TimeNs, watts: f32) -> EngineMsg {
    let mut msg = cpu_msg(t_ns, 50.0, false);
    if let EngineMsg::Source(SourceUpdate::Cpu(s)) = &mut msg {
        s.totals.package_power_w = Metric::valid(watts);
    }
    msg
}

/// A GPU sample with measured power `watts` and SM use per pid.
fn gpu_power_msg(uuid: [u8; 16], watts: f32, sm: &[(u32, u32)]) -> EngineMsg {
    src(SourceUpdate::Gpu(GpuSample {
        t_ns: now_boot_ns(),
        devices: vec![(
            DeviceIdentity::Gpu {
                uuid,
                pci_bus_id: Arc::from("0000:01:00.0"),
            },
            GpuTotals {
                groups: Default::default(),
                vram_groups: Default::default(),
                device: DeviceIdx(0),
                util_pct: Metric::valid(80.0),
                mem_util_pct: Metric::default(),
                mem_used: Metric::valid(1024),
                mem_total: Metric::valid(4096),
                shared_used: Metric::default(),
                shared_total: Metric::default(),
                enc_pct: Metric::default(),
                dec_pct: Metric::default(),
                mem_reserved: Metric::default(),
                enc_sessions: Metric::default(),
                enc_dec_shared: false,
                temp_c: Metric::default(),
                temp_edge_c: Metric::default(),
                temp_junction_c: Metric::default(),
                temp_mem_c: Metric::default(),
                power_w: Metric::valid(watts),
                power_limit_w: Metric::default(),
                clock_gfx_mhz: Metric::default(),
                clock_mem_mhz: Metric::default(),
                fan_pct: Metric::default(),
                pcie_rx_bps: Metric::default(),
                pcie_tx_bps: Metric::default(),
                engines: Default::default(),
                throttling: Default::default(),
                fdinfo_partial: false,
                energy_since_boot: Metric::default(),
                clock_video_mhz: Metric::default(),
                pstate: Metric::default(),
                clock_event_reasons: Metric::default(),
                fan_rpm: Metric::default(),
                pcie_gen: Metric::default(),
                pcie_width: Metric::default(),
                info: Arc::default(),
            },
        )],
        processes: Some(
            sm.iter()
                .map(|&(pid, pct)| GpuProcessSample {
                    uuid,
                    pid,
                    sm_pct: Reading::Ok(pct),
                    mem_pct: Reading::Ok(0),
                    enc_pct: Reading::Ok(0),
                    dec_pct: Reading::Unsupported,
                    mem_used: Reading::Ok(0),
                })
                .collect(),
        ),
        drm_processes: None,
    }))
}

fn power_of(snap: &Snapshot, pid: u32) -> Option<f32> {
    let i = snap
        .processes
        .records
        .iter()
        .position(|r| r.key == proc_key(pid))
        .expect("the record is published");
    snap.processes.extras_p2[i].power_w
}

#[test]
fn power_estimate_survives_republish() {
    let mut rig = Rig::new();
    let uuid = [9; 16];
    let t = now_boot_ns();
    rig.run(vec![
        gpu_info(uuid, true),
        cpu_power_msg(t, 20.0),
        sweep_ticks(t, &[(1, 100), (2, 100)]),
        gpu_power_msg(uuid, 100.0, &[(1, 60), (2, 20)]),
    ])
    .expect("no invariant violation");
    let first = rig.latest();
    assert_eq!(power_of(&first, 1), None, "first sight has no estimate");

    rig.run(vec![sweep_ticks(t + SEC, &[(1, 130), (2, 110)])])
        .expect("no invariant violation");
    let snap = rig.latest();
    // CPU 20 W shared 30:10 plus GPU 100 W shared 60:20.
    assert_eq!(power_of(&snap, 1), Some(90.0));
    assert_eq!(power_of(&snap, 2), Some(30.0));

    rig.run(vec![pss_msg(&[proc_key(2)], 8192)])
        .expect("no invariant violation");
    let after_pss = rig.latest();
    assert!(!Arc::ptr_eq(&after_pss.processes, &snap.processes));
    assert_eq!(power_of(&after_pss, 1), Some(90.0));
    assert_eq!(power_of(&after_pss, 2), Some(30.0));

    rig.run(vec![gpu_power_msg(uuid, 50.0, &[(1, 10)])])
        .expect("no invariant violation");
    let after_gpu = rig.latest();
    assert!(!Arc::ptr_eq(&after_gpu.processes, &after_pss.processes));
    assert_eq!(
        power_of(&after_gpu, 1),
        Some(90.0),
        "kept until the next sweep"
    );
    assert_eq!(power_of(&after_gpu, 2), Some(30.0));
    rig.passed();
}

fn pss_demand(keys: &[ProcessKey], shown: bool) -> Demand {
    let mut d = Demand {
        detail_keys: Arc::from(keys),
        ..Demand::default()
    };
    if shown {
        d.process_columns.insert(ColumnId::Pss);
    }
    d
}

/// Sweeps processes 1 to 3, demands PSS for 2 and 3 and applies their PSS. Returns the rig
/// and the demand sender.
fn rig_with_pss() -> (Rig, watch::Sender<Demand>) {
    let mut rig = Rig::new();
    let (demand_tx, demand_rx) = watch::channel(pss_demand(&[proc_key(2), proc_key(3)], true));
    rig.reducer().demand_rx = Some(demand_rx);
    rig.run(vec![
        sweep_without_pss(now_boot_ns(), &[1, 2, 3]),
        pss_msg(&[proc_key(2), proc_key(3)], 8192),
    ])
    .expect("no invariant violation");
    assert_eq!(
        &*rig.latest().processes.coverage.pss_uss,
        &[proc_key(2), proc_key(3)]
    );
    (rig, demand_tx)
}

#[test]
fn pss_cleared_outside_detail_keys() {
    let (mut rig, demand_tx) = rig_with_pss();
    demand_tx
        .send(pss_demand(&[proc_key(3)], true))
        .expect("the reducer holds the receiver");
    rig.run(vec![EngineMsg::Tick])
        .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(&*snap.processes.coverage.pss_uss, &[proc_key(3)]);
    let left = record_of(&snap, proc_key(2));
    assert_eq!(left.validity.get(ProcessField::Pss), Validity::WarmingUp);
    assert_eq!(left.pss_bytes, 0);
    let kept = record_of(&snap, proc_key(3));
    assert_eq!(kept.validity.get(ProcessField::Pss), Validity::Valid);
    assert_eq!(kept.pss_bytes, 8192);
    rig.passed();
}

#[test]
fn pss_cleared_when_column_hidden() {
    let (mut rig, demand_tx) = rig_with_pss();
    demand_tx
        .send(pss_demand(&[proc_key(2), proc_key(3)], false))
        .expect("the reducer holds the receiver");
    rig.run(vec![EngineMsg::Tick])
        .expect("no invariant violation");
    let snap = rig.latest();
    assert!(snap.processes.coverage.pss_uss.is_empty());
    for pid in [2, 3] {
        let record = record_of(&snap, proc_key(pid));
        assert_eq!(record.validity.get(ProcessField::Pss), Validity::WarmingUp);
    }
    rig.passed();
}

fn cpu_health(state: SourceState, t_ns: TimeNs) -> EngineMsg {
    src(SourceUpdate::Health {
        id: SourceId::Cpu,
        state,
        last_error: None,
        t_ns,
    })
}

fn memory_msg(t_ns: TimeNs) -> EngineMsg {
    src(SourceUpdate::Memory(MemorySample {
        t_ns,
        totals: MemoryTotals {
            validity: Validity::Valid,
            used: 1 << 30,
            ..MemoryTotals::default()
        },
        zram: Box::default(),
        swap_in_flags: SampleFlags::empty(),
        validity: Validity::Valid,
    }))
}

fn has_gap(s: Sample) -> bool {
    s.flags.contains(SampleFlags::GAP_BEFORE)
}

/// R-289: a Cpu worker restart gaps the CPU series and leaves the memory series alone.
#[test]
fn restart_marks_gap_for_source_only() {
    let mut rig = Rig::new();
    rig.run(vec![
        cpu_health(SourceState::Running, 0),
        cpu_msg(SEC, 10.0, true),
        memory_msg(SEC),
        cpu_health(SourceState::Failed, SEC + 100 * MS),
        cpu_health(SourceState::Running, SEC + 600 * MS),
        cpu_msg(SEC + 700 * MS, 20.0, false),
        memory_msg(2 * SEC),
    ])
    .expect("no invariant violation");
    let mem = SeriesId {
        device: rig.idx(&DeviceIdentity::Memory),
        metric: MetricId::MEM_USED,
    };
    let snap = rig.latest();
    let cpu = &snap
        .series
        .get(CPU_TOTAL)
        .expect("CPU_TOTAL exists")
        .samples;
    assert_eq!(cpu.len(), 2);
    assert!(!has_gap(cpu[0]));
    assert!(has_gap(cpu[1]));
    let mem = &snap.series.get(mem).expect("MEM_USED exists").samples;
    assert_eq!(mem.len(), 2);
    assert!(mem.iter().all(|&s| !has_gap(s)));
}

/// tasklens-hjn.35: MemAvailable of 6 GiB gives a MEM_AVAILABLE sample of 6 GiB.
#[test]
fn memory_available_series() {
    // Parse a real meminfo buffer so the 6 GiB comes from `MemAvailable`.
    let meminfo = "MemTotal:        8388608 kB\nMemFree:          524288 kB\n\
        MemAvailable:    6291456 kB\nBuffers:               0 kB\nCached:           524288 kB\n\
        SwapCached:            0 kB\nSwapTotal:             0 kB\nSwapFree:              0 kB\n\
        Dirty:                 0 kB\nWriteback:             0 kB\nShmem:                 0 kB\n\
        SReclaimable:          0 kB\nSUnreclaim:            0 kB\nCommitLimit:     4194304 kB\n\
        Committed_AS:    2097152 kB\n";
    let mut info = tl_collect::parse::meminfo::MemInfo::default();
    tl_collect::parse::meminfo::parse_meminfo(meminfo.as_bytes(), &mut info)
        .expect("meminfo parses");
    assert_eq!(info.mem_available, 6 << 30);
    let mut rig = Rig::new();
    rig.run(vec![src(SourceUpdate::Memory(MemorySample {
        t_ns: SEC,
        totals: MemoryTotals {
            validity: Validity::Valid,
            total: 8 << 30,
            available: info.mem_available,
            used: 2 << 30,
            ..MemoryTotals::default()
        },
        zram: Box::default(),
        swap_in_flags: SampleFlags::empty(),
        validity: Validity::Valid,
    }))])
    .expect("no invariant violation");
    let id = SeriesId {
        device: rig.idx(&DeviceIdentity::Memory),
        metric: MetricId::MEM_AVAILABLE,
    };
    let snap = rig.latest();
    let s = &snap.series.get(id).expect("MEM_AVAILABLE exists").samples;
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].value, (6u64 << 30) as f32);
}

/// tasklens-hjn.47: the Cpu and Memory samples fill the five system pressure series. A value
/// that is not Valid, such as Unsupported PSI, is a gap.
#[test]
fn system_pressure_series() {
    let mut rig = Rig::new();
    let mut cpu = cpu_msg(SEC, 50.0, true);
    if let EngineMsg::Source(SourceUpdate::Cpu(s)) = &mut cpu {
        s.totals.load_avg = Metric::valid([3.5, 2.0, 1.0]);
        s.totals.psi_some_pct = Metric::valid(12.5);
    }
    let memory = |t_ns, some: Metric<f32>| {
        src(SourceUpdate::Memory(MemorySample {
            t_ns,
            totals: MemoryTotals {
                validity: Validity::Valid,
                used: 1 << 30,
                psi_some_pct: some,
                psi_full_pct: Metric::valid(2.25),
                swap_in_pps: Metric::valid(640.0),
                ..MemoryTotals::default()
            },
            zram: Box::default(),
            swap_in_flags: SampleFlags::empty(),
            validity: Validity::Valid,
        }))
    };
    rig.run(vec![cpu, memory(SEC, Metric::valid(7.5))])
        .expect("no invariant violation");
    let pkg = rig.idx(&DeviceIdentity::CpuPackage);
    let mem = rig.idx(&DeviceIdentity::Memory);
    for (device, metric, want) in [
        (pkg, MetricId::CPU_LOAD1, 3.5),
        (pkg, MetricId::PSI_CPU_SOME, 12.5),
        (mem, MetricId::PSI_MEM_SOME, 7.5),
        (mem, MetricId::PSI_MEM_FULL, 2.25),
        (mem, MetricId::SWAP_IN, 640.0),
    ] {
        let last = rig.last_sample(SeriesId { device, metric });
        assert_eq!(last.value, want, "{metric:?}");
        assert!(last.flags.contains(SampleFlags::VALID), "{metric:?}");
    }

    rig.run(vec![memory(2 * SEC, Metric::with(Validity::Unsupported))])
        .expect("no invariant violation");
    let some = rig.last_sample(SeriesId {
        device: mem,
        metric: MetricId::PSI_MEM_SOME,
    });
    assert!(!some.flags.contains(SampleFlags::VALID));
}

/// tasklens-hjn.47: CPU_LOAD1 and PSI_CPU_SOME stay at 1 Hz while the CPU runs at 10 Hz
/// (ADR-016 "System pressure"). The CPU total series takes every sample. Every tenth sample
/// carries a new read; the others repeat it with the same read time.
#[test]
fn cpu_pressure_series_at_1_hz() {
    let mut rig = Rig::new();
    let msgs = (0..=20u64)
        .map(|n| {
            let mut m = cpu_msg(SEC + n * 100 * MS, 50.0, n == 0);
            let read = n / 10 * 10;
            if let EngineMsg::Source(SourceUpdate::Cpu(s)) = &mut m {
                s.pressure_t_ns = SEC + read * 100 * MS;
                s.totals.load_avg = Metric::valid([1.0 + read as f32, 0.0, 0.0]);
                s.totals.psi_some_pct = Metric::valid(read as f32);
            }
            m
        })
        .collect();
    rig.run(msgs).expect("no invariant violation");
    let pkg = rig.idx(&DeviceIdentity::CpuPackage);
    let snap = rig.latest();
    let samples = |metric| {
        snap.series
            .get(SeriesId {
                device: pkg,
                metric,
            })
            .expect("series exists")
            .samples
            .clone()
    };
    assert_eq!(samples(MetricId::CPU_TOTAL).len(), 21);
    for (metric, first) in [(MetricId::CPU_LOAD1, 1.0), (MetricId::PSI_CPU_SOME, 0.0)] {
        let s = samples(metric);
        let times: Vec<TimeNs> = s.iter().map(|x| x.t_ns).collect();
        assert_eq!(times, [SEC, 2 * SEC, 3 * SEC], "{metric:?}");
        let values: Vec<f32> = s.iter().map(|x| x.value).collect();
        assert_eq!(values, [first, first + 10.0, first + 20.0], "{metric:?}");
    }
}

/// tasklens-hjn.47: the CPU worker at 10 Hz with timer jitter (ticks 100 ms apart, plus or
/// minus 30 ms) feeds the reducer. The worker reads load average and CPU pressure once 1 s has
/// passed since its last read. CPU_LOAD1 and PSI_CPU_SOME take one sample per read: each one
/// is stored at the tick that read it, never a repeated value, and none is dropped.
#[test]
fn cpu_pressure_from_jittered_worker_is_fresh() {
    let dir = cpu_fixture("pressure-jitter", &["cpu-math/step0", "pressure"]);
    let mut worker = CpuSource::new(SysRoot::at(&dir)).expect("fixture topology reads");
    let demand = Demand {
        cpu: CpuDemand::Total,
        cpu_fast: true,
        ..Demand::default()
    };
    assert_eq!(
        worker.period(&demand, &EngineSettings::default()),
        Some(Duration::from_millis(100))
    );
    // A fixed linear congruential sequence, so the jitter is the same on every run.
    let mut seed: u64 = 12345;
    let mut ticks = Vec::new();
    let mut msgs = Vec::new();
    for k in 0..120u64 {
        seed = (seed * 1_103_515_245 + 12_345) % (1 << 31);
        let t = SEC + k * 100 * MS + (seed % 61) * MS - 30 * MS;
        ticks.push(t);
        // Each tick's files hold its own index, so a value shows which tick read it. PSI is a
        // percent from 0 to 100, so it holds half the index.
        fs::write(
            dir.join("proc/pressure/cpu"),
            format!(
                "some avg10={}.{:02} avg60=0.00 avg300=0.00 total=0\n\
                 full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
                k / 2,
                k % 2 * 50
            ),
        )
        .expect("write pressure");
        fs::write(
            dir.join("proc/loadavg"),
            format!("{k}.00 0.00 0.00 1/100 42\n"),
        )
        .expect("write loadavg");
        let (next, update) = worker.sample_at(Clock {
            boot_ns: t,
            mono_ns: t,
        });
        worker = next;
        msgs.push(src(update));
    }
    let mut rig = Rig::new();
    rig.run(msgs).expect("no invariant violation");
    let pkg = rig.idx(&DeviceIdentity::CpuPackage);
    let snap = rig.latest();
    for (metric, scale) in [(MetricId::CPU_LOAD1, 1.0), (MetricId::PSI_CPU_SOME, 2.0)] {
        let s = &snap
            .series
            .get(SeriesId {
                device: pkg,
                metric,
            })
            .expect("series exists")
            .samples;
        // The ticks span 1.0 s to 12.9 s and the worker reads 12 times: one sample per read.
        assert_eq!(s.len(), 12, "{metric:?}");
        for x in s.iter() {
            assert!(x.flags.contains(SampleFlags::VALID), "{metric:?}");
            let read = (x.value * scale) as usize;
            assert_eq!(
                ticks[read], x.t_ns,
                "{metric:?}: value read at another tick"
            );
        }
        for pair in s.windows(2) {
            let gap = pair[1].t_ns - pair[0].t_ns;
            assert!(
                (SEC..SEC + 160 * MS).contains(&gap),
                "{metric:?}: {gap} ns between samples"
            );
        }
    }
    rig.passed();
}

/// tasklens-hjn.47: the swap-in rate's RESET and GAP_BEFORE reach the SWAP_IN series (ADR-008).
#[test]
fn swap_in_series_keeps_counter_flags() {
    let mut rig = Rig::new();
    let memory = |t_ns, pps: Metric<f32>, swap_in_flags| {
        src(SourceUpdate::Memory(MemorySample {
            t_ns,
            totals: MemoryTotals {
                validity: Validity::Valid,
                used: 1 << 30,
                swap_in_pps: pps,
                ..MemoryTotals::default()
            },
            zram: Box::default(),
            swap_in_flags,
            validity: Validity::Valid,
        }))
    };
    let warming = Metric::with(Validity::WarmingUp);
    rig.run(vec![
        memory(SEC, Metric::valid(10.0), SampleFlags::VALID),
        memory(2 * SEC, warming, SampleFlags::RESET),
        memory(3 * SEC, Metric::valid(20.0), SampleFlags::VALID),
        memory(4 * SEC, warming, SampleFlags::GAP_BEFORE),
    ])
    .expect("no invariant violation");
    let mem = rig.idx(&DeviceIdentity::Memory);
    let snap = rig.latest();
    let s = &snap
        .series
        .get(SeriesId {
            device: mem,
            metric: MetricId::SWAP_IN,
        })
        .expect("SWAP_IN exists")
        .samples;
    // The first sample may carry the session start's GAP_BEFORE, so it is checked for VALID only.
    assert_eq!(s.len(), 4);
    assert!(s[0].flags.contains(SampleFlags::VALID));
    let flags: Vec<SampleFlags> = s[1..].iter().map(|x| x.flags).collect();
    assert_eq!(
        flags,
        [
            SampleFlags::RESET,
            SampleFlags::VALID,
            SampleFlags::GAP_BEFORE,
        ]
    );
}

/// tasklens-hjn.41: each fan gets its own FAN_PWM series, and `fan_max_rpm` reaches the snapshot.
#[test]
fn fan_pwm_series_and_max_rpm() {
    use tl_model::system::{SensorKind, SensorReading};
    let fan_id = |index| DeviceIdentity::Fan {
        chip: "nct6797".into(),
        index,
    };
    let reading = |rpm: f32, pwm: f32, max: Option<u32>| SensorReading {
        device: DeviceIdx(0),
        kind: SensorKind::Fan,
        value: Metric::valid(rpm),
        pwm_pct: Metric::valid(pwm),
        fan_control: None,
        fan_connected: true,
        fan_max_rpm: max,
    };
    let mut rig = Rig::new();
    rig.run(vec![src(SourceUpdate::Sensors(SensorSample {
        t_ns: SEC,
        readings: vec![
            (fan_id(1), reading(1200.0, 50.0, Some(2400))),
            (fan_id(2), reading(800.0, 25.0, None)),
        ],
    }))])
    .expect("no invariant violation");
    let snap = rig.latest();
    for (index, pwm, max) in [(1, 50.0, Some(2400)), (2, 25.0, None)] {
        let device = rig.idx(&fan_id(index));
        let id = SeriesId {
            device,
            metric: MetricId::FAN_PWM,
        };
        let s = &snap.series.get(id).expect("FAN_PWM exists").samples;
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].value, pwm);
        let row = snap
            .system
            .sensors
            .iter()
            .find(|(idx, _)| *idx == device)
            .expect("fan row");
        assert_eq!(row.1.fan_max_rpm, max);
    }
}

/// R-289: the first Running of a session adds no gap, even after Off.
#[test]
fn first_running_no_extra_gap() {
    let mut rig = Rig::new();
    rig.run(vec![
        cpu_health(SourceState::Off, 0),
        cpu_health(SourceState::Running, 100 * MS),
        cpu_msg(SEC, 10.0, true),
        cpu_health(SourceState::Running, SEC + 50 * MS),
        cpu_msg(SEC + 100 * MS, 20.0, false),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    let cpu = &snap
        .series
        .get(CPU_TOTAL)
        .expect("CPU_TOTAL exists")
        .samples;
    assert_eq!(cpu.len(), 2);
    assert!(cpu.iter().all(|&s| !has_gap(s)));
}

// ---- Details (E09-026) ----

fn tab_msg(target: DetailTarget, tab: DetailTab, payload: &Arc<TabPayload>) -> EngineMsg {
    src(SourceUpdate::Details(DetailsUpdate::Tab {
        target,
        tab,
        payload: Arc::clone(payload),
        validity: Validity::Valid,
    }))
}

fn env_payload() -> Arc<TabPayload> {
    Arc::new(TabPayload::Environ(Arc::new(EnvDetail::default())))
}

fn threads_payload() -> Arc<TabPayload> {
    Arc::new(TabPayload::Threads(Arc::from([])))
}

fn details_demand(targets: &[DetailTarget], affinity: &[ProcessKey]) -> Demand {
    Demand {
        details: targets
            .iter()
            .map(|&target| DetailDemand {
                target,
                tab: DetailTab::General,
            })
            .collect(),
        affinity_targets: Arc::from(affinity),
        ..Demand::default()
    }
}

fn affinity(n: u16) -> AffinityInfo {
    AffinityInfo {
        mask: cpus(n),
        cpuset_limit: cpus(8),
    }
}

fn handle_state(progress_pct: u8) -> Arc<HandleSearchState> {
    Arc::new(HandleSearchState {
        search: SearchId(1),
        phase: HandlePhase::Retrieving,
        progress_pct,
        total_handles: 18_234,
        chunks: Arc::from([]),
        searched: 3,
        total: 10,
        skipped: 0,
    })
}

/// The payload `Arc` of one tab, which must be set.
fn tab_arc(snap: &Snapshot, target: DetailTarget, tab: DetailTab) -> Arc<TabPayload> {
    let slot = snap.details.targets[&target].tab(tab);
    Arc::clone(slot.payload.as_ref().expect("the tab has a payload"))
}

#[test]
fn details_tab_arc_reuse_and_version() {
    let mut rig = Rig::new();
    let a = DetailTarget::Process(proc_key(1));
    // Environment stands in for General: the reducer does not look inside a payload, and
    // GeneralDetail has no Default.
    let p1 = env_payload();
    rig.run(vec![tab_msg(a, DetailTab::Environment, &p1)])
        .expect("no invariant violation");
    let first = rig.latest();
    rig.run(vec![tab_msg(a, DetailTab::Threads, &threads_payload())])
        .expect("no invariant violation");
    let second = rig.latest();

    assert!(Arc::ptr_eq(
        &tab_arc(&first, a, DetailTab::Environment),
        &tab_arc(&second, a, DetailTab::Environment)
    ));
    assert!(Arc::ptr_eq(
        &p1,
        &tab_arc(&second, a, DetailTab::Environment)
    ));
    let detail = &second.details.targets[&a];
    assert_eq!(detail.tab(DetailTab::Threads).version, 1);
    assert_eq!(detail.tab(DetailTab::Threads).validity, Validity::Valid);
    assert_eq!(detail.tab(DetailTab::Environment).version, 1);
    assert!(second.details.header.version > first.details.header.version);
    rig.passed();
}

#[test]
fn details_retain_on_tick() {
    let mut rig = Rig::new();
    let a = DetailTarget::Process(proc_key(1));
    let b = DetailTarget::App(GroupKey(7));
    let (demand_tx, demand_rx) = watch::channel(details_demand(&[a, b], &[]));
    rig.reducer().demand_rx = Some(demand_rx);
    rig.run(vec![
        tab_msg(a, DetailTab::Threads, &threads_payload()),
        tab_msg(b, DetailTab::Threads, &threads_payload()),
    ])
    .expect("no invariant violation");
    assert_eq!(rig.latest().details.targets.len(), 2);

    demand_tx
        .send(details_demand(&[b], &[]))
        .expect("the reducer holds the receiver");
    rig.run(vec![EngineMsg::Tick])
        .expect("no invariant violation");
    let snap = rig.latest();
    assert!(!snap.details.targets.contains_key(&a));
    assert!(snap.details.targets.contains_key(&b));
    rig.passed();
}

#[test]
fn details_affinity_retain() {
    let mut rig = Rig::new();
    let (a, b) = (proc_key(1), proc_key(2));
    let (demand_tx, demand_rx) = watch::channel(details_demand(&[], &[a, b]));
    rig.reducer().demand_rx = Some(demand_rx);
    rig.run(vec![src(SourceUpdate::Details(DetailsUpdate::Affinity {
        t_ns: now_boot_ns(),
        entries: vec![(a, affinity(2)), (b, affinity(4))],
    }))])
    .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.details.affinity.get(&a), Some(&affinity(2)));
    assert_eq!(snap.details.affinity.get(&b), Some(&affinity(4)));

    demand_tx
        .send(details_demand(&[], &[a]))
        .expect("the reducer holds the receiver");
    rig.run(vec![EngineMsg::Tick])
        .expect("no invariant violation");
    let snap = rig.latest();
    assert!(snap.details.affinity.contains_key(&a));
    assert!(!snap.details.affinity.contains_key(&b));
    rig.passed();
}

#[test]
fn details_handle_search_state() {
    let mut rig = Rig::new();
    // A session shows only the searches it sent (ADR-018). This is the reducer's first engine
    // id, so the worker's search 1 is the local session's search 1.
    rig.run(vec![
        cmd(Command::HandleSearch {
            search: SearchId(1),
            pattern: Arc::from("*.log"),
            include_maps: false,
            privileged: false,
        }),
        src(SourceUpdate::Details(DetailsUpdate::HandleSearch(
            handle_state(42),
        ))),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    let state = snap
        .details
        .handle_search
        .as_ref()
        .expect("the search state is published");
    assert_eq!(state.progress_pct, 42);

    rig.reducer().details.clear_handle_search();
    rig.run(vec![EngineMsg::Tick])
        .expect("no invariant violation");
    assert!(rig.latest().details.handle_search.is_none());
    rig.passed();
}

// ---- P2 system components and sys table queries (E09-027) ----

use std::net::{Ipv4Addr, SocketAddr};

use tl_model::actions::{Family, FourTuple, Proto};
use tl_model::gpu_proto::GpuApiVersions;
use tl_model::snapshot::{
    ConnRecord, ConnState, GraphicsAdapter, InventorySnapshot, RecoverySettings, RemoteHost,
    ServiceStatus, StartupType, UnitDetails, UnitRecord,
};
use tl_model::table::{UnitRef, UnitType};

fn conn(cookie: u64, proto: Proto, state: ConnState) -> ConnRecord {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    ConnRecord {
        cookie,
        proto,
        family: Family::Inet,
        four_tuple: FourTuple {
            local: addr,
            remote: addr,
        },
        local: Arc::from("127.0.0.1:0"),
        foreign: Arc::from("*:*"),
        state,
        owners: SmallVec::new(),
        owner_validity: Validity::Valid,
        uid: 0,
        inode: cookie,
        ifindex: 0,
        interface: None,
        recv_q: 0,
        send_q: 0,
        unit: None,
        tcp: None,
        remote_host: RemoteHost::NotRequested,
        netns: None,
    }
}

fn connections_msg(records: Vec<ConnRecord>) -> EngineMsg {
    src(SourceUpdate::Connections(ConnectionsUpdate {
        t_ns: SEC,
        records,
        validity: Validity::Valid,
        attribution: Default::default(),
    }))
}

fn unit_ref(manager: Manager, name: &str) -> UnitRef {
    UnitRef {
        manager,
        name: Arc::from(name),
    }
}

fn missing<T: Default>() -> Total<T> {
    Total {
        value: T::default(),
        validity: Validity::Missing,
    }
}

fn unit_rec(unit: UnitRef) -> UnitRecord {
    UnitRecord {
        unit,
        kind: UnitType::Service,
        description: Arc::from(""),
        status: ServiceStatus::Running,
        sub_state: Arc::from("running"),
        load_state: Arc::from("loaded"),
        startup: StartupType::Enabled,
        main_pid: 0,
        user: Arc::from("root"),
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

fn unit_details(unit: &UnitRef) -> Arc<UnitDetails> {
    Arc::new(UnitDetails {
        id: Arc::clone(&unit.name),
        description: Arc::from(""),
        documentation: Arc::from([]),
        exec_start_argv: Arc::from([]),
        fragment_path: None,
        drop_in_paths: Arc::from([]),
        startup: StartupType::Enabled,
        active_state: Arc::from("active"),
        sub_state: Arc::from("running"),
        active_enter_timestamp_us: None,
        main_pid: 0,
        memory_current: None,
        tasks_current: None,
        cpu_usage_nsec: None,
        manager: unit.manager,
        user: None,
        group: None,
        dynamic_user: false,
        supplementary_groups: Arc::from([]),
        pam_name: None,
        main_pid_ids: None,
        graphical_session: false,
        recovery: RecoverySettings::default(),
        recovery_dropin_exists: false,
        recovery_dropin_keys: Default::default(),
        deps: Arc::from([]),
    })
}

fn services_msg(
    manager: Manager,
    names: &[&str],
    details: Vec<(UnitRef, Arc<UnitDetails>)>,
) -> EngineMsg {
    src(SourceUpdate::Services(ServicesUpdate {
        user_starts_us: Vec::new(),
        manager,
        state: ManagerState::Connected,
        units: names
            .iter()
            .map(|n| unit_rec(unit_ref(manager, n)))
            .collect(),
        details,
        backend: ServiceBackend::Systemd,
        validity: Validity::Valid,
    }))
}

#[test]
fn connections_counts() {
    let mut rig = Rig::new();
    rig.run(vec![connections_msg(vec![
        conn(1, Proto::Tcp, ConnState::Established),
        conn(2, Proto::Tcp, ConnState::Established),
        conn(3, Proto::Tcp, ConnState::Listening),
        conn(4, Proto::Udp, ConnState::Unconnected),
    ])])
    .expect("no invariant violation");
    let c = rig.latest().connections.counts;
    assert_eq!(
        (c.total, c.tcp, c.udp, c.established, c.listening),
        (4, 3, 1, 2, 1)
    );
    assert_eq!(rig.latest().connections.records.len(), 4);
    rig.passed();
}

#[test]
fn connections_counts_follow_text_filter() {
    let mut rig = Rig::new();
    rig.run(vec![
        EngineMsg::Command(Command::SetSysTableQuery(SysTableQuery {
            table: SysTable::Connections,
            generation: 1,
            sort: SysSortSpec {
                column: SysColumnId::all(SysTable::Connections)[0],
                ascending: true,
            },
            filter: Arc::from("listen"),
            expanded: Arc::from([]),
            services: None,
        })),
        connections_msg(vec![
            conn(1, Proto::Tcp, ConnState::Established),
            conn(2, Proto::Tcp, ConnState::Established),
            conn(3, Proto::Tcp, ConnState::Listening),
        ]),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.connections.records.len(), 3);
    assert_eq!(snap.connections.rows.len(), 1);
    let c = snap.connections.counts;
    assert_eq!(
        (c.total, c.tcp, c.udp, c.established, c.listening),
        (1, 1, 0, 0, 1)
    );
    rig.passed();
}

#[test]
fn set_sys_table_query_echoes_generation() {
    let mut rig = Rig::new();
    let before = rig.latest().services.header.version;
    rig.run(vec![EngineMsg::Command(Command::SetSysTableQuery(
        SysTableQuery {
            table: SysTable::Services,
            generation: 5,
            sort: SysSortSpec {
                column: SysColumnId::all(SysTable::Services)[0],
                ascending: true,
            },
            filter: Arc::from(""),
            expanded: Arc::from([]),
            services: None,
        },
    ))])
    .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.services.query_generation, 5);
    assert!(
        snap.services.header.version > before,
        "SERVICES was marked even with no rows"
    );
    rig.passed();
}

#[test]
fn services_merge_two_managers() {
    let mut rig = Rig::new();
    rig.run(vec![services_msg(
        Manager::User,
        &["a.service"],
        Vec::new(),
    )])
    .expect("no invariant violation");
    rig.run(vec![services_msg(
        Manager::System,
        &["b.service", "c.service"],
        Vec::new(),
    )])
    .expect("no invariant violation");
    let snap = rig.latest();
    let units: Vec<_> = snap.services.units.iter().map(|u| u.unit.clone()).collect();
    assert_eq!(
        units,
        vec![
            unit_ref(Manager::System, "b.service"),
            unit_ref(Manager::System, "c.service"),
            unit_ref(Manager::User, "a.service"),
        ]
    );
    assert_eq!(
        snap.services.managers,
        [ManagerState::Connected, ManagerState::Connected]
    );

    // A new User update replaces only the User units.
    rig.run(vec![services_msg(
        Manager::User,
        &["d.service"],
        Vec::new(),
    )])
    .expect("no invariant violation");
    let names: Vec<_> = rig
        .latest()
        .services
        .units
        .iter()
        .map(|u| u.unit.name.to_string())
        .collect();
    assert_eq!(names, ["b.service", "c.service", "d.service"]);
    rig.passed();
}

#[test]
fn services_details_copied_and_retained() {
    let mut rig = Rig::new();
    let a = unit_ref(Manager::System, "a.service");
    let b = unit_ref(Manager::System, "b.service");
    let (demand_tx, demand_rx) = watch::channel(Demand {
        unit_details: Arc::from([a.clone(), b.clone()]),
        ..Demand::default()
    });
    rig.reducer().demand_rx = Some(demand_rx);
    let (da, db) = (unit_details(&a), unit_details(&b));
    let user = unit_ref(Manager::User, "u.service");
    let du = unit_details(&user);
    rig.run(vec![
        services_msg(
            Manager::System,
            &["a.service", "b.service"],
            vec![(a.clone(), Arc::clone(&da)), (b.clone(), Arc::clone(&db))],
        ),
        // Not demanded: dropped.
        services_msg(Manager::User, &["u.service"], vec![(user.clone(), du)]),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.services.details.len(), 2);
    assert!(Arc::ptr_eq(&snap.services.details[&a], &da));
    assert!(!snap.services.details.contains_key(&user));

    demand_tx
        .send(Demand {
            unit_details: Arc::from([a.clone()]),
            ..Demand::default()
        })
        .expect("the reducer holds the receiver");
    rig.run(vec![EngineMsg::Tick])
        .expect("no invariant violation");
    let snap = rig.latest();
    assert!(Arc::ptr_eq(&snap.services.details[&a], &da));
    assert!(!snap.services.details.contains_key(&b));
    rig.passed();
}

#[test]
fn destroy_supported_persists() {
    let mut rig = Rig::new();
    rig.run(vec![src(SourceUpdate::ConnectionsDestroySupport(false))])
        .expect("no invariant violation");
    assert_eq!(rig.latest().connections.destroy_supported, Some(false));
    rig.run(vec![connections_msg(vec![conn(
        1,
        Proto::Tcp,
        ConnState::Established,
    )])])
    .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.connections.destroy_supported, Some(false));
    assert_eq!(snap.connections.records.len(), 1);
    rig.passed();
}

const BUS: &str = "0000:01:00.0";

fn gpu_info_msg() -> EngineMsg {
    src(SourceUpdate::GpuInfo(GpuInfoUpdate {
        devices: vec![GpuStaticInfo {
            identity: DeviceIdentity::Gpu {
                uuid: [1; 16],
                pci_bus_id: Arc::from(BUS),
            },
            name: Arc::from("Card"),
            mem_total: 0,
            power_limit_mw: None,
            driver: Arc::from(""),
            nvml: Arc::from(""),
            supports_process_util: false,
            persistent_key: Arc::from("gpu:card"),
            hot_c: None,
        }],
    }))
}

fn api_versions_msg() -> EngineMsg {
    src(SourceUpdate::GpuApiVersions(ApiVersions {
        devices: vec![GpuApiVersions {
            pci_bus_id: BUS.to_string(),
            vulkan_api: Some("1.4.312".to_string()),
            vulkan_driver: None,
            opengl: Some("4.6".to_string()),
        }],
    }))
}

fn inventory_msg(device: DeviceIdx) -> EngineMsg {
    src(SourceUpdate::Inventory(Box::new(InventorySnapshot {
        graphics: Arc::from([GraphicsAdapter {
            device: Some(device),
            ..GraphicsAdapter::default()
        }]),
        ..InventorySnapshot::default()
    })))
}

fn gpu_idx(rig: &Rig) -> DeviceIdx {
    rig.latest()
        .devices
        .find(&DeviceIdentity::Gpu {
            uuid: [1; 16],
            pci_bus_id: Arc::from(BUS),
        })
        .expect("GpuInfo added the device")
        .idx
}

fn assert_versions(rig: &Rig) {
    let snap = rig.latest();
    let g = &snap.inventory.graphics[0];
    assert_eq!(&*g.vulkan_version.value, "1.4.312");
    assert_eq!(g.vulkan_version.validity, Validity::Valid);
    assert_eq!(&*g.opengl_version.value, "4.6");
    assert_eq!(g.opengl_version.validity, Validity::Valid);
}

#[test]
fn gpu_api_versions_merge_order_independent() {
    // Inventory first, then the versions.
    let mut rig = Rig::new();
    rig.run(vec![gpu_info_msg()])
        .expect("no invariant violation");
    let idx = gpu_idx(&rig);
    rig.run(vec![inventory_msg(idx), api_versions_msg()])
        .expect("no invariant violation");
    assert_versions(&rig);
    rig.passed();

    // The versions first: kept and merged when Inventory arrives.
    let mut rig = Rig::new();
    rig.run(vec![gpu_info_msg(), api_versions_msg()])
        .expect("no invariant violation");
    let idx = gpu_idx(&rig);
    rig.run(vec![inventory_msg(idx)])
        .expect("no invariant violation");
    assert_versions(&rig);
    rig.passed();
}

#[test]
fn connections_failed_health_after_update() {
    let mut rig = Rig::new();
    rig.run(vec![connections_msg(Vec::new())])
        .expect("no invariant violation");
    assert_eq!(rig.latest().connections.header.validity, Validity::Valid);
    rig.run(vec![src(SourceUpdate::Health {
        id: SourceId::Connections,
        state: SourceState::Failed,
        last_error: None,
        t_ns: 0,
    })])
    .expect("no invariant violation");
    assert_eq!(rig.latest().connections.header.validity, Validity::Failed);
    rig.passed();
}

#[test]
fn connection_attribution_fills_process_network() {
    let mut rig = Rig::new();
    rig.run(vec![sweep_of(SEC, &[1, 2])])
        .expect("no invariant violation");
    let mut attribution = rustc_hash::FxHashMap::default();
    attribution.insert(
        proc_key(1),
        tl_collect::net::NetRate {
            rx_bps: 1000.0,
            tx_bps: 250.0,
            shared: false,
            validity: Validity::Valid,
        },
    );
    rig.run(vec![src(SourceUpdate::Connections(ConnectionsUpdate {
        t_ns: SEC,
        records: Vec::new(),
        validity: Validity::Valid,
        attribution,
    }))])
    .expect("no invariant violation");

    let check = |snap: &Snapshot| {
        let r = snap.processes.get(proc_key(1)).expect("pid 1 is live");
        assert_eq!((r.net_rx_bps, r.net_tx_bps), (1000.0, 250.0));
        assert_eq!(r.validity.get(ProcessField::NetRx), Validity::Valid);
        let other = snap.processes.get(proc_key(2)).expect("pid 2 is live");
        assert_eq!((other.net_rx_bps, other.net_tx_bps), (0.0, 0.0));
        assert_eq!(other.validity.get(ProcessField::NetTx), Validity::Valid);
    };
    check(&rig.latest());

    // A new sweep keeps the rates until the next ConnectionsUpdate.
    rig.run(vec![sweep_of(2 * SEC, &[1, 2])])
        .expect("no invariant violation");
    check(&rig.latest());
    rig.passed();
}

fn startup_entry(
    name: &str,
    status: tl_model::snapshot::StartupStatus,
) -> tl_model::snapshot::StartupEntry {
    use tl_model::snapshot::{Impact, StartupEntry, StartupKind, StartupScope};
    use tl_model::table::{StartupRef, StartupSource};
    StartupEntry {
        id: StartupRef {
            source: StartupSource::AutostartUser,
            id: format!("{name}.desktop").into(),
        },
        name: name.into(),
        icon_path: None,
        publisher: None,
        status,
        impact: Impact::NotMeasured,
        impact_detail: None,
        state_code: None,
        kind: StartupKind::AutostartUser,
        location: "/home/u/.config/autostart".into(),
        command: name.into(),
        source_path: format!("/home/u/.config/autostart/{name}.desktop").into(),
        can_toggle: true,
        can_delete: true,
        can_run: true,
        overridden_by_user: false,
        resolved_path: None,
        file_exists: true,
        source_word: "XDG autostart",
        scope: StartupScope::User,
        only_show_in: Default::default(),
        not_show_in: Default::default(),
        try_exec: None,
        autostart_phase: None,
        generated_unit: None,
        overrides: None,
    }
}

#[test]
fn startup_counts_follow_text_filter() {
    use tl_model::snapshot::StartupStatus;
    let mut rig = Rig::new();
    rig.run(vec![src(SourceUpdate::Startup(StartupUpdate {
        entries: vec![
            startup_entry("alpha", StartupStatus::Enabled),
            startup_entry("beta", StartupStatus::Enabled),
            startup_entry("zebra", StartupStatus::Disabled),
        ],
        validity: Validity::Valid,
    }))])
    .expect("no invariant violation");
    let c = rig.latest().startup.counts;
    assert_eq!((c.total, c.enabled, c.disabled), (3, 2, 1));

    rig.run(vec![cmd(Command::SetSysTableQuery(SysTableQuery {
        table: SysTable::Startup,
        generation: 2,
        sort: SysSortSpec {
            column: SysColumnId::all(SysTable::Startup)[0],
            ascending: true,
        },
        filter: Arc::from("zebra"),
        expanded: Arc::from([]),
        services: None,
    }))])
    .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.startup.rows.len(), 1);
    let c = snap.startup.counts;
    assert_eq!((c.total, c.enabled, c.disabled), (1, 0, 1));
    rig.passed();
}

use tl_model::snapshot::DiskDrive;

#[test]
fn inventory_devices_from_pci_slot_and_disk_name() {
    // The worker sends `device: None` with the slot or name; the reducer finds the catalog entry.
    let mut rig = Rig::new();
    let disk = disk_id("nvme0n1", 0);
    rig.run(vec![
        gpu_info_msg(),
        api_versions_msg(),
        disks_msg(SEC, vec![(disk.clone(), disk_totals(1.0, 1.0))]),
    ])
    .expect("no invariant violation");
    let gpu = gpu_idx(&rig);
    let disk_idx = rig.idx(&disk);
    rig.run(vec![src(SourceUpdate::Inventory(Box::new(
        InventorySnapshot {
            graphics: Arc::from([
                GraphicsAdapter {
                    pci_slot: Some(Arc::from(BUS.to_ascii_uppercase())),
                    ..GraphicsAdapter::default()
                },
                GraphicsAdapter {
                    pci_slot: Some(Arc::from("0000:09:00.0")),
                    ..GraphicsAdapter::default()
                },
            ]),
            disks: Arc::from([
                DiskDrive {
                    name: Some(Arc::from("nvme0n1")),
                    ..DiskDrive::default()
                },
                DiskDrive {
                    name: Some(Arc::from("sr0")),
                    ..DiskDrive::default()
                },
            ]),
            ..InventorySnapshot::default()
        },
    )))])
    .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.inventory.graphics[0].device, Some(gpu));
    assert_versions(&rig);
    let other = &snap.inventory.graphics[1];
    assert_eq!(other.device, None);
    assert_eq!(other.vulkan_version.validity, Validity::WarmingUp);
    assert_eq!(snap.inventory.disks[0].device, Some(disk_idx));
    assert_eq!(snap.inventory.disks[1].device, None);
    rig.passed();
}

#[test]
fn inventory_devices_remapped_when_catalog_gains_nvidia_gpu_or_disk() {
    // Inventory first: no catalog entry matches yet.
    let mut rig = Rig::new();
    rig.run(vec![
        api_versions_msg(),
        src(SourceUpdate::Inventory(Box::new(InventorySnapshot {
            graphics: Arc::from([GraphicsAdapter {
                pci_slot: Some(Arc::from(BUS)),
                ..GraphicsAdapter::default()
            }]),
            disks: Arc::from([DiskDrive {
                name: Some(Arc::from("nvme0n1")),
                ..DiskDrive::default()
            }]),
            ..InventorySnapshot::default()
        }))),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.inventory.graphics[0].device, None);
    assert_eq!(snap.inventory.disks[0].device, None);

    // NVML names the bus with an 8-digit domain; the adapter and the versions use 4 digits.
    let nvml = DeviceIdentity::Gpu {
        uuid: [2; 16],
        pci_bus_id: Arc::from("00000000:01:00.0"),
    };
    let disk = disk_id("nvme0n1", 0);
    rig.run(vec![
        src(SourceUpdate::GpuInfo(GpuInfoUpdate {
            devices: vec![GpuStaticInfo {
                identity: nvml.clone(),
                name: Arc::from("NVIDIA Card"),
                mem_total: 0,
                power_limit_mw: None,
                driver: Arc::from(""),
                nvml: Arc::from(""),
                supports_process_util: true,
                persistent_key: Arc::from("gpu:nvidia"),
                hot_c: None,
            }],
        })),
        disks_msg(SEC, vec![(disk.clone(), disk_totals(1.0, 1.0))]),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.inventory.graphics[0].device, Some(rig.idx(&nvml)));
    assert_versions(&rig);
    assert_eq!(snap.inventory.disks[0].device, Some(rig.idx(&disk)));
    rig.passed();
}

// ---- Mixed-vendor GPUs (tasklens-8q0.37) ----

fn gpu_id(uuid: [u8; 16], bus: &str) -> DeviceIdentity {
    DeviceIdentity::Gpu {
        uuid,
        pci_bus_id: Arc::from(bus),
    }
}

fn gpu_static(identity: &DeviceIdentity, supports_process_util: bool) -> GpuStaticInfo {
    GpuStaticInfo {
        identity: identity.clone(),
        name: Arc::from("Card"),
        mem_total: 0,
        power_limit_mw: None,
        driver: Arc::from(""),
        nvml: Arc::from(""),
        supports_process_util,
        persistent_key: Arc::from("gpu:card"),
        hot_c: None,
    }
}

/// The `Devices` list the DRM worker sends for `cards`.
fn drm_list(cards: &[&DeviceIdentity]) -> EngineMsg {
    src(SourceUpdate::Devices(DeviceList {
        t_ns: now_boot_ns(),
        kinds: DeviceKinds::GPUS,
        entries: cards
            .iter()
            .map(|&id| DeviceDesc {
                identity: id.clone(),
                display_name: Arc::from("AMD Card"),
                parent: None,
                persistent_key: Arc::from("gpu:amd"),
                net_kind: None,
                hot_c: None,
            })
            .collect(),
    }))
}

/// A GPU sample with measured power per card and no process rows.
fn gpu_sample(cards: &[(&DeviceIdentity, f32)]) -> EngineMsg {
    src(SourceUpdate::Gpu(GpuSample {
        t_ns: now_boot_ns(),
        devices: cards
            .iter()
            .map(|&(id, watts)| {
                (
                    id.clone(),
                    GpuTotals {
                        groups: Default::default(),
                        vram_groups: Default::default(),
                        device: DeviceIdx(0),
                        util_pct: Metric::valid(10.0),
                        mem_util_pct: Metric::default(),
                        mem_used: Metric::valid(1024),
                        mem_total: Metric::valid(4096),
                        shared_used: Metric::default(),
                        shared_total: Metric::default(),
                        enc_pct: Metric::default(),
                        dec_pct: Metric::default(),
                        mem_reserved: Metric::default(),
                        enc_sessions: Metric::default(),
                        enc_dec_shared: false,
                        temp_c: Metric::default(),
                        temp_edge_c: Metric::default(),
                        temp_junction_c: Metric::default(),
                        temp_mem_c: Metric::default(),
                        power_w: Metric::valid(watts),
                        power_limit_w: Metric::default(),
                        clock_gfx_mhz: Metric::default(),
                        clock_mem_mhz: Metric::default(),
                        fan_pct: Metric::default(),
                        pcie_rx_bps: Metric::default(),
                        pcie_tx_bps: Metric::default(),
                        engines: Default::default(),
                        throttling: Default::default(),
                        fdinfo_partial: false,
                        energy_since_boot: Metric::default(),
                        clock_video_mhz: Metric::default(),
                        pstate: Metric::default(),
                        clock_event_reasons: Metric::default(),
                        fan_rpm: Metric::default(),
                        pcie_gen: Metric::default(),
                        pcie_width: Metric::default(),
                        info: Arc::default(),
                    },
                )
            })
            .collect(),
        processes: None,
        drm_processes: None,
    }))
}

/// `gpu_sample` for `card` with these NVIDIA and DRM process rows.
fn gpu_rows_msg(
    card: &DeviceIdentity,
    nvidia: Option<Vec<GpuProcessSample>>,
    drm: Option<&[(u32, u64)]>,
) -> EngineMsg {
    let mut msg = gpu_sample(&[(card, 10.0)]);
    let pdev = match card {
        DeviceIdentity::Gpu { pci_bus_id, .. } => Arc::clone(pci_bus_id),
        _ => unreachable!("a GPU identity"),
    };
    if let EngineMsg::Source(SourceUpdate::Gpu(s)) = &mut msg {
        s.processes = nvidia;
        s.drm_processes = drm.map(|rows| {
            rows.iter()
                .map(|&(pid, vram_bytes)| DrmProcessVram::new(Arc::clone(&pdev), pid, vram_bytes))
                .collect()
        });
    }
    msg
}

/// `gpu_vram_bytes` of `pid` in `snap`.
fn vram_of(snap: &Snapshot, pid: u32) -> Vec<u64> {
    let i = snap
        .processes
        .records
        .iter()
        .position(|r| r.key == proc_key(pid))
        .expect("the record is published");
    snap.processes.extras_p2[i].gpu_vram_bytes.to_vec()
}

/// tasklens-hjn.37: every reported engine gets its series; an engine the card does not report
/// gets none.
#[test]
fn gpu_engine_series_per_reported_engine() {
    let mut rig = Rig::new();
    let amd = gpu_id([0; 16], "0000:03:00.0");
    let mut msg = gpu_sample(&[(&amd, 10.0)]);
    if let EngineMsg::Source(SourceUpdate::Gpu(s)) = &mut msg {
        let engines = &mut s.devices[0].1.engines;
        engines.set(GpuEngine::Gpu, Metric::valid(10.0));
        engines.set(GpuEngine::Compute, Metric::valid(12.5));
        engines.set(GpuEngine::Dma, Metric::with(Validity::WarmingUp));
    }
    rig.run(vec![drm_list(&[&amd]), msg])
        .expect("no invariant violation");
    let snap = rig.latest();
    let series = |metric| {
        snap.series.get(SeriesId {
            device: rig.idx(&amd),
            metric,
        })
    };
    let compute = series(MetricId::GPU_ENGINE_COMPUTE).expect("compute series exists");
    assert_eq!(compute.samples.len(), 1);
    assert_eq!(compute.samples[0].value, 12.5);
    assert!(!has_gap(compute.samples[0]));
    assert!(compute.samples[0].flags.contains(SampleFlags::VALID));
    // A WarmingUp engine is listed, so its series exists with a sample that is not valid.
    let dma = series(MetricId::GPU_ENGINE_DMA).expect("dma series exists");
    assert!(!dma.samples[0].flags.contains(SampleFlags::VALID));
    assert!(series(MetricId::GPU_ENGINE_JPEG).is_none());
    assert!(series(MetricId::GPU_ENGINE_MEMCTL).is_none());
    assert_eq!(
        series(MetricId::GPU_UTIL).expect("util series").samples[0].value,
        10.0
    );
    rig.passed();
}

/// tasklens-hjn.43: the memory clock gets its own series, next to the graphics clock.
#[test]
fn gpu_mem_clock_series_gets_samples() {
    let mut rig = Rig::new();
    let read = gpu_id([0; 16], "0000:03:00.0");
    let failed = gpu_id([0; 16], "0000:04:00.0");
    let mut msg = gpu_sample(&[(&read, 10.0), (&failed, 10.0)]);
    if let EngineMsg::Source(SourceUpdate::Gpu(s)) = &mut msg {
        s.devices[0].1.clock_gfx_mhz = Metric::valid(1_905);
        s.devices[0].1.clock_mem_mhz = Metric::valid(7_001);
        s.devices[1].1.clock_mem_mhz = Metric::with(Validity::Failed);
    }
    rig.run(vec![drm_list(&[&read, &failed]), msg])
        .expect("no invariant violation");
    let snap = rig.latest();
    let series = |id: &DeviceIdentity, metric| {
        snap.series
            .get(SeriesId {
                device: rig.idx(id),
                metric,
            })
            .expect("series exists")
    };
    let mem = series(&read, MetricId::GPU_MEM_CLOCK);
    assert_eq!(mem.samples.len(), 1);
    assert_eq!(mem.samples[0].value, 7_001.0);
    assert!(mem.samples[0].flags.contains(SampleFlags::VALID));
    assert_eq!(series(&read, MetricId::GPU_CLOCK).samples[0].value, 1_905.0);
    // A failed reading is a sample that is not valid, never a valid zero.
    let mem = series(&failed, MetricId::GPU_MEM_CLOCK);
    assert_eq!(mem.samples.len(), 1);
    assert!(!mem.samples[0].flags.contains(SampleFlags::VALID));
    rig.passed();
}

#[test]
fn drm_vram_valid_on_amd_only() {
    let mut rig = Rig::new();
    let amd = gpu_id([0; 16], "0000:03:00.0");
    rig.run(vec![
        drm_list(&[&amd]),
        src(SourceUpdate::GpuInfo(GpuInfoUpdate {
            devices: vec![gpu_static(&amd, false)],
        })),
        sweep_without_pss(now_boot_ns(), &[1, 2]),
    ])
    .expect("no invariant violation");
    let swept = record_of(&rig.latest(), proc_key(1)).validity;
    // No worker sent process rows yet: the GPU fields keep the sweep's validity.
    rig.run(vec![gpu_sample(&[(&amd, 10.0)])])
        .expect("no invariant violation");
    assert_eq!(record_of(&rig.latest(), proc_key(1)).validity, swept);

    rig.run(vec![gpu_rows_msg(&amd, None, Some(&[(2, 4096)]))])
        .expect("no invariant violation");
    let snap = rig.latest();
    let busy = record_of(&snap, proc_key(2));
    assert_eq!(busy.gpu_mem_bytes, 4096);
    assert_eq!(busy.validity.get(ProcessField::GpuMem), Validity::Valid);
    assert_eq!(
        busy.validity.get(ProcessField::GpuUtil),
        Validity::Valid,
        "DRM rows give the utilization (tasklens-pdu.84)"
    );
    assert_eq!(vram_of(&snap, 2), [4096], "the AMD card is GPU 0");
    let idle = record_of(&snap, proc_key(1));
    assert_eq!(idle.gpu_mem_bytes, 0);
    assert_eq!(
        idle.validity.get(ProcessField::GpuMem),
        Validity::Valid,
        "a process without a DRM row uses no VRAM"
    );
    assert_eq!(idle.validity.get(ProcessField::GpuUtil), Validity::Valid);
    assert!(vram_of(&snap, 1).iter().all(|&b| b == 0));
    rig.passed();
}

#[test]
fn drm_vram_valid_with_nvidia_and_amd() {
    let mut rig = Rig::new();
    // Columns by PCI bus: NVIDIA GPU 0, AMD GPU 1.
    let nvidia = gpu_id([9; 16], "00000000:01:00.0");
    let amd = gpu_id([0; 16], "0000:03:00.0");
    let nv_row = |pid, mem| GpuProcessSample {
        uuid: [9; 16],
        pid,
        sm_pct: Reading::Ok(20),
        mem_pct: Reading::Ok(0),
        enc_pct: Reading::Ok(0),
        dec_pct: Reading::Ok(0),
        mem_used: Reading::Ok(mem),
    };
    rig.run(vec![
        src(SourceUpdate::GpuInfo(GpuInfoUpdate {
            devices: vec![gpu_static(&nvidia, true)],
        })),
        drm_list(&[&amd]),
        src(SourceUpdate::GpuInfo(GpuInfoUpdate {
            devices: vec![gpu_static(&amd, false)],
        })),
        sweep_without_pss(now_boot_ns(), &[1, 2, 3]),
        gpu_sample(&[(&nvidia, 10.0)]),
        gpu_sample(&[(&amd, 10.0)]),
    ])
    .expect("no invariant violation");
    // The GPU columns come from the published catalog, so the rows go in a later run.
    rig.run(vec![
        gpu_rows_msg(&nvidia, Some(vec![nv_row(1, 1000), nv_row(2, 2000)]), None),
        gpu_rows_msg(&amd, None, Some(&[(2, 300), (3, 400)])),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();

    // NVIDIA only.
    let r = record_of(&snap, proc_key(1));
    assert_eq!(r.gpu_mem_bytes, 1000);
    assert_eq!(r.validity.get(ProcessField::GpuMem), Validity::Valid);
    assert_eq!(r.validity.get(ProcessField::GpuUtil), Validity::Valid);
    assert_eq!(vram_of(&snap, 1), [1000]);
    // Both cards.
    let r = record_of(&snap, proc_key(2));
    assert_eq!(r.gpu_mem_bytes, 2300);
    assert_eq!(r.validity.get(ProcessField::GpuMem), Validity::Valid);
    assert!((r.gpu_util_pct - 20.0).abs() < f32::EPSILON);
    assert_eq!(vram_of(&snap, 2), [2000, 300]);
    // AMD only: utilization is a valid 0 because the NVIDIA card reports per process.
    let r = record_of(&snap, proc_key(3));
    assert_eq!(r.gpu_mem_bytes, 400);
    assert_eq!(r.validity.get(ProcessField::GpuMem), Validity::Valid);
    assert_eq!(r.validity.get(ProcessField::GpuUtil), Validity::Valid);
    assert!(r.gpu_util_pct.abs() < f32::EPSILON);
    assert_eq!(vram_of(&snap, 3), [0, 400]);
    rig.passed();
}

/// tasklens-pdu.82: encode and decode are the max over devices, the engine is the busiest one
/// with its GPU slot, and a process without a sample on a supporting device gets `None`.
#[test]
fn nvidia_encode_decode_and_engine_fields() {
    use tl_model::process::{GpuEngineKind, GpuEngineUse};
    let mut rig = Rig::new();
    let a = gpu_id([8; 16], "00000000:01:00.0");
    let b = gpu_id([9; 16], "00000000:02:00.0");
    let c = gpu_id([10; 16], "00000000:03:00.0");
    let row = |uuid, pid, sm, enc, dec| GpuProcessSample {
        uuid,
        pid,
        sm_pct: Reading::Ok(sm),
        mem_pct: Reading::Ok(0),
        enc_pct: Reading::Ok(enc),
        dec_pct: Reading::Ok(dec),
        mem_used: Reading::Ok(1),
    };
    rig.run(vec![
        src(SourceUpdate::GpuInfo(GpuInfoUpdate {
            devices: vec![
                gpu_static(&a, true),
                gpu_static(&b, true),
                gpu_static(&c, false),
            ],
        })),
        sweep_without_pss(now_boot_ns(), &[1, 2, 3, 4]),
        gpu_sample(&[(&a, 10.0), (&b, 10.0), (&c, 10.0)]),
    ])
    .expect("no invariant violation");
    // One sample carries the rows of every device; a later sample replaces them.
    let mut msg = gpu_sample(&[(&a, 10.0), (&b, 10.0), (&c, 10.0)]);
    if let EngineMsg::Source(SourceUpdate::Gpu(s)) = &mut msg {
        s.processes = Some(vec![
            row([8; 16], 1, 10, 30, 5),
            row([8; 16], 2, 20, 20, 20),
            row([9; 16], 1, 10, 20, 60),
            row([10; 16], 4, 90, 80, 70),
        ]);
    }
    rig.run(vec![msg]).expect("no invariant violation");
    let snap = rig.latest();
    let p2 = |pid| {
        let i = snap
            .processes
            .records
            .iter()
            .position(|r| r.key == proc_key(pid))
            .expect("the record is published");
        snap.processes.extras_p2[i].clone()
    };
    let one = p2(1);
    assert_eq!(one.gpu_encode_pct, Some(30.0));
    assert_eq!(one.gpu_decode_pct, Some(60.0));
    assert_eq!(
        one.gpu_engine,
        Some(GpuEngineUse {
            gpu: 1,
            engine: GpuEngineKind::Decode,
            pct: 60.0
        })
    );
    assert_eq!(one.gpu_mem_shared_bytes, None);
    // A three-way tie goes to 3D/Compute.
    assert_eq!(
        p2(2).gpu_engine,
        Some(GpuEngineUse {
            gpu: 0,
            engine: GpuEngineKind::Compute3d,
            pct: 20.0
        })
    );
    // No sample: all None.
    let none = p2(3);
    assert_eq!(none.gpu_encode_pct, None);
    assert_eq!(none.gpu_decode_pct, None);
    assert_eq!(none.gpu_engine, None);
    // A row on a device without process utilization is ignored.
    let unsupported = p2(4);
    assert_eq!(unsupported.gpu_encode_pct, None);
    assert_eq!(unsupported.gpu_decode_pct, None);
    assert_eq!(unsupported.gpu_engine, None);
    rig.passed();
}

/// A DRM row with these values for `pid` on `card`.
fn drm_full_row(
    card: &DeviceIdentity,
    pid: u32,
    shared: u64,
    engines: &[(&str, f32)],
    encode: Option<f32>,
    decode: Option<f32>,
) -> DrmProcessVram {
    let DeviceIdentity::Gpu { pci_bus_id, .. } = card else {
        unreachable!("a GPU identity")
    };
    let mut row = DrmProcessVram::new(Arc::clone(pci_bus_id), pid, 0);
    row.shared_bytes = shared;
    row.engines = engines.iter().map(|&(n, p)| (Arc::from(n), p)).collect();
    row.encode_pct = encode;
    row.decode_pct = decode;
    row
}

/// tasklens-pdu.84: a DRM row gives shared bytes, encode, decode, the engine label and the
/// GPU utilization; rows of one pid add their shared bytes.
#[test]
fn drm_rows_fill_the_phase_two_gpu_columns() {
    use tl_model::process::{GpuEngineKind, GpuEngineUse};
    let mut rig = Rig::new();
    let amd = gpu_id([0; 16], "0000:03:00.0");
    rig.run(vec![
        drm_list(&[&amd]),
        src(SourceUpdate::GpuInfo(GpuInfoUpdate {
            devices: vec![gpu_static(&amd, false)],
        })),
        sweep_without_pss(now_boot_ns(), &[1, 2]),
        gpu_sample(&[(&amd, 10.0)]),
    ])
    .expect("no invariant violation");
    let mut msg = gpu_sample(&[(&amd, 10.0)]);
    if let EngineMsg::Source(SourceUpdate::Gpu(s)) = &mut msg {
        s.drm_processes = Some(vec![
            drm_full_row(
                &amd,
                1,
                1000,
                &[("gfx", 12.0), ("video", 40.0)],
                Some(40.0),
                None,
            ),
            drm_full_row(&amd, 1, 500, &[("gfx", 30.0)], None, Some(7.0)),
            drm_full_row(&amd, 2, 0, &[], None, None),
        ]);
    }
    rig.run(vec![msg]).expect("no invariant violation");
    let snap = rig.latest();
    let p2 = |pid| {
        let i = snap
            .processes
            .records
            .iter()
            .position(|r| r.key == proc_key(pid))
            .expect("the record is published");
        snap.processes.extras_p2[i].clone()
    };
    let one = p2(1);
    assert_eq!(one.gpu_mem_shared_bytes, Some(1500));
    assert_eq!(one.gpu_encode_pct, Some(40.0));
    assert_eq!(one.gpu_decode_pct, Some(7.0));
    assert_eq!(
        one.gpu_engine,
        Some(GpuEngineUse {
            gpu: 0,
            engine: GpuEngineKind::Drm(Arc::from("video")),
            pct: 40.0
        })
    );
    let r = record_of(&snap, proc_key(1));
    assert!((r.gpu_util_pct - 40.0).abs() < f32::EPSILON);
    // A row without engines (first scan): shared bytes only.
    let two = p2(2);
    assert_eq!(two.gpu_mem_shared_bytes, Some(0));
    assert_eq!(two.gpu_encode_pct, None);
    assert_eq!(two.gpu_engine, None);
    rig.passed();
}

/// tasklens-pdu.84: NVIDIA and DRM rows for one pid give the busier engine and the larger
/// encode.
#[test]
fn nvidia_and_drm_rows_give_the_busier_engine() {
    use tl_model::process::{GpuEngineKind, GpuEngineUse};
    let mut rig = Rig::new();
    let nvidia = gpu_id([9; 16], "00000000:01:00.0");
    let amd = gpu_id([0; 16], "0000:03:00.0");
    rig.run(vec![
        src(SourceUpdate::GpuInfo(GpuInfoUpdate {
            devices: vec![gpu_static(&nvidia, true)],
        })),
        drm_list(&[&amd]),
        src(SourceUpdate::GpuInfo(GpuInfoUpdate {
            devices: vec![gpu_static(&amd, false)],
        })),
        sweep_without_pss(now_boot_ns(), &[1, 2]),
        gpu_sample(&[(&nvidia, 10.0)]),
        gpu_sample(&[(&amd, 10.0)]),
    ])
    .expect("no invariant violation");
    let nv = |pid, sm, enc| GpuProcessSample {
        uuid: [9; 16],
        pid,
        sm_pct: Reading::Ok(sm),
        mem_pct: Reading::Ok(0),
        enc_pct: Reading::Ok(enc),
        dec_pct: Reading::Ok(0),
        mem_used: Reading::Ok(1),
    };
    let mut a = gpu_sample(&[(&nvidia, 10.0)]);
    if let EngineMsg::Source(SourceUpdate::Gpu(s)) = &mut a {
        s.processes = Some(vec![nv(1, 20, 10), nv(2, 90, 0)]);
    }
    let mut b = gpu_sample(&[(&amd, 10.0)]);
    if let EngineMsg::Source(SourceUpdate::Gpu(s)) = &mut b {
        s.drm_processes = Some(vec![
            drm_full_row(&amd, 1, 0, &[("gfx", 50.0)], Some(25.0), None),
            drm_full_row(&amd, 2, 0, &[("gfx", 30.0)], None, None),
        ]);
    }
    rig.run(vec![a, b]).expect("no invariant violation");
    let snap = rig.latest();
    let p2 = |pid| {
        let i = snap
            .processes
            .records
            .iter()
            .position(|r| r.key == proc_key(pid))
            .expect("the record is published");
        snap.processes.extras_p2[i].clone()
    };
    let one = p2(1);
    assert_eq!(
        one.gpu_engine,
        Some(GpuEngineUse {
            gpu: 1,
            engine: GpuEngineKind::Drm(Arc::from("gfx")),
            pct: 50.0
        })
    );
    assert_eq!(one.gpu_encode_pct, Some(25.0));
    assert_eq!(
        p2(2).gpu_engine,
        Some(GpuEngineUse {
            gpu: 0,
            engine: GpuEngineKind::Compute3d,
            pct: 90.0
        })
    );
    rig.passed();
}

#[test]
fn nvidia_and_amd_gpus_coexist() {
    let mut rig = Rig::new();
    let nvidia = gpu_id([9; 16], "00000000:01:00.0");
    let amd_a = gpu_id([0; 16], "0000:03:00.0");
    let amd_b = gpu_id([0; 16], "0000:04:00.0");
    rig.run(vec![
        src(SourceUpdate::GpuInfo(GpuInfoUpdate {
            devices: vec![gpu_static(&nvidia, true)],
        })),
        drm_list(&[&amd_a, &amd_b]),
        src(SourceUpdate::GpuInfo(GpuInfoUpdate {
            devices: vec![gpu_static(&amd_a, false), gpu_static(&amd_b, false)],
        })),
        gpu_sample(&[(&nvidia, 100.0)]),
        gpu_sample(&[(&amd_a, 30.0), (&amd_b, 40.0)]),
        gpu_sample(&[(&nvidia, 90.0)]),
        drm_list(&[&amd_a, &amd_b]),
    ])
    .expect("no invariant violation");

    let snap = rig.latest();
    let ids = [rig.idx(&nvidia), rig.idx(&amd_a), rig.idx(&amd_b)];
    for id in [&nvidia, &amd_a, &amd_b] {
        let entry = snap.devices.find(id).expect("device in the catalog");
        assert!(entry.present, "{id:?} stays present");
    }
    let mut rows: Vec<DeviceIdx> = snap.system.gpus.iter().map(|(idx, _)| *idx).collect();
    rows.sort_unstable();
    let mut want = ids.to_vec();
    want.sort_unstable();
    assert_eq!(
        rows, want,
        "a sample from one worker keeps the other worker's rows"
    );

    let state = &rig.reducer().apply_state;
    assert_eq!(state.gpu_cap(&[9; 16]), Some(true), "NVIDIA caps stay");
    assert_eq!(state.gpu_cap(&[0; 16]), Some(false), "AMD caps stay");
    assert_eq!(state.gpu_power_w(ids[0]), Some(90.0));
    assert_eq!(
        state.gpu_power_w(ids[1]),
        Some(30.0),
        "one entry per AMD card"
    );
    assert_eq!(
        state.gpu_power_w(ids[2]),
        Some(40.0),
        "one entry per AMD card"
    );

    // The DRM worker loses one card: only that card leaves.
    rig.run(vec![
        drm_list(&[&amd_a]),
        src(SourceUpdate::GpuInfo(GpuInfoUpdate {
            devices: vec![gpu_static(&amd_a, false)],
        })),
        gpu_sample(&[(&amd_a, 35.0)]),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    let present = |id: &DeviceIdentity| snap.devices.find(id).is_some_and(|e| e.present);
    assert!(present(&nvidia));
    assert!(present(&amd_a));
    assert!(!present(&amd_b));
    let rows: Vec<DeviceIdx> = snap.system.gpus.iter().map(|(idx, _)| *idx).collect();
    assert!(rows.contains(&ids[0]) && rows.contains(&ids[1]));
    assert!(!rows.contains(&ids[2]));
    assert_eq!(rig.reducer().apply_state.gpu_cap(&[9; 16]), Some(true));
    rig.passed();
}

/// tasklens-hjn.45: with no demand the sensors worker still lists a fan1..fan3 tree (fan3 at
/// 0 RPM), and all three fans reach the snapshot's device catalog. No value is read.
#[test]
fn sensors_list_fans_into_snapshot_without_demand() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("lab-reducer-three-fans");
    if dir.exists() {
        fs::remove_dir_all(&dir).expect("remove old fixture");
    }
    let chip = dir.join("sys/class/hwmon/hwmon0");
    fs::create_dir_all(&chip).expect("create hwmon0");
    fs::write(chip.join("name"), "nct6775\n").expect("write name");
    for (n, rpm) in [(1, 1500), (2, 900), (3, 0)] {
        fs::write(chip.join(format!("fan{n}_input")), format!("{rpm}\n")).expect("write fan");
    }

    // As `source::run` does: read the period for the current demand, then sample.
    let worker = SensorsSource::new(SysRoot::at(&dir));
    let period = worker.period(&Demand::default(), &EngineSettings::default());
    assert_eq!(period, Some(Duration::from_secs(30)));
    let (mut worker, update) = worker.sample();
    assert!(matches!(update, SourceUpdate::Devices(_)), "{update:?}");
    assert!(worker.take_extra().is_none());

    let mut rig = Rig::new();
    rig.run(vec![src(update)]).expect("reducer runs");
    let snap = rig.latest();
    let fans: Vec<DeviceIdentity> = snap
        .devices
        .entries
        .iter()
        .filter(|e| matches!(e.identity, DeviceIdentity::Fan { .. }))
        .map(|e| e.identity.clone())
        .collect();
    let want: Vec<DeviceIdentity> = (1..=3)
        .map(|index| DeviceIdentity::Fan {
            chip: Arc::from("nct6775"),
            index,
        })
        .collect();
    assert_eq!(fans, want);
    assert!(
        snap.system.sensors.is_empty(),
        "no value read without demand"
    );
}

/// A sweep of `rows` (pid, comm, RssAnon) for the current user, with no readable executable.
fn mem_sweep(t_ns: TimeNs, rows: &[(u32, &str, u64)]) -> EngineMsg {
    let uid = rustix::process::getuid().as_raw();
    let mut sweep = sweep_msg(t_ns);
    if let EngineMsg::Source(SourceUpdate::Processes(s)) = &mut sweep {
        s.records = rows
            .iter()
            .map(|&(pid, comm, rss)| {
                let mut r = proc_record(pid);
                r.uid = uid;
                r.rss_anon_bytes = rss;
                let mut meta = ProcessMeta::clone(&r.meta);
                meta.comm = comm.into();
                r.meta = Arc::new(meta);
                r
            })
            .collect();
        s.extras = rows.iter().map(|_| proc_extras()).collect();
    }
    sweep
}

fn mem_used_msg(t_ns: TimeNs, used: u64) -> EngineMsg {
    src(SourceUpdate::Memory(MemorySample {
        t_ns,
        totals: MemoryTotals {
            validity: Validity::Valid,
            total: 4 * used,
            available: 3 * used,
            used,
            ..MemoryTotals::default()
        },
        zram: Box::default(),
        swap_in_flags: SampleFlags::empty(),
        validity: Validity::Valid,
    }))
}

#[test]
fn memory_group_kernel_parts_published() {
    const MIB: u64 = 1 << 20;
    let mut rig = Rig::new();
    let mem = src(SourceUpdate::Memory(MemorySample {
        t_ns: SEC,
        totals: MemoryTotals {
            validity: Validity::Valid,
            total: 4000 * MIB,
            available: 3000 * MIB,
            used: 1000 * MIB,
            free: 1500 * MIB,
            cached: 800 * MIB,
            slab_reclaimable: 20 * MIB,
            slab_unreclaimable: 30 * MIB,
            zswap: 10 * MIB,
            kernel: Arc::new(KernelMemory {
                shmem: 100 * MIB,
                buffers: 50 * MIB,
                anon_pages: 600 * MIB,
                page_tables: 10 * MIB,
                kernel_stack: 5 * MIB,
                ..KernelMemory::default()
            }),
            ..MemoryTotals::default()
        },
        zram: Box::default(),
        swap_in_flags: SampleFlags::empty(),
        validity: Validity::Valid,
    }));
    rig.run(vec![mem, mem_sweep(SEC, &[(1, "a", 300 * MIB)])])
        .expect("no invariant violation");
    let snap = rig.latest();
    let value = |rig: &Rig, key: &str| {
        let dev = snap
            .devices
            .find(&DeviceIdentity::MemGroup { key: key.into() })
            .unwrap_or_else(|| panic!("{key} in the catalog"));
        assert_eq!(&*dev.persistent_key, format!("memgroup:{key}"));
        let v = rig.last_sample(SeriesId {
            device: dev.idx,
            metric: MetricId::MEM_GROUP,
        });
        (dev.display_name.to_string(), v.value)
    };
    let parts: Vec<(String, f32)> = [
        "k:shmem",
        "k:zswap",
        "k:slab",
        "k:kernel",
        "k:driver",
        "k:filecache",
    ]
    .iter()
    .map(|k| value(&rig, k))
    .collect();
    let names: Vec<&str> = parts.iter().map(|p| p.0.as_str()).collect();
    assert_eq!(
        names,
        [
            "Shared memory",
            "Compressed swap",
            "Kernel slab",
            "Other kernel",
            "Driver memory",
            "File cache in use"
        ]
    );
    let sum: f32 = parts.iter().map(|p| p.1).sum();
    let shared = value(&rig, "shared").1;
    assert_eq!(shared, 700.0 * MIB as f32);
    assert_eq!(sum, shared);
    // The six are series only: the band list keeps its three entries.
    assert_eq!(snap.system.memory.groups.len(), 3);
}

#[test]
fn memory_group_bands_published() {
    const MIB: u64 = 1 << 20;
    let mut rig = Rig::new();
    rig.run(vec![
        mem_used_msg(SEC, 1000 * MIB),
        mem_sweep(
            SEC,
            &[(1, "a", 100 * MIB), (2, "a", 200 * MIB), (3, "b", 50 * MIB)],
        ),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    let bands: Vec<(&str, &str, u32)> = snap
        .system
        .memory
        .groups
        .iter()
        .map(|b| (&*b.key, &*b.name, b.process_count))
        .collect();
    assert_eq!(
        bands,
        [
            ("comm:a", "a", 2),
            ("comm:b", "b", 1),
            ("other", "Other apps", 0),
            ("shared", "Shared and kernel", 0),
        ]
    );
    let value = |rig: &Rig, device| {
        rig.last_sample(SeriesId {
            device,
            metric: MetricId::MEM_GROUP,
        })
    };
    let values: Vec<f32> = snap
        .system
        .memory
        .groups
        .iter()
        .map(|b| value(&rig, b.device).value)
        .collect();
    let mib = MIB as f32;
    assert_eq!(values, [300.0 * mib, 50.0 * mib, 0.0, 650.0 * mib]);
    let shared = snap
        .devices
        .find(&DeviceIdentity::MemGroup {
            key: "shared".into(),
        })
        .expect("shared band in the catalog");
    assert_eq!(&*shared.persistent_key, "memgroup:shared");
    assert_eq!(&*shared.display_name, "Shared and kernel");

    // "b" leaves the sweep: its series gets one gap and the band list drops it. The sum of
    // the processes (300 MiB) is above In use (200 MiB), so Shared and kernel is 0 and "a" is
    // scaled to In use.
    let a_device = snap.system.memory.groups[0].device;
    let b_device = snap.system.memory.groups[1].device;
    rig.run(vec![
        mem_used_msg(2 * SEC, 200 * MIB),
        mem_sweep(2 * SEC, &[(1, "a", 100 * MIB), (2, "a", 200 * MIB)]),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.system.memory.groups.len(), 3);
    assert!(
        !value(&rig, b_device).is_valid(),
        "a group outside the top is a gap"
    );
    assert_eq!(value(&rig, a_device).value, 200.0 * mib);
    let other = snap.system.memory.groups[1].device;
    assert_eq!(value(&rig, other).value, 0.0);
    let shared = snap.system.memory.groups[2].device;
    assert_eq!(value(&rig, shared).value, 0.0);
    assert!(value(&rig, shared).is_valid());

    // A sweep without processes still publishes: "a" gets a gap and Shared and kernel holds
    // all of In use.
    rig.run(vec![
        mem_used_msg(3 * SEC, 200 * MIB),
        mem_sweep(3 * SEC, &[]),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    let keys: Vec<&str> = snap.system.memory.groups.iter().map(|b| &*b.key).collect();
    assert_eq!(keys, ["other", "shared"]);
    assert!(!value(&rig, a_device).is_valid(), "a has left the sweep");
    let at = |rig: &Rig, device| value(rig, device).t_ns;
    assert_eq!(at(&rig, shared), 3 * SEC);
    assert_eq!(value(&rig, shared).value, 200.0 * mib);
    assert_eq!(at(&rig, other), 3 * SEC);
    assert_eq!(value(&rig, other).value, 0.0);
}

/// A sweep of `rows` (pid, comm, RssAnon, cpu_pct) with a `/proc/stat` window of 1000 ticks:
/// `user` ticks of user + nice + system, 20 irq, 10 softirq, the rest idle.
fn cpu_sweep(t_ns: TimeNs, rows: &[(u32, &str, u64, f32)], user: u64) -> EngineMsg {
    let mem: Vec<(u32, &str, u64)> = rows.iter().map(|&(p, c, r, _)| (p, c, r)).collect();
    let mut sweep = mem_sweep(t_ns, &mem);
    if let EngineMsg::Source(SourceUpdate::Processes(s)) = &mut sweep {
        for (r, &(_, _, _, pct)) in s.records.iter_mut().zip(rows) {
            r.cpu_pct = pct;
        }
        let new = CpuTimes {
            user,
            irq: 20,
            softirq: 10,
            idle: 1000 - user - 30,
            ..CpuTimes::default()
        };
        let window = CpuWindow::between(&CpuTimes::default(), &new).expect("a window");
        s.cpu = Some(Box::new(SweepCpu {
            window,
            cgroups: Default::default(),
        }));
    }
    sweep
}

fn cpu_group_sample(rig: &Rig, device: DeviceIdx) -> Sample {
    rig.last_sample(SeriesId {
        device,
        metric: MetricId::CPU_GROUP,
    })
}

#[test]
fn cpu_group_top20_by_cpu() {
    const MIB: u64 = 1 << 20;
    // 25 programs. Memory ranks p24 first, CPU ranks p00 first.
    fn rows(names: &[String], cpu_of: impl Fn(u32) -> f32) -> Vec<(u32, &str, u64, f32)> {
        (0..25u32)
            .map(|i| {
                let name = names[i as usize].as_str();
                (i + 1, name, u64::from(i + 1) * MIB, cpu_of(i))
            })
            .collect()
    }
    let names: Vec<String> = (0..25).map(|i| format!("p{i:02}")).collect();
    let first = rows(&names, |i| (25 - i) as f32 * 0.1);
    let mut rig = Rig::new();
    rig.run(vec![cpu_sweep(SEC, &first, 500)])
        .expect("no invariant violation");
    let snap = rig.latest();
    let cpu_keys: Vec<&str> = snap.system.cpu.groups.iter().map(|b| &*b.key).collect();
    let mem_keys: Vec<&str> = snap.system.memory.groups.iter().map(|b| &*b.key).collect();
    assert_eq!(cpu_keys.len(), 20 + 1 + 5);
    assert_eq!(cpu_keys[0], "comm:p00");
    assert_eq!(cpu_keys[19], "comm:p19");
    assert_eq!(
        cpu_keys[20..],
        [
            "other",
            "cpu:kthreads",
            "cpu:irq",
            "cpu:softirq",
            "cpu:steal",
            "cpu:short"
        ]
    );
    assert_eq!(mem_keys[0], "comm:p24");
    assert_ne!(
        cpu_keys[..20],
        mem_keys[..20],
        "the CPU top 20 is ranked apart"
    );
    let short = snap
        .devices
        .find(&DeviceIdentity::MemGroup {
            key: "cpu:short".into(),
        })
        .expect("short-lived band in the catalog");
    assert_eq!(&*short.persistent_key, "memgroup:cpu:short");
    assert_eq!(&*short.display_name, "Short-lived processes");
    // The bands sum to busy CPU: 50% + 2% + 1%.
    let sum: f32 = snap
        .system
        .cpu
        .groups
        .iter()
        .map(|b| cpu_group_sample(&rig, b.device).value)
        .sum();
    assert!((sum - 53.0).abs() < 1e-3, "{sum}");

    // p00 drops to 0% and leaves the CPU top 20: its series gets one gap.
    let p00 = snap.system.cpu.groups[0].device;
    let second = rows(&names, |i| if i == 0 { 0.0 } else { (25 - i) as f32 * 0.1 });
    rig.run(vec![cpu_sweep(2 * SEC, &second, 500)])
        .expect("no invariant violation");
    let snap = rig.latest();
    assert!(!snap.system.cpu.groups.iter().any(|b| b.device == p00));
    assert_eq!(&*snap.system.cpu.groups[19].key, "comm:p20");
    let gap = cpu_group_sample(&rig, p00);
    assert!(!gap.is_valid(), "a group outside the CPU top 20 is a gap");
    assert_eq!(gap.t_ns, 2 * SEC);
    rig.run(vec![cpu_sweep(3 * SEC, &second, 500)])
        .expect("no invariant violation");
    let series = rig
        .latest()
        .series
        .get(SeriesId {
            device: p00,
            metric: MetricId::CPU_GROUP,
        })
        .map(|s| s.samples.len());
    assert_eq!(series, Some(2), "one valid sample, then one gap");

    // Two sweeps in a row without a window: each gives every CPU band a gap, the app bands
    // too, and both keep the band list. p01 to p04 are in the CPU top 20 only.
    let list = Arc::clone(&rig.latest().system.cpu.groups);
    for t in [4 * SEC, 5 * SEC] {
        let mut no_window = cpu_sweep(t, &second, 500);
        if let EngineMsg::Source(SourceUpdate::Processes(s)) = &mut no_window {
            s.cpu = None;
        }
        rig.run(vec![no_window]).expect("no invariant violation");
        let snap = rig.latest();
        assert_eq!(snap.system.cpu.groups, list);
        for band in snap.system.cpu.groups.iter() {
            let s = cpu_group_sample(&rig, band.device);
            assert!(!s.is_valid() && s.t_ns == t, "{} is a gap at {t}", band.key);
        }
    }

    // A CPU worker sample keeps the reducer's list.
    rig.run(vec![cpu_msg(6 * SEC, 50.0, true)])
        .expect("no invariant violation");
    assert_eq!(rig.latest().system.cpu.groups, list);

    // The window comes back: the app bands get values again.
    rig.run(vec![cpu_sweep(7 * SEC, &second, 500)])
        .expect("no invariant violation");
    let p01 = rig.latest().system.cpu.groups[0].clone();
    assert_eq!(&*p01.key, "comm:p01");
    let s = cpu_group_sample(&rig, p01.device);
    assert!(s.is_valid() && s.t_ns == 7 * SEC, "p01 has a value again");
}

#[test]
fn mem_group_devices_pruned() {
    const MIB: u64 = 1 << 20;
    // 19 groups high in memory with no CPU, 20 high in CPU with no memory, and one new group
    // per sweep at the top of memory. So 20 + 20 groups, Other apps, Shared and kernel, the six
    // kernel parts and the five CPU bands are published: 53 keys.
    let names: Vec<String> = (0..1000).map(|n| format!("new{n}")).collect();
    let mem: Vec<String> = (0..19).map(|i| format!("m{i:02}")).collect();
    let cpu: Vec<String> = (0..20).map(|i| format!("c{i:02}")).collect();
    let mut rig = Rig::new();
    for batch in 0..20 {
        let msgs: Vec<EngineMsg> = (0..50)
            .map(|k| {
                let n = batch * 50 + k;
                let mut rows: Vec<(u32, &str, u64, f32)> = Vec::new();
                rows.push((1, names[n].as_str(), 1000 * MIB, 0.0));
                for (i, m) in mem.iter().enumerate() {
                    rows.push((10 + i as u32, m.as_str(), 100 * MIB, 0.0));
                }
                for (i, c) in cpu.iter().enumerate() {
                    rows.push((100 + i as u32, c.as_str(), 0, 1.0));
                }
                cpu_sweep((n as u64 + 1) * SEC, &rows, 500)
            })
            .collect();
        rig.run(msgs).expect("no invariant violation");
        let devices = rig.reducer().apply_state.mem_groups().devices.len();
        assert_eq!(devices, 53, "batch {batch}");
    }
    // A group that comes back finds its catalog device again.
    let snap = rig.latest();
    let old = snap
        .devices
        .find(&DeviceIdentity::MemGroup {
            key: "comm:new3".into(),
        })
        .expect("catalog keeps the device")
        .idx;
    let mut rows: Vec<(u32, &str, u64, f32)> = vec![(1, "new3", 1000 * MIB, 0.0)];
    for (i, c) in cpu.iter().enumerate() {
        rows.push((100 + i as u32, c.as_str(), 0, 1.0));
    }
    rig.run(vec![cpu_sweep(2000 * SEC, &rows, 500)])
        .expect("no invariant violation");
    let snap = rig.latest();
    assert_eq!(snap.system.memory.groups[0].device, old);
}

// ---- GPU load and VRAM by app (tasklens-g00wx.1) ----

/// One GPU sample for `identity` with load `util`, `used` bytes of VRAM in use, and the given
/// process rows.
fn gpu_group_msg(
    identity: DeviceIdentity,
    util: f32,
    used: u64,
    nvidia: Option<Vec<GpuProcessSample>>,
    drm: Option<Vec<DrmProcessVram>>,
) -> EngineMsg {
    let mut msg = gpu_power_msg([0; 16], 100.0, &[]);
    if let EngineMsg::Source(SourceUpdate::Gpu(s)) = &mut msg {
        s.devices[0].0 = identity;
        s.devices[0].1.util_pct = Metric::valid(util);
        s.devices[0].1.mem_used = Metric::valid(used);
        s.processes = nvidia;
        s.drm_processes = drm;
    }
    msg
}

/// An NVML row: `sm` percent (`None`: no utilization sample for the process) and `mem` bytes.
fn nvml_row(uuid: [u8; 16], pid: u32, sm: Option<u32>, mem: u64) -> GpuProcessSample {
    GpuProcessSample {
        uuid,
        pid,
        sm_pct: sm.map_or(Reading::Unsupported, Reading::Ok),
        mem_pct: Reading::Ok(0),
        enc_pct: Reading::Unsupported,
        dec_pct: Reading::Unsupported,
        mem_used: Reading::Ok(mem),
    }
}

/// The band keys of the GPU's load list and VRAM list.
fn gpu_band_keys(snap: &Snapshot) -> (Vec<String>, Vec<String>) {
    let g = &snap.system.gpus[0].1;
    let keys = |bands: &[MemGroupBand]| bands.iter().map(|b| b.key.to_string()).collect();
    (keys(&g.groups), keys(&g.vram_groups))
}

/// The last sample of `metric` on each band of `bands`.
fn gpu_band_values(rig: &Rig, bands: &[MemGroupBand], metric: MetricId) -> Vec<Sample> {
    bands
        .iter()
        .map(|b| {
            rig.last_sample(SeriesId {
                device: b.device,
                metric,
            })
        })
        .collect()
}

#[test]
fn gpu_and_vram_groups_per_nvidia_gpu() {
    const MIB: u64 = 1 << 20;
    let uuid = [7; 16];
    let gpu = DeviceIdentity::Gpu {
        uuid,
        pci_bus_id: Arc::from("0000:01:00.0"),
    };
    let mut rig = Rig::new();
    let procs = [
        (1, "game", MIB),
        (2, "game", MIB),
        (3, "obs", MIB),
        (4, "editor", MIB),
        (5, "shell", MIB),
    ];
    // pid 4 has VRAM but no utilization sample: an idle app. pid 9 is not in the sweep.
    let rows = vec![
        nvml_row(uuid, 1, Some(30), 300),
        nvml_row(uuid, 2, Some(25), 200),
        nvml_row(uuid, 3, Some(10), 100),
        nvml_row(uuid, 4, None, 50),
        nvml_row(uuid, 9, Some(5), 40),
    ];
    rig.run(vec![
        gpu_info(uuid, true),
        mem_sweep(SEC, &procs),
        gpu_group_msg(gpu.clone(), 80.0, 1000, Some(rows), None),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    let (load_keys, vram_keys) = gpu_band_keys(&snap);
    assert_eq!(
        load_keys,
        ["comm:game", "comm:obs", "comm:editor", "other", "driver"]
    );
    assert_eq!(
        vram_keys,
        ["comm:game", "comm:obs", "comm:editor", "other", "driver"]
    );
    let g = &snap.system.gpus[0].1;
    assert_eq!(g.groups[0].process_count, 2);
    let load = gpu_band_values(&rig, &g.groups, MetricId::GPU_GROUP);
    let values: Vec<f32> = load.iter().map(|s| s.value).collect();
    // pid 9 is unknown, so its 5% is in "Other / driver": 80 - 55 - 10.
    assert_eq!(values, [55.0, 10.0, 0.0, 0.0, 15.0]);
    assert!(
        load.iter().all(Sample::is_valid),
        "the idle app reads 0, not a gap"
    );
    assert_eq!(
        values.iter().sum::<f32>(),
        80.0,
        "the stack is the GPU load"
    );
    let vram = gpu_band_values(&rig, &g.vram_groups, MetricId::VRAM_GROUP);
    let values: Vec<f32> = vram.iter().map(|s| s.value).collect();
    assert_eq!(values, [500.0, 100.0, 50.0, 0.0, 350.0]);
    assert_eq!(values.iter().sum::<f32>(), 1000.0, "the stack is used VRAM");
    // A load band and a VRAM band of one app share a device.
    assert_eq!(g.groups[0].device, g.vram_groups[0].device);
    let game = snap
        .devices
        .find(&DeviceIdentity::MemGroup {
            key: "gpu:0000:01:00.0:comm:game".into(),
        })
        .expect("the band device is in the catalog");
    assert_eq!(&*game.persistent_key, "memgroup:gpu:0000:01:00.0:comm:game");
    assert_eq!(&*game.display_name, "game");
    // The memory chart keeps its own devices.
    assert!(
        snap.system
            .memory
            .groups
            .iter()
            .all(|b| !g.groups.iter().any(|gb| gb.device == b.device))
    );

    // The apps sum to more than the device load: drawn as is, with no "Other / driver" band
    // (leader decision 3), so the driver load band gets one gap. The editor has no row any
    // more, so its bands get one gap each.
    let editor = (g.groups[2].device, g.vram_groups[2].device);
    let driver = g.groups[4].device;
    let rows = vec![
        nvml_row(uuid, 1, Some(60), 300),
        nvml_row(uuid, 3, Some(40), 100),
    ];
    rig.run(vec![gpu_group_msg(
        gpu.clone(),
        50.0,
        1000,
        Some(rows),
        None,
    )])
    .expect("no invariant violation");
    let snap = rig.latest();
    let g = &snap.system.gpus[0].1;
    let (load_keys, _) = gpu_band_keys(&snap);
    assert_eq!(load_keys, ["comm:game", "comm:obs", "other"]);
    let values: Vec<f32> = gpu_band_values(&rig, &g.groups, MetricId::GPU_GROUP)
        .iter()
        .map(|s| s.value)
        .collect();
    assert_eq!(values, [60.0, 40.0, 0.0]);
    let gap = |rig: &Rig, device, metric| !rig.last_sample(SeriesId { device, metric }).is_valid();
    assert!(gap(&rig, driver, MetricId::GPU_GROUP));
    assert!(gap(&rig, editor.0, MetricId::GPU_GROUP));
    assert!(gap(&rig, editor.1, MetricId::VRAM_GROUP));
    // The VRAM stack keeps its "Other / driver" band: 1000 - 300 - 100.
    let vram: Vec<f32> = gpu_band_values(&rig, &g.vram_groups, MetricId::VRAM_GROUP)
        .iter()
        .map(|s| s.value)
        .collect();
    assert_eq!(vram, [300.0, 100.0, 0.0, 600.0]);

    // A sample without process rows soon after one with rows: device history gets rows with
    // every 10th sample only, so the bands are left alone. No gap, and both lists stay.
    let lists = (Arc::clone(&g.groups), Arc::clone(&g.vram_groups));
    rig.run(vec![gpu_group_msg(gpu.clone(), 50.0, 1000, None, None)])
        .expect("no invariant violation");
    let snap = rig.latest();
    let g = &snap.system.gpus[0].1;
    assert_eq!((&g.groups, &g.vram_groups), (&lists.0, &lists.1));
    for b in g.groups.iter() {
        assert!(!gap(&rig, b.device, MetricId::GPU_GROUP), "{}", b.key);
    }
    for b in g.vram_groups.iter() {
        assert!(!gap(&rig, b.device, MetricId::VRAM_GROUP), "{}", b.key);
    }

    // No rows for longer than the hold: every band gets a gap and both lists stay.
    let mut late = gpu_group_msg(gpu, 50.0, 1000, None, None);
    if let EngineMsg::Source(SourceUpdate::Gpu(s)) = &mut late {
        s.t_ns += 31 * SEC;
    }
    rig.run(vec![late]).expect("no invariant violation");
    let snap = rig.latest();
    let g = &snap.system.gpus[0].1;
    assert_eq!((&g.groups, &g.vram_groups), (&lists.0, &lists.1));
    for b in g.groups.iter() {
        assert!(gap(&rig, b.device, MetricId::GPU_GROUP), "{}", b.key);
    }
    for b in g.vram_groups.iter() {
        assert!(gap(&rig, b.device, MetricId::VRAM_GROUP), "{}", b.key);
    }
}

/// Device history alone: the GPU worker sends rows with every 10th 1 s sample. The 9 samples
/// between must not gap the app bands, or the VRAM by app history away from the GPU page is all
/// gaps (the CPU and memory bands get nothing between sweeps either).
#[test]
fn gpu_groups_hold_between_history_rows() {
    let uuid = [7; 16];
    let gpu = DeviceIdentity::Gpu {
        uuid,
        pci_bus_id: Arc::from("0000:01:00.0"),
    };
    let mut rig = Rig::new();
    rig.run(vec![
        gpu_info(uuid, true),
        mem_sweep(SEC, &[(1, "game", 1 << 20)]),
    ])
    .expect("no invariant violation");
    let t0 = now_boot_ns();
    let at = |mut msg: EngineMsg, t: TimeNs| {
        if let EngineMsg::Source(SourceUpdate::Gpu(s)) = &mut msg {
            s.t_ns = t;
        }
        msg
    };
    for second in 0..30u64 {
        let rows = (second % 10 == 0).then(|| vec![nvml_row(uuid, 1, Some(40), 300)]);
        let msg = gpu_group_msg(gpu.clone(), 50.0, 1000, rows, None);
        rig.run(vec![at(msg, t0 + second * SEC)])
            .expect("no invariant violation");
    }
    let snap = rig.latest();
    let g = &snap.system.gpus[0].1;
    let game = g
        .vram_groups
        .iter()
        .find(|b| &*b.key == "comm:game")
        .expect("game band");
    let samples: Vec<Sample> = snap
        .series
        .get(SeriesId {
            device: game.device,
            metric: MetricId::VRAM_GROUP,
        })
        .expect("series exists")
        .samples
        .to_vec();
    assert_eq!(samples.len(), 3, "one point per sample with rows");
    assert!(
        samples.iter().all(Sample::is_valid),
        "no gap between history rows"
    );
    assert!(samples.iter().all(|s| s.value == 300.0));
}

#[test]
fn gpu_groups_need_nvml_process_utilization() {
    let uuid = [8; 16];
    let gpu = DeviceIdentity::Gpu {
        uuid,
        pci_bus_id: Arc::from("0000:01:00.0"),
    };
    let mut rig = Rig::new();
    rig.run(vec![
        gpu_info(uuid, false),
        mem_sweep(SEC, &[(1, "game", 1 << 20)]),
        gpu_group_msg(
            gpu,
            30.0,
            1000,
            Some(vec![nvml_row(uuid, 1, None, 400)]),
            None,
        ),
    ])
    .expect("no invariant violation");
    let (load_keys, vram_keys) = gpu_band_keys(&rig.latest());
    assert!(load_keys.is_empty(), "no per-process load, no load bands");
    assert_eq!(vram_keys, ["comm:game", "other", "driver"]);
}

#[test]
fn gpu_groups_on_a_drm_card_by_pdev() {
    let card = DeviceIdentity::Gpu {
        uuid: [0; 16],
        pci_bus_id: Arc::from("0000:03:00.0"),
    };
    let row = |pdev: &str, pid: u32, busy: f32, vram: u64| {
        let mut r = DrmProcessVram::new(Arc::from(pdev), pid, vram);
        r.engines.push((Arc::from("gfx"), busy));
        r
    };
    let mut rig = Rig::new();
    rig.run(vec![
        mem_sweep(SEC, &[(1, "game", 1 << 20), (2, "obs", 1 << 20)]),
        gpu_group_msg(
            card,
            50.0,
            2000,
            None,
            Some(vec![
                row("0000:03:00.0", 1, 40.0, 1200),
                // On another card: left out of this card's bands.
                row("0000:00:02.0", 2, 90.0, 0),
            ]),
        ),
    ])
    .expect("no invariant violation");
    let snap = rig.latest();
    let (load_keys, vram_keys) = gpu_band_keys(&snap);
    assert_eq!(load_keys, ["comm:game", "other", "driver"]);
    assert_eq!(vram_keys, ["comm:game", "other", "driver"]);
    let g = &snap.system.gpus[0].1;
    let load: Vec<f32> = gpu_band_values(&rig, &g.groups, MetricId::GPU_GROUP)
        .iter()
        .map(|s| s.value)
        .collect();
    assert_eq!(load, [40.0, 0.0, 10.0]);
    let vram: Vec<f32> = gpu_band_values(&rig, &g.vram_groups, MetricId::VRAM_GROUP)
        .iter()
        .map(|s| s.value)
        .collect();
    assert_eq!(vram, [1200.0, 0.0, 800.0]);
}
