//! The reducer: the single owner of engine state and the only publisher (ADR-004, ADR-005).
//!
//! `run` receives one `EngineMsg`, drains up to `DRAIN_MAX` messages in total with `try_recv`,
//! applies them all, then publishes once. Every component is an `Arc` that is replaced only when
//! its content changed, so a CPU-only publish reuses every other `Arc` (ADR-003). The
//! `RecordSink` hook is `None` in P1 and P2 (ADR-012).
//!
//! Privacy: never log record contents from here. Debug logs carry counts only (ADR-015).

// Chain-edit lines added by later beads: apply (E09-007, 8q0.9); suspend (E09-008, 8q0.10).
pub mod app_detail;
pub mod apply;
pub mod devices;
pub mod fleet;
pub mod gpu_groups;
pub mod health;
pub mod mem_groups;
mod power;
pub mod process_series;
pub mod processes;
pub mod series;
pub mod suspend;
pub mod sys_table;
pub mod table;

use std::sync::Arc;

use arc_swap::ArcSwap;
use asupersync::Cx;
use asupersync::channel::{mpsc, watch};
use rustc_hash::{FxHashMap, FxHashSet};
use tl_model::actions::{ActionEvent, ActionId, ActionRequest};
use tl_model::command::SetupStep;
use tl_model::demand::Demand;
use tl_model::details::{
    AffinityInfo, DetailTab, DetailTarget, DetailsSnapshot, HandleSearchState, TabPayload,
    TargetDetail,
};
use tl_model::devices::DeviceCatalog;
use tl_model::gpu_proto::GpuApiVersions;
use tl_model::health::{HealthSnapshot, SourceId};
use tl_model::history::{HistoryView, RecordSink};
use tl_model::ids::ProcessKey;
use tl_model::process::ProcFlags;
use tl_model::remote_proto::{HostIdentity, HostSettings};
use tl_model::request::RequestEvent;
use tl_model::settings::EngineSettings;
use tl_model::snapshot::{
    ComponentHeader, ComponentMask, ConnectionsSnapshot, DeviceDetailsSnapshot, DeviceHistory,
    InventorySnapshot, ProcessSeriesSet, ProcessSnapshot, SeriesSet, ServicesSnapshot, Snapshot,
    StartupSnapshot, SystemSnapshot, WindowsSnapshot,
};
use tl_model::table::{ProcessTableView, SysTable, UnitRef};
use tl_model::time::{BootId, now_boot_ns};
use tl_model::validity::Validity;

use crate::client_session::{ClientSession, ClientSessions, background_demand};
use crate::desktop::{DesktopSession, DesktopSource};
use crate::remote_admin::RemoteAdmin;
use crate::source::WorkerControl;
use crate::update::{DeviceHistories, EngineMsg};
use crate::workers::history::HistorySink;
use crate::workers::metric_history::MetricSink;

pub use devices::InvariantViolation;

/// Messages applied at most per publish (ADR-004).
pub const DRAIN_MAX: usize = 256;

/// The published slot and the one-token wake channel (ADR-005).
pub struct Publisher {
    pub latest: Arc<ArcSwap<Snapshot>>,
    pub wake_tx: async_channel::Sender<()>,
    /// Set when the wake receiver is gone. `run` returns once it is set.
    pub stop_publishing: bool,
}

impl Publisher {
    /// Stores `next`, then sends one wake token. A full channel already holds a token, so that
    /// is fine. A closed channel sets `stop_publishing` (ADR-005).
    pub fn publish(&mut self, next: Snapshot) {
        self.latest.store(Arc::new(next));
        match self.wake_tx.try_send(()) {
            Ok(()) | Err(async_channel::TrySendError::Full(())) => {}
            Err(async_channel::TrySendError::Closed(())) => self.stop_publishing = true,
        }
    }
}

