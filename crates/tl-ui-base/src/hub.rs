//! `SnapshotHub`: receives engine snapshots, works out which components changed and tells the
//! subscribed views (ADR-005 "UI receiver"). It also detects when the compositor has parked the
//! main window and reports it as hidden (ADR-010 "Hidden state", ADR-008 "Hidden detection").

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::{AsyncApp, Context, Entity, EventEmitter, Global, WeakEntity};
use rustc_hash::FxHashSet;
use smallvec::SmallVec;
use tl_model::client::EngineClient;
use tl_model::ids::{DeviceIdx, SeriesId};
use tl_model::snapshot::Snapshot;
use tl_model::system::SensorKind;
use tl_model::time::{TimeNs, now_boot_ns};
use tl_model::validity::Validity;

pub use tl_model::snapshot::ComponentMask;

mod units;
pub use units::{UnitCoverage, UnitsExpired};

/// Calls `window.refresh()` every 1 s while hidden. Stays false until phase 0 settles U-3 (does
/// KWin cause a render when a minimized window is restored). A separate bead flips it if not.
pub const REFRESH_WHILE_HIDDEN: bool = false;

/// Period of the hidden-state check.
const HIDDEN_CHECK_PERIOD: Duration = Duration::from_millis(500);
/// A change pending longer than this without a render means the window is hidden.
const HIDDEN_AFTER: Duration = Duration::from_millis(1000);

/// The window a remote host's clock offset is the highest sample of, in this PC's ns. The
/// estimate is the highest sample of the last 5 to 10 s, so a late snapshot does not pull it
/// down, while a true step down (this PC resumed from suspend, a host clock that runs slow)
/// is taken within 10 s.
const OFFSET_WINDOW_NS: TimeNs = 5_000_000_000;

/// The offset slot before a remote host's first published snapshot: read as 0.
const OFFSET_UNKNOWN: i64 = i64::MIN;

/// One host's CLOCK_BOOTTIME as this window reads it (tasklens-q4x76.35). Every sample and
/// snapshot time is on the clock of the host that made it (ADR-003), so every UI read of "now"
/// that is compared with snapshot times goes through the host's clock, never through
/// `now_boot_ns()` directly.
///
/// For the local host it is this PC's CLOCK_BOOTTIME. For a remote host it is this PC's clock
/// plus an offset learned from the snapshots: `published_ns` minus this PC's clock at install.
/// The transport delay makes each sample a little low, so the estimate is the highest sample
/// of the last 5 to 10 s ([`OFFSET_WINDOW_NS`]). A new connection or a new boot of the host
/// starts the estimate over. Cheap to clone: clones share the offset.
#[derive(Clone, Debug, Default)]
pub struct HostClock {
    /// The offset estimate; `None` for the local host.
    remote: Option<Arc<RemoteOffset>>,
}

/// A remote host's offset, shared by every clone of its [`HostClock`].
#[derive(Debug)]
struct RemoteOffset {
    /// The offset in ns, host minus this PC, read at paint without a lock.
    offset: AtomicI64,
    /// The windowed maximum the offset comes from. Only `SnapshotHub::install` writes it.
    window: Mutex<OffsetWindow>,
    /// Added to this PC's clock reading. 0 except in tests, which use it to stand in for a PC
    /// up hours longer than the test machine.
    local_shift_ns: AtomicI64,
}

/// The highest offset sample in two back-to-back buckets of [`OFFSET_WINDOW_NS`] each.
#[derive(Clone, Copy, Debug, Default)]
struct OffsetWindow {
    /// No sample since the last reset.
    empty: bool,
    /// This PC's clock when the current bucket started.
    start_ns: TimeNs,
    /// The highest sample in the current bucket.
    current: i64,
    /// The highest sample in the bucket before, if it ended less than one window ago.
    previous: Option<i64>,
}