/// Helper session commands routed by `apply.rs` (R-148 item 1). The helper is not a supervised
/// source, so `forward()` does not fit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HelperCommand {
    Start,
    End,
    SetupStatus,
    RunSetup(SetupStep),
}

/// The current `Arc` of every shared snapshot component, header included. The process table
/// is per client session; so are the rows, query generation and counts of `connections`,
/// `services` and `startup`, which stay unused here (ADR-018). `history` and `device_history`
/// only hold the shared validity: each session shows its own answers.
pub struct Components {
    pub system: Arc<SystemSnapshot>,
    pub series: Arc<SeriesSet>,
    pub processes: Arc<ProcessSnapshot>,
    pub connections: Arc<ConnectionsSnapshot>,
    pub services: Arc<ServicesSnapshot>,
    pub startup: Arc<StartupSnapshot>,
    pub inventory: Arc<InventorySnapshot>,
    pub devices: Arc<DeviceCatalog>,
    pub health: Arc<HealthSnapshot>,
    pub windows: Arc<WindowsSnapshot>,
    pub details: Arc<DetailsSnapshot>,
    pub history: Arc<HistoryView>,
    /// R-154.
    pub process_series: Arc<ProcessSeriesSet>,
    /// R-139.
    pub device_details: Arc<DeviceDetailsSnapshot>,
    /// ADR-017.
    pub device_history: Arc<DeviceHistory>,
    /// The `MetricHistory` worker's answer for each wanted range (ADR-018).
    pub device_histories: DeviceHistories,
}

/// Where one client session's action reports (ADR-018). `id` is the engine-wide id that the
/// gate, `ActionFinished` and `ActionGate::finished` use. Events carry the request's own id, the
/// session's, and go to `events`; the action's one `RequestEvent` goes to `requests`, which is
/// `None` only where the session has no request channel (tests).
#[derive(Clone, Debug)]
pub struct ActionRoute {
    pub id: ActionId,
    pub events: async_channel::Sender<ActionEvent>,
    pub requests: Option<async_channel::Sender<RequestEvent>>,
}

/// Action admission (E11). The reducer holds `None` until E11-A1 installs one.
///
/// Every routed request gets exactly one `RequestEvent` on `ActionRoute::requests`: from the
/// gate when it refuses it, from the action task when it ends, or `Lost` when the gate is
/// dropped while the action runs (`Reducer::stopped`).
pub trait ActionGate: Send + 'static {
    fn submit(&mut self, cx: &Cx, req: ActionRequest, view: &AdmissionView<'_>);
    /// `submit` for one client session: `req.id` is the session's own id and `route` says where
    /// its events go. The default ignores `route`, so events go where `submit` sends them.
    fn submit_routed(
        &mut self,
        cx: &Cx,
        req: ActionRequest,
        view: &AdmissionView<'_>,
        route: ActionRoute,
    ) {
        let _ = route;
        self.submit(cx, req, view);
    }
    /// The source to refresh after the action, if any.
    fn finished(&mut self, id: ActionId) -> Option<SourceId>;
    /// The capabilities the gate's ops reported when it was built. The session copies them
    /// into the health snapshot once at start. The default is none.
    fn caps(&self) -> tl_model::health::EngineCaps {
        tl_model::health::EngineCaps::empty()
    }
}

/// What admission checks a request against (ADR-006, ADR-018).
pub struct AdmissionView<'a> {
    pub boot_id: BootId,
    pub live: &'a FxHashMap<ProcessKey, ProcFlags>,
    pub exited_within_linger: &'a FxHashSet<ProcessKey>,
    /// The request comes from a remote session (`ClientSession::is_remote`).
    pub remote: bool,
    /// Remote admin is on: the host setting `remote_admin` is on and polkit allows the helper
    /// (`RemoteAdmin::is_on`, ADR-018 Remote root actions). With it off, a remote session's
    /// root actions are refused with `RemoteAdminOff`.
    pub remote_admin: bool,
}

pub struct Reducer {
    fleet: fleet::Fleet,
    identity: Arc<HostIdentity>,
    pub epoch: u32,
    pub boot_id: BootId,
    pub sequence: u64,
    pub series: series::SeriesStore,
    pub devices: devices::Catalog,
    pub health: health::HealthState,
    pub processes: processes::ProcessState,
    /// Sleep and resume state (E09-008).
    pub suspend: suspend::SuspendState,
    /// The open client sessions with their table and system table queries (ADR-018).
    pub clients: ClientSessions,
    pub components: Components,
    /// Reducer-to-worker control (E08-004).
    pub control: watch::Sender<WorkerControl>,
    /// `None` in P1 and P2 (ADR-012).
    pub record_sink: Option<Box<dyn RecordSink>>,
    /// Takes `HistoryQuery` and `HistoryDelete` to the history worker (E30-A2). `None` when the
    /// session runs no history worker.
    pub history_cmd: Option<HistorySink>,
    /// Takes system samples and the device catalog to the `MetricHistory` worker (ADR-017).
    /// `None` when the session runs no such worker.
    pub metric_sink: Option<MetricSink>,
    /// `None` until E11-A1 installs one.
    pub action_gate: Option<Box<dyn ActionGate>>,
    /// The host's desktop session. KWin commands are queued with its bridge generation
    /// (`WorkerCommand::KWin`). The engine's `EngineConfig::desktop`, set by the session.
    pub desktop: DesktopSession,
    pub events_tx: async_channel::Sender<ActionEvent>,
    /// `None` until E29-020 (qfx.23) sets it (R-148 item 1).
    pub helper_tx: Option<mpsc::Sender<HelperCommand>>,
    /// The engine settings watch. `run` reads it once per publish; `None` uses
    /// `EngineSettings::default()`.
    pub settings_rx: Option<watch::Receiver<EngineSettings>>,
    /// The host settings with their revision, which every snapshot carries (ADR-018 Settings).
    /// `EngineHandle` stores them; the reducer only reads them at each publish.
    pub host_settings: Arc<ArcSwap<HostSettings>>,
    /// Whether remote admin is on. `EngineHandle` applies the setting and polkit's answer to
    /// it; the reducer reads it at admission (ADR-018). Off with no polkit call by default.
    pub remote_admin: RemoteAdmin,
    /// The local window's demand watch. `None` leaves PSS, details and the other demand-driven
    /// state as the updates set it, and sends no combined demand.
    pub demand_rx: Option<watch::Receiver<Demand>>,
    /// The combined demand of every client session plus the background demand (ADR-018), which
    /// the workers read. `run` sends it at each publish when it changed.
    pub demand_out: Option<watch::Sender<Demand>>,
    /// State only `apply` reads and writes (E09-007).
    pub apply_state: apply::ApplyState,
    /// The non-empty `Description` of every unit a `ServicesUpdate` reported, for the unit row
    /// names of the table (E09-025, PROC-009). Kept across updates.
    pub unit_names: FxHashMap<UnitRef, Arc<str>>,
    /// The non-empty `user` of every unit a `ServicesUpdate` reported, for the User column of
    /// unit rows. Kept across updates.
    pub unit_users: FxHashMap<UnitRef, Arc<str>>,
    /// Properties payloads, affinity masks and handle search state (E09-026).
    pub details: DetailsState,
    /// The last `GpuApiVersions`, merged into every later `Inventory` (E09-027).
    pub api_versions: Vec<GpuApiVersions>,
    dirty: ComponentMask,
    /// Header version of each header component at the last publish, in `HEADER_BITS` order.
    published: [u64; HEADER_BITS.len()],
}