impl OffsetWindow {
    /// Takes `sample` at this PC's time `local_ns` and returns the new estimate.
    fn push(&mut self, sample: i64, local_ns: TimeNs, reset: bool) -> i64 {
        let age = local_ns.saturating_sub(self.start_ns);
        if reset || self.empty || age >= 2 * OFFSET_WINDOW_NS {
            *self = Self {
                empty: false,
                start_ns: local_ns,
                current: sample,
                previous: None,
            };
        } else if age >= OFFSET_WINDOW_NS {
            self.previous = Some(self.current);
            self.current = sample;
            self.start_ns = local_ns;
        } else {
            self.current = self.current.max(sample);
        }
        self.previous.map_or(self.current, |p| p.max(self.current))
    }
}

impl HostClock {
    /// The local host: this PC's CLOCK_BOOTTIME.
    pub fn local() -> Self {
        Self { remote: None }
    }

    /// A remote host whose offset is learned from its snapshots. Reads this PC's clock until
    /// the first published snapshot.
    pub fn remote() -> Self {
        Self::remote_shifted(0)
    }

    /// A remote host's clock that reads this PC's clock as `local_shift_ns` later than it is.
    /// Tests use it to put a host hours behind this PC whatever the test machine's uptime.
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub fn remote_with_local_shift(local_shift_ns: i64) -> Self {
        Self::remote_shifted(local_shift_ns)
    }

    /// Moves this PC's clock, as this remote clock reads it, `ns` later. Tests use it to stand
    /// in for a suspend of this PC, during which CLOCK_BOOTTIME runs on and the executor's does not.
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub fn shift_local(&self, ns: i64) {
        if let Some(r) = &self.remote {
            r.local_shift_ns.fetch_add(ns, Ordering::Relaxed);
        }
    }

    fn remote_shifted(local_shift_ns: i64) -> Self {
        Self {
            remote: Some(Arc::new(RemoteOffset {
                offset: AtomicI64::new(OFFSET_UNKNOWN),
                window: Mutex::new(OffsetWindow {
                    empty: true,
                    ..OffsetWindow::default()
                }),
                local_shift_ns: AtomicI64::new(local_shift_ns),
            })),
        }
    }

    /// True for a remote host's clock.
    pub fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    /// This PC's CLOCK_BOOTTIME now, as this clock reads it. Pass it to [`HostClock::now_at`]
    /// to get the host's time; a view that moves its own anchor with the executor clock keeps
    /// this anchor, so later offset changes still apply.
    pub fn local_now_ns(&self) -> TimeNs {
        let shift = self
            .remote
            .as_ref()
            .map_or(0, |r| r.local_shift_ns.load(Ordering::Relaxed));
        now_boot_ns().saturating_add_signed(shift)
    }

    /// The host's CLOCK_BOOTTIME now.
    pub fn now_ns(&self) -> TimeNs {
        self.now_at(self.local_now_ns())
    }

    /// The host's CLOCK_BOOTTIME when this PC's clock, as [`HostClock::local_now_ns`] reads it,
    /// is `local_ns`.
    pub fn now_at(&self, local_ns: TimeNs) -> TimeNs {
        local_ns.saturating_add_signed(self.offset_ns())
    }

    /// The offset in ns, host minus this PC: 0 for the local host and before the first sample.
    pub fn offset_ns(&self) -> i64 {
        match &self.remote {
            Some(r) => match r.offset.load(Ordering::Relaxed) {
                OFFSET_UNKNOWN => 0,
                offset => offset,
            },
            None => 0,
        }
    }

    /// Learns from `snap` installed now. `reset` starts the estimate over.
    fn observe(&self, snap: &Snapshot, reset: bool) {
        self.observe_at(snap.published_ns, self.local_now_ns(), reset);
    }