/// The components that carry a `ComponentHeader` and that `build_snapshot` versions itself.
/// `SERIES` comes from `SeriesStore::publish`; `DEVICES` and `HEALTH` have their own `version`.
/// Each client session versions `SESSION_BITS` itself.
const HEADER_BITS: [ComponentMask; 7] = [
    ComponentMask::SYSTEM,
    ComponentMask::PROCESSES,
    ComponentMask::INVENTORY,
    ComponentMask::WINDOWS,
    ComponentMask::DETAILS,
    ComponentMask::PROCESS_SERIES,
    ComponentMask::DEVICE_DETAILS,
];

impl Reducer {
    /// Empty rings, header versions 0, every component `WarmingUp` except `windows`, which is
    /// `Unsupported` until the KWin worker publishes (ADR-003). `helper_tx` is `None`.
    pub fn new(
        epoch: u32,
        boot_id: BootId,
        control: watch::Sender<WorkerControl>,
        events_tx: async_channel::Sender<ActionEvent>,
    ) -> Self {
        Self::with_identity(
            epoch,
            Arc::new(fleet::host_identity(boot_id)),
            control,
            events_tx,
        )
    }

    pub(crate) fn with_identity(
        epoch: u32,
        identity: Arc<HostIdentity>,
        control: watch::Sender<WorkerControl>,
        events_tx: async_channel::Sender<ActionEvent>,
    ) -> Self {
        let boot_id = identity.boot_id;
        let empty = Snapshot::empty(boot_id, epoch);
        let windows = WindowsSnapshot {
            header: ComponentHeader {
                validity: Validity::Unsupported,
                ..empty.windows.header
            },
            ..(*empty.windows).clone()
        };
        Reducer {
            fleet: fleet::Fleet::default(),
            identity,
            epoch,
            boot_id,
            sequence: 0,
            series: series::SeriesStore::new(),
            devices: devices::Catalog::new(),
            health: health::HealthState::new(),
            processes: processes::ProcessState::new(),
            suspend: suspend::SuspendState::default(),
            clients: ClientSessions::new(&empty),
            components: Components {
                system: empty.system,
                series: empty.series,
                processes: empty.processes,
                connections: empty.connections,
                services: empty.services,
                startup: empty.startup,
                inventory: empty.inventory,
                devices: empty.devices,
                health: empty.health,
                windows: Arc::new(windows),
                details: empty.details,
                history: empty.history,
                process_series: empty.process_series,
                device_details: empty.device_details,
                device_history: empty.device_history,
                device_histories: Arc::from([]),
            },
            control,
            record_sink: None,
            history_cmd: None,
            metric_sink: None,
            action_gate: None,
            desktop: DesktopSession::new(DesktopSource::Process),
            events_tx,
            helper_tx: None,
            settings_rx: None,
            host_settings: Arc::default(),
            remote_admin: RemoteAdmin::default(),
            demand_rx: None,
            demand_out: None,
            apply_state: apply::ApplyState::default(),
            unit_names: FxHashMap::default(),
            unit_users: FxHashMap::default(),
            details: DetailsState::default(),
            api_versions: Vec::new(),
            dirty: ComponentMask::NONE,
            published: [0; HEADER_BITS.len()],
        }
    }

    /// The reducer stops: it restarts or the engine shuts down (ADR-004, ADR-018). Every active
    /// request of every session ends as `Lost`: dropping the action gate aborts each action
    /// still in flight and ends it, and `ClientSessions::reducer_stopped` ends the scans,
    /// handle searches and ejects. `engine_session` calls it after every reducer run.
    pub fn stopped(&mut self) {
        drop(self.action_gate.take());
        let progress = Arc::clone(&self.control.borrow().progress);
        self.clients.reducer_stopped(&progress);
    }

    /// The loop: receive one message (or wake on a change of the local demand), drain until
    /// `DRAIN_MAX` messages in total, apply, publish once. Returns `Ok(())` when the channel closes, the task is cancelled or the wake
    /// receiver is gone. Returns `Err` on an invariant violation (the session restarts).
    pub async fn run(
        &mut self,
        cx: &Cx,
        rx: &mut mpsc::Receiver<EngineMsg>,
        publisher: &mut Publisher,
    ) -> Result<(), InvariantViolation> {
        while !publisher.stop_publishing {
            let Ok(first) = self.next_msg(cx, rx).await else {
                return Ok(());
            };
            let settings = self
                .settings_rx
                .as_ref()
                .map_or_else(EngineSettings::default, watch::Receiver::borrow_and_clone);
            let mut applied = 0;
            if let Some(first) = first {
                self.apply(cx, first, &settings)?;
                applied = 1;
            }
            while applied < DRAIN_MAX {
                let Ok(msg) = rx.try_recv() else {
                    break;
                };
                self.apply(cx, msg, &settings)?;
                applied += 1;
            }
            // Every pass, so a dropped port closes its session even when its wake message did
            // not fit in the queue (ADR-018).
            self.clients.sync_ports();
            if let Some(local) = self
                .demand_rx
                .as_mut()
                .map(watch::Receiver::borrow_and_update_clone)
            {
                let demand = self.clients.combined(&local, &background_demand(&settings));
                self.clients.set_local_demand(local);
                self.apply_demand(&demand, &settings);
                if let Some(tx) = self.demand_out.as_ref()
                    && *tx.borrow() != demand
                {
                    // An error means every worker is gone; the session is ending.
                    let _ = tx.send(demand);
                }
            }
            if let Some(sink) = self.metric_sink.as_mut() {
                sink.set_ranges(&self.clients.device_history_ranges());
            }
            // After the demands are read, so a session shown again gets its current table.
            self.rebuild_stale_tables(&settings);
            tracing::debug!(target: "tasklens::engine", applied, "reducer publish");
            // No await between the store and the wake (ADR-005).
            let mut next = self.build_snapshot();
            self.fleet.publish(
                &mut next,
                self.clients.iter().any(|s| s.demand.fleet.is_some()),
                &self.identity,
            );
            if let Some(sink) = self.metric_sink.as_mut() {
                sink.on_snapshot(&next);
            }
            self.clients.publish(&next);
            // After the publish, which closes the sessions whose link is gone (ADR-018).
            if let Some(sink) = self.history_cmd.as_mut() {
                sink.set_sessions(self.clients.iter().map(ClientSession::id));
            }
            let local = self.clients.local();
            if local.unchanged_fleet(&next, &publisher.latest) {
                publisher.stop_publishing = publisher.wake_tx.is_closed();
                continue;
            }
            if local.demand.fleet.is_some() {
                next = local.snapshot(next);
            } else {
                next.fleet = None;
            }
            publisher.publish(next);
        }
        Ok(())
    }

    /// The next message, or `None` when the local window's demand changed first: the workers
    /// then get the new combined demand at once, not at the next message (ADR-018). Both waits
    /// are cancel-safe. Once the demand watch is closed, only messages wake the loop.
    async fn next_msg(
        &mut self,
        cx: &Cx,
        rx: &mut mpsc::Receiver<EngineMsg>,
    ) -> Result<Option<EngineMsg>, mpsc::RecvError> {
        let Some(local) = self.demand_rx.as_mut() else {
            return rx.recv(cx).await.map(Some);
        };
        let msg = async { rx.recv(cx).await.map(Some) };
        let changed = async {
            match local.changed(cx).await {
                Ok(()) => Ok(None),
                Err(_) => std::future::pending().await,
            }
        };
        futures_lite::future::or(msg, changed).await
    }

    /// The combined demand now (ADR-018): the local window's current demand, every other client
    /// session's and the background demand of `settings`. `None` without a demand watch.
    pub fn demand(&self, settings: &EngineSettings) -> Option<Demand> {
        let local = self.demand_rx.as_ref()?.borrow_and_clone();
        Some(self.clients.combined(&local, &background_demand(settings)))
    }

    /// Installs or removes the record sink: E30's recording switch. `None` stops every sink call
    /// from the next applied message on (ADR-012).
    pub fn set_record_sink(&mut self, sink: Option<Box<dyn RecordSink>>) {
        self.record_sink = sink;
    }