    /// Learns from a snapshot published at the host time `published_ns` and installed when
    /// this PC's clock read `local_ns`. `reset` (a new connection or a new host boot) drops the
    /// old estimate. Does nothing for the local host or for a snapshot never published
    /// (`published_ns` 0).
    pub fn observe_at(&self, published_ns: TimeNs, local_ns: TimeNs, reset: bool) {
        let Some(r) = &self.remote else {
            return;
        };
        if published_ns == 0 {
            return;
        }
        let sample = (i128::from(published_ns) - i128::from(local_ns))
            .clamp(i128::from(OFFSET_UNKNOWN + 1), i128::from(i64::MAX))
            as i64;
        let mut window = r
            .window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = window.push(sample, local_ns, reset);
        r.offset.store(next, Ordering::Relaxed);
    }
}

/// Emitted after a newer snapshot is installed and at least one component changed.
#[derive(Clone, Debug)]
pub struct SnapshotChanged {
    pub mask: ComponentMask,
    /// Series ids that are new or whose `SeriesView.version` changed, in `SeriesId` order.
    pub changed_series: SmallVec<[SeriesId; 64]>,
}

/// Emitted when the hidden state flips.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HiddenChanged {
    pub hidden: bool,
}

/// Emitted when the host's link goes stale or live again (ADR-018 Implementation contracts
/// "Reconnect"). Stale: the client's generation is newer than the installed snapshot's, so the
/// session that snapshot came from has ended and the first complete frame of the next one has
/// not been installed yet. Live again: that frame is installed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LinkChanged {
    pub live: bool,
}

/// Chips report -128 °C or exactly 0 °C for a pin with nothing connected.
pub fn is_dead_reading(celsius: f32) -> bool {
    celsius <= -128.0 || celsius == 0.0
}

/// Adds every temperature sensor with a valid, real reading in `snap` to `live`.
fn note_live_sensors(live: &mut FxHashSet<DeviceIdx>, snap: &Snapshot) {
    for (idx, r) in snap.system.sensors.iter() {
        if r.kind == SensorKind::Temperature
            && r.value.validity == Validity::Valid
            && !is_dead_reading(r.value.value)
        {
            live.insert(*idx);
        }
    }
}

/// The one entity per app that holds the installed snapshot. Holds exactly one `Arc<Snapshot>`.
pub struct SnapshotHub {
    client: Arc<dyn EngineClient>,
    current: Arc<Snapshot>,
    unit_expiry: Option<units::Expiry>,
    unit_filters: Arc<[(Arc<str>, Arc<str>)]>,
    /// `EngineClient::generation` of `current`.
    generation: u64,
    /// Set when a `SnapshotChanged` is emitted and no render has been noted since.
    pending_notify_since: Option<Instant>,
    last_render: Option<Instant>,
    hidden: bool,
    /// U-3 fallback switch, from `REFRESH_WHILE_HIDDEN`.
    refresh_while_hidden: bool,
    /// Temperature sensors that have read a real value (not -128 °C or 0 °C) in any installed
    /// snapshot since the app started. Pages use it to keep a sensor whose history has expired.
    live_sensors: FxHashSet<DeviceIdx>,
    /// The link state last reported with `LinkChanged`.
    live: bool,
    /// The host's boot clock, learned from `published_ns` for a remote host.
    clock: HostClock,
}

impl EventEmitter<SnapshotChanged> for SnapshotHub {}
impl EventEmitter<HiddenChanged> for SnapshotHub {}
impl EventEmitter<LinkChanged> for SnapshotHub {}

/// A failed retry can change the reason without changing the generation.
pub(crate) struct LinkCheck;
impl EventEmitter<LinkCheck> for SnapshotHub {}

impl SnapshotHub {
    /// Installs `client.latest()` and spawns the receive task and the 500 ms timer that checks
    /// the hidden state and the link.
    pub fn new(client: Arc<dyn EngineClient>, cx: &mut Context<Self>) -> Self {
        Self::with_clock(client, HostClock::local(), cx)
    }