    /// Marks a component as changed for the next publish. Called by apply.
    pub fn mark(&mut self, bit: ComponentMask) {
        self.dirty |= bit;
    }

    /// `sequence += 1`. Dirty components get a new version; every other component reuses its
    /// `Arc`. A dirty header component whose `Arc` was not replaced with a higher version gets
    /// `version` one above the last published one; its observed times are the ones apply set.
    /// Returns the local session's snapshot; `ClientSessions::publish` makes the others.
    fn build_snapshot(&mut self) -> Snapshot {
        let mut dirty = std::mem::replace(&mut self.dirty, ComponentMask::NONE);
        self.sequence += 1;

        if let Some(mut next) = self.details.publish() {
            // The header keeps the validity `apply` set; `bump` below sets the version.
            Arc::make_mut(&mut next).header = self.components.details.header;
            self.components.details = next;
            dirty |= ComponentMask::DETAILS;
        }

        if dirty.contains(ComponentMask::SERIES) {
            self.components.series = self.series.publish();
        }
        if dirty.contains(ComponentMask::DEVICES)
            && let Some(next) = self.devices.publish()
        {
            if let Some(sink) = self.record_sink.as_deref_mut() {
                sink.on_device_catalog(&next);
            }
            if let Some(sink) = self.metric_sink.as_mut() {
                sink.on_device_catalog(&next);
            }
            self.components.devices = next;
        }
        if dirty.contains(ComponentMask::HEALTH)
            && let Some(next) = self.health.publish()
        {
            self.components.health = next;
        }

        let c = &mut self.components;
        for (i, bit) in HEADER_BITS.into_iter().enumerate() {
            if !dirty.contains(bit) {
                continue;
            }
            let p = self.published[i];
            self.published[i] = match bit {
                ComponentMask::SYSTEM => bump(&mut c.system, p),
                ComponentMask::PROCESSES => bump(&mut c.processes, p),
                ComponentMask::INVENTORY => bump(&mut c.inventory, p),
                ComponentMask::WINDOWS => bump(&mut c.windows, p),
                ComponentMask::DETAILS => bump(&mut c.details, p),
                ComponentMask::PROCESS_SERIES => bump(&mut c.process_series, p),
                _ => bump(&mut c.device_details, p),
            };
        }
        for session in self.clients.iter_mut() {
            session.prepare(dirty, c);
        }

        let local = self.clients.local();
        Snapshot {
            sequence: self.sequence,
            epoch: self.epoch,
            boot_id: self.boot_id,
            published_ns: now_boot_ns(),
            system: Arc::clone(&c.system),
            series: Arc::clone(&c.series),
            processes: Arc::clone(&c.processes),
            table: Arc::clone(local.table()),
            connections: Arc::clone(local.connections()),
            services: Arc::clone(local.services()),
            startup: Arc::clone(local.startup()),
            inventory: Arc::clone(&c.inventory),
            devices: Arc::clone(&c.devices),
            health: Arc::clone(&c.health),
            windows: Arc::clone(&c.windows),
            details: Arc::clone(local.details()),
            history: Arc::clone(local.history()),
            process_series: Arc::clone(&c.process_series),
            device_details: Arc::clone(local.device_details()),
            device_history: Arc::clone(local.device_history()),
            host_settings: self.host_settings.load_full(),
            fleet: None,
        }
    }
}

/// The reducer side of `Snapshot.details` (E09-026, ADR-003). Each tab payload is an `Arc` that
/// only `apply_tab` replaces, so an unchanged tab is pointer-equal across publishes.
#[derive(Default)]
pub struct DetailsState {
    targets: FxHashMap<DetailTarget, TargetDetail>,
    affinity: FxHashMap<ProcessKey, AffinityInfo>,
    handle_search: Option<Arc<HandleSearchState>>,
    dirty: bool,
}