    fn with_clock(client: Arc<dyn EngineClient>, clock: HostClock, cx: &mut Context<Self>) -> Self {
        let wake = client.wake();
        let receiver = Arc::clone(&client);
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            while wake.recv().await.is_ok() {
                // Load after receive (ADR-005). One load gives the snapshot with its own
                // generation, so old data is never installed under a new generation.
                let (generation, snap) = receiver.latest_with_generation();
                if this
                    .update(cx, |hub, cx| hub.install(generation, snap, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut tick: u32 = 0;
            loop {
                cx.background_executor().timer(HIDDEN_CHECK_PERIOD).await;
                tick = tick.wrapping_add(1);
                if this
                    .update(cx, |hub, cx| {
                        // A lost connection sends no wake, so the link is checked here.
                        hub.check_link(cx);
                        cx.emit(LinkCheck);
                        hub.check_hidden(tick, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        let (generation, current) = client.latest_with_generation();
        let mut live_sensors = FxHashSet::default();
        note_live_sensors(&mut live_sensors, &current);
        let live = client.generation() <= generation;
        clock.observe(&current, true);
        let mut hub = Self {
            current: current.clone(),
            unit_expiry: None,
            unit_filters: tl_model::fleet::FleetDemand::default().workload_units,
            generation,
            live,
            client,
            pending_notify_since: None,
            last_render: None,
            hidden: false,
            refresh_while_hidden: REFRESH_WHILE_HIDDEN,
            live_sensors,
            clock,
        };
        hub.schedule_units(&current, true, 0, cx);
        hub
    }

    /// A hub for a remote host: like [`SnapshotHub::new`], but its clock is the host's, learned
    /// from the snapshots' `published_ns` ([`HostClock`]).
    pub fn new_remote(client: Arc<dyn EngineClient>, cx: &mut Context<Self>) -> Self {
        Self::with_clock(client, HostClock::remote(), cx)
    }

    /// A remote host's hub on `clock`, for tests that need this PC's clock read as shifted
    /// ([`HostClock::remote_with_local_shift`]).
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub fn new_remote_with_clock(
        client: Arc<dyn EngineClient>,
        clock: HostClock,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_clock(client, clock, cx)
    }

    /// The host's boot clock. Every read of "now" that is compared with this hub's snapshot
    /// times uses it.
    pub fn clock(&self) -> &HostClock {
        &self.clock
    }

    /// The host's CLOCK_BOOTTIME now.
    pub fn now_ns(&self) -> TimeNs {
        self.clock.now_ns()
    }

    /// The installed snapshot. Callers must not keep it beyond one render (ADR-005 retention).
    pub fn current(&self) -> &Arc<Snapshot> {
        &self.current
    }

    /// Temperature sensors that have had a real reading since the app started.
    pub fn live_sensors(&self) -> &FxHashSet<DeviceIdx> {
        &self.live_sensors
    }

    /// Installs `snap` if it is newer by `(generation, sequence)`, then emits `SnapshotChanged`
    /// when any component version differs from the installed snapshot. A higher `generation` (a
    /// reconnect, another engine instance or a switch to another engine, ADR-018) starts the
    /// sequence over: `snap` is installed whatever its sequence, and every component and every
    /// series counts as changed, since versions from two generations cannot be compared. A
    /// snapshot from a lower generation is never installed. Never notifies views.
    pub fn install(&mut self, generation: u64, snap: Arc<Snapshot>, cx: &mut Context<Self>) {
        let new_generation = generation > self.generation;
        if generation < self.generation
            || (!new_generation && snap.sequence <= self.current.sequence)
        {
            return;
        }
        let reset_clock = new_generation || snap.boot_id != self.current.boot_id;
        // A late frame after a long gap can replace the remote offset estimate.
        // Keep the previous estimate for this frame if the clock is still the same.
        let prior_now = if !reset_clock && self.current.published_ns != 0 && snap.fleet.is_some() {
            self.now_ns()
        } else {
            0
        };
        self.clock.observe(&snap, reset_clock);
        note_live_sensors(&mut self.live_sensors, &snap);
        let mut changed_series = SmallVec::new();
        let mask = if new_generation {
            self.generation = generation;
            let blank = Snapshot::empty(snap.boot_id, snap.epoch);
            snap.changed_since(&blank, &mut changed_series) | ComponentMask::ALL
        } else {
            snap.changed_since(&self.current, &mut changed_series)
        };
        self.schedule_units(&snap, reset_clock, prior_now, cx);
        self.current = snap;
        if new_generation {
            self.check_link(cx);
        }
        if mask == ComponentMask::NONE {
            return;
        }
        if self.pending_notify_since.is_none() {
            self.pending_notify_since = Some(cx.background_executor().now());
        }
        cx.emit(SnapshotChanged {
            mask,
            changed_series,
        });
    }

    /// Called by `MainWindow::render`. Clears the pending change and makes the hub visible.
    pub fn note_render(&mut self, cx: &mut Context<Self>) {
        self.pending_notify_since = None;
        self.last_render = Some(cx.background_executor().now());
        if self.hidden {
            self.hidden = false;
            cx.emit(HiddenChanged { hidden: false });
        }
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden
    }

    /// When `note_render` was last called.
    pub fn last_render(&self) -> Option<Instant> {
        self.last_render
    }

    pub fn client(&self) -> &Arc<dyn EngineClient> {
        &self.client
    }

    /// `EngineClient::generation` of the installed snapshot.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The installed snapshot belongs to the client's current session: its generation is not
    /// older than `EngineClient::generation`. Read now, not at the last check, so an action is
    /// never sent from a snapshot whose session has ended (ADR-018 Reconnect).
    pub fn session_current(&self) -> bool {
        self.client.generation() <= self.generation
    }

    /// The link state last reported with `LinkChanged`. False from the 500 ms check after the
    /// session ended until the first snapshot of the next session is installed. Pages show
    /// their last data dimmed and actions are off while it is false.
    pub fn is_live(&self) -> bool {
        self.live
    }

    /// No snapshot from an engine session was ever installed: the host has not connected yet.
    pub fn never_connected(&self) -> bool {
        self.generation == 0 && self.current.sequence == 0
    }

    /// Emits `LinkChanged` when the link state differs from the one last reported.
    fn check_link(&mut self, cx: &mut Context<Self>) {
        let live = self.session_current();
        if live != self.live {
            self.live = live;
            cx.emit(LinkChanged { live });
        }
    }

    /// One timer tick. Goes hidden when a change has waited more than 1000 ms for a render.
    fn check_hidden(&mut self, tick: u32, cx: &mut Context<Self>) {
        if self.hidden {
            // Every second tick is 1 s.
            if self.refresh_while_hidden && tick.is_multiple_of(2) {
                cx.refresh_windows();
            }
            return;
        }
        let now = cx.background_executor().now();
        if let Some(since) = self.pending_notify_since
            && now.saturating_duration_since(since) > HIDDEN_AFTER
        {
            self.hidden = true;
            cx.emit(HiddenChanged { hidden: true });
        }
    }
}

/// The local host's hub, set once by `TasklensUi::init`. Read only through
/// [`crate::host::HostContext`].
pub struct GlobalHub(pub Entity<SnapshotHub>);

impl Global for GlobalHub {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use gpui_kit::{AppContext, TestAppContext};
    use tl_ui_testkit::fake_engine::{FakeEngine, empty_snapshot};

    #[test]
    fn refresh_while_hidden_starts_off() {
        const { assert!(!REFRESH_WHILE_HIDDEN) };
    }

    #[gpui_kit::test]
    fn pending_since_keeps_first_change(cx: &mut TestAppContext) {
        let engine = FakeEngine::new();
        let client: Arc<dyn EngineClient> = engine.clone();
        let hub = cx.new(|cx| SnapshotHub::new(client, cx));
        engine.publish_with(|s| Arc::make_mut(&mut s.system).header.version += 1);
        cx.run_until_parked();
        let first = hub.read_with(cx, |hub, _| hub.pending_notify_since);
        assert!(first.is_some());

        cx.executor().advance_clock(Duration::from_millis(300));
        engine.publish_with(|s| Arc::make_mut(&mut s.system).header.version += 1);
        cx.run_until_parked();
        hub.read_with(cx, |hub, _| {
            assert_eq!(hub.current().sequence, 2);
            assert_eq!(hub.pending_notify_since, first);
        });

        hub.update(cx, |hub, cx| hub.note_render(cx));
        hub.read_with(cx, |hub, _| {
            assert_eq!(hub.pending_notify_since, None);
            assert!(hub.last_render().is_some());
        });
    }

    /// Counts `SnapshotChanged` events and keeps the last mask.
    fn watch(hub: &Entity<SnapshotHub>, cx: &mut TestAppContext) -> Arc<Mutex<Vec<ComponentMask>>> {
        let masks = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&masks);
        cx.update(|cx| {
            cx.subscribe(hub, move |_, ev: &SnapshotChanged, _| {
                seen.lock().unwrap().push(ev.mask);
            })
            .detach();
        });
        masks
    }

    #[gpui_kit::test]
    fn engine_restart_shows_fresh_data(cx: &mut TestAppContext) {
        let engine = FakeEngine::new();
        let client: Arc<dyn EngineClient> = engine.clone();
        let hub = cx.new(|cx| SnapshotHub::new(client, cx));
        let masks = watch(&hub, cx);
        engine.publish_with(|s| {
            Arc::make_mut(&mut s.system).header.version = 3;
            Arc::make_mut(&mut s.system).boot_time_s = 100;
        });
        cx.run_until_parked();
        assert_eq!(*masks.lock().unwrap(), [ComponentMask::SYSTEM]);

        // The new engine's counters start over and reach the same version with other data.
        let mut fresh = empty_snapshot();
        fresh.sequence = 2;
        Arc::make_mut(&mut fresh.system).header.version = 3;
        Arc::make_mut(&mut fresh.system).boot_time_s = 200;
        engine.restart(fresh);
        cx.run_until_parked();
        assert_eq!(masks.lock().unwrap().last(), Some(&ComponentMask::ALL));
        hub.read_with(cx, |hub, _| {
            assert_eq!(hub.current().system.boot_time_s, 200);
        });

        // Within the new generation versions compare again.
        engine.publish_with(|_| {});
        cx.run_until_parked();
        assert_eq!(masks.lock().unwrap().len(), 2);
    }

    /// ADR-018 Reconnect: a drop raises the client's generation and sends no wake. The 500 ms
    /// check reports the link stale; the first snapshot of the next session makes it live.
    #[gpui_kit::test]
    fn link_stale_after_drop_until_next_session(cx: &mut TestAppContext) {
        let engine = FakeEngine::new();
        let client: Arc<dyn EngineClient> = engine.clone();
        let hub = cx.new(|cx| SnapshotHub::new(client, cx));
        let links = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&links);
        cx.update(|cx| {
            cx.subscribe(&hub, move |_, ev: &LinkChanged, _| {
                seen.lock().unwrap().push(ev.live);
            })
            .detach();
        });
        assert!(hub.read_with(cx, |hub, _| hub.is_live()));

        engine.bump_generation();
        hub.read_with(cx, |hub, _| {
            assert!(!hub.session_current(), "known at once");
            assert!(hub.is_live(), "reported at the next check");
        });
        cx.executor()
            .advance_clock(HIDDEN_CHECK_PERIOD + Duration::from_millis(1));
        cx.run_until_parked();
        assert_eq!(*links.lock().unwrap(), [false]);
        hub.read_with(cx, |hub, _| assert!(!hub.is_live()));

        let mut fresh = empty_snapshot();
        fresh.sequence = 1;
        engine.restart(fresh);
        cx.run_until_parked();
        assert_eq!(*links.lock().unwrap(), [false, true]);
        hub.read_with(cx, |hub, _| assert!(hub.is_live() && hub.session_current()));
    }

    #[gpui_kit::test]
    fn new_generation_reinstalls_same_sequence(cx: &mut TestAppContext) {
        let engine = FakeEngine::new();
        let client: Arc<dyn EngineClient> = engine.clone();
        let hub = cx.new(|cx| SnapshotHub::new(client, cx));
        let masks = watch(&hub, cx);
        // Within one generation the hub installs by version.
        let mut first = empty_snapshot();
        first.sequence = 1;
        let generation = engine.generation();
        hub.update(cx, |hub, cx| hub.install(generation, Arc::new(first), cx));
        assert!(masks.lock().unwrap().is_empty());
        // A new generation installs a snapshot with the same sequence again, as all changed.
        engine.bump_generation();
        let snap = engine.latest();
        let mut same = Snapshot::clone(&snap);
        same.sequence = 1;
        let generation = engine.generation();
        hub.update(cx, |hub, cx| hub.install(generation, Arc::new(same), cx));
        assert_eq!(*masks.lock().unwrap(), [ComponentMask::ALL]);
        // Within one generation an older sequence is never installed.
        hub.update(cx, |hub, cx| hub.install(generation, snap, cx));
        assert_eq!(masks.lock().unwrap().len(), 1);
    }

    /// A switch from the in-process engine to the engine service (ADR-018 Lifetime): the
    /// service's snapshots number from 1 on a higher generation and are shown, and a late
    /// snapshot of the old engine is dropped.
    #[gpui_kit::test]
    fn higher_generation_starts_sequence_over(cx: &mut TestAppContext) {
        let engine = FakeEngine::new();
        let client: Arc<dyn EngineClient> = engine.clone();
        let hub = cx.new(|cx| SnapshotHub::new(client, cx));
        let masks = watch(&hub, cx);
        let with = |sequence: u64, boot_time_s: i64| {
            let mut snap = empty_snapshot();
            snap.sequence = sequence;
            Arc::make_mut(&mut snap.system).header.version = 1;
            Arc::make_mut(&mut snap.system).boot_time_s = boot_time_s;
            Arc::new(snap)
        };
        hub.update(cx, |hub, cx| hub.install(0, with(500, 100), cx));
        assert_eq!(masks.lock().unwrap().len(), 1);

        hub.update(cx, |hub, cx| hub.install(1, with(1, 200), cx));
        assert_eq!(masks.lock().unwrap().last(), Some(&ComponentMask::ALL));
        hub.read_with(cx, |hub, _| {
            assert_eq!(hub.current().sequence, 1);
            assert_eq!(hub.current().system.boot_time_s, 200);
        });

        // The old engine's last snapshot arrives late: dropped, though its sequence is higher.
        hub.update(cx, |hub, cx| hub.install(0, with(501, 100), cx));
        assert_eq!(masks.lock().unwrap().len(), 2);
        hub.read_with(cx, |hub, _| {
            assert_eq!(hub.current().system.boot_time_s, 200);
        });

        // The new generation goes on by sequence.
        hub.update(cx, |hub, cx| hub.install(1, with(1, 300), cx));
        assert_eq!(masks.lock().unwrap().len(), 2);
        hub.update(cx, |hub, cx| hub.install(1, with(2, 300), cx));
        hub.read_with(cx, |hub, _| {
            assert_eq!(hub.current().sequence, 2);
        });
    }

    #[gpui_kit::test]
    fn unchanged_versions_emit_nothing(cx: &mut TestAppContext) {
        let engine = FakeEngine::new();
        let client: Arc<dyn EngineClient> = engine.clone();
        let hub = cx.new(|cx| SnapshotHub::new(client, cx));
        let events = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let seen = Arc::clone(&events);
        cx.update(|cx| {
            cx.subscribe(&hub, move |_, _: &SnapshotChanged, _| {
                seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            })
            .detach();
        });
        engine.publish_with(|_| {});
        cx.run_until_parked();
        hub.read_with(cx, |hub, _| {
            assert_eq!(hub.current().sequence, 1);
            assert_eq!(hub.pending_notify_since, None);
        });
        assert_eq!(events.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
}