impl DetailsState {
    /// Replaces the `Arc` of one tab and bumps that tab's version.
    pub fn apply_tab(
        &mut self,
        target: DetailTarget,
        tab: DetailTab,
        payload: Arc<TabPayload>,
        validity: Validity,
    ) {
        let slot = &mut self.targets.entry(target).or_default().tabs[tab.index()];
        slot.payload = Some(payload);
        slot.version += 1;
        slot.validity = validity;
        self.dirty = true;
    }

    pub fn apply_affinity(&mut self, entries: Vec<(ProcessKey, AffinityInfo)>) {
        if entries.is_empty() {
            return;
        }
        self.affinity.extend(entries);
        self.dirty = true;
    }

    pub fn apply_handle_search(&mut self, state: Arc<HandleSearchState>) {
        self.handle_search = Some(state);
        self.dirty = true;
    }

    /// Removes the handle search state once the search has ended and the UI no longer shows it.
    pub fn clear_handle_search(&mut self) {
        if self.handle_search.take().is_some() {
            self.dirty = true;
        }
    }

    /// Drops the targets not in `demand.details` and the affinity keys not in
    /// `demand.affinity_targets`, so a closed window frees its payloads.
    pub fn retain(&mut self, demand: &Demand) {
        let targets = self.targets.len();
        let affinity = self.affinity.len();
        self.targets
            .retain(|target, _| demand.details.iter().any(|d| d.target == *target));
        self.affinity
            .retain(|key, _| demand.affinity_targets.contains(key));
        if self.targets.len() != targets || self.affinity.len() != affinity {
            self.dirty = true;
        }
    }

    /// The next component when something changed since the last publish, else `None`. The
    /// header is the default; the reducer sets it.
    pub fn publish(&mut self) -> Option<Arc<DetailsSnapshot>> {
        if !std::mem::take(&mut self.dirty) {
            return None;
        }
        Some(Arc::new(DetailsSnapshot {
            header: ComponentHeader::default(),
            targets: self
                .targets
                .iter()
                .map(|(target, detail)| (*target, Arc::new(detail.clone())))
                .collect(),
            affinity: self.affinity.iter().map(|(k, v)| (*k, *v)).collect(),
            handle_search: self.handle_search.clone(),
        }))
    }
}

/// The `sys_queries` slot of `table`.
pub fn sys_table_index(table: SysTable) -> usize {
    match table {
        SysTable::Services => 0,
        SysTable::Startup => 1,
        SysTable::Connections => 2,
    }
}

/// A snapshot component with a `ComponentHeader`.
pub(crate) trait Headed: Clone {
    fn header(&self) -> &ComponentHeader;
    fn header_mut(&mut self) -> &mut ComponentHeader;
}

macro_rules! headed {
    ($($t:ty),* $(,)?) => {$(
        impl Headed for $t {
            fn header(&self) -> &ComponentHeader {
                &self.header
            }
            fn header_mut(&mut self) -> &mut ComponentHeader {
                &mut self.header
            }
        }
    )*};
}

headed!(
    SystemSnapshot,
    ProcessSnapshot,
    ProcessTableView,
    ConnectionsSnapshot,
    ServicesSnapshot,
    StartupSnapshot,
    InventorySnapshot,
    WindowsSnapshot,
    DetailsSnapshot,
    HistoryView,
    ProcessSeriesSet,
    DeviceDetailsSnapshot,
    DeviceHistory,
);

/// Makes the header version of `component` at least `published + 1` and returns it. Apply
/// replaces a changed component with a fresh `Arc`, which is not shared, so `make_mut` does not
/// copy it.
pub(crate) fn bump<T: Headed>(component: &mut Arc<T>, published: u64) -> u64 {
    let version = component.header().version;
    if version > published {
        return version;
    }
    let next = published + 1;
    Arc::make_mut(component).header_mut().version = next;
    next
}
