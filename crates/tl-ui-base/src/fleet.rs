//! Per-host state shared by All and the tab strip (ADR-022).
use crate::{
    host::{HostContext, HostRegistry, HostTab},
    hosts_api::HostLinkStatus,
    hub::{ComponentMask, LinkChanged, LinkCheck, SnapshotChanged, UnitCoverage, UnitsExpired},
    queue::QueueState,
};
mod activity;
use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Subscription, Task};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tl_model::fleet::{
    FleetHealth, FleetRule, FleetSnapshot, FleetTone, GpuDevice, GpuSummary, RuleSource, multigpu,
};

pub fn legacy_cpu(snap: &tl_model::snapshot::Snapshot) -> Option<f32> {
    use tl_model::devices::DeviceIdentity;
    use tl_model::ids::{MetricId, SeriesId};
    let device = snap.devices.find(&DeviceIdentity::CpuPackage)?.idx;
    let value = snap
        .series
        .get(SeriesId {
            device,
            metric: MetricId::CPU_TOTAL,
        })?
        .samples
        .iter()
        .rev()
        .find(|s| s.is_valid())?
        .value;
    Some(value)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FleetChange {
    Added(Arc<str>),
    Removed(Arc<str>),
    Renamed(Arc<str>),
}

pub struct FleetEntry {
    pub id: Arc<str>,
    pub name: Arc<str>,
    pub state: Entity<FleetHostState>,
}

pub struct FleetList {
    pub queues: Entity<QueueState>,
    pub entries: Vec<FleetEntry>,
}

impl EventEmitter<FleetChange> for FleetList {}

impl FleetList {
    pub(crate) fn new(cx: &mut Context<Self>) -> Self {
        Self {
            queues: cx.new(|_| QueueState::default()),
            entries: Vec::new(),
        }
    }

    pub(crate) fn sync(&mut self, tabs: Vec<HostTab>, cx: &mut Context<Self>) {
        let mut old = std::mem::take(&mut self.entries);
        for HostTab { id, name, host } in tabs {
            let state = if let Some(i) = old.iter().position(|e| e.id == id) {
                let entry = old.swap_remove(i);
                if entry.name != name {
                    cx.emit(FleetChange::Renamed(id.clone()));
                }
                if entry.state.read(cx).host.same_host(&host) {
                    entry.state.update(cx, |s, _| s.host = host);
                } else {
                    entry.state.update(cx, |s, cx| s.bind(host, cx));
                }
                entry.state
            } else {
                cx.emit(FleetChange::Added(id.clone()));
                cx.new(|cx| FleetHostState::new(host, id.clone(), self.queues.clone(), cx))
            };
            self.entries.push(FleetEntry { id, name, state });
        }
        for entry in old {
            // A row can outlive its entry until the next render.
            entry.state.update(cx, |s, _| {
                s.subscriptions.clear();
                s.expiry = None;
                s.activity = Default::default();
                s.low_since = None;
                s.host = HostContext::default();
            });
            cx.emit(FleetChange::Removed(entry.id));
        }
    }
}

/// Ordered by D-045 priority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tone {
    Offline,
    Incompatible,
    Memory,
    Hot,
    Legacy,
    Working,
    Calm,
    Connecting,
}

impl Tone {
    pub fn trouble(self) -> bool {
        self <= Self::Legacy
    }
}

fn priority(rule: &FleetRule) -> (Tone, u8) {
    use RuleSource::*;
    match rule.source {
        MemStall => (Tone::Memory, 0),
        MemPressure => (Tone::Memory, 1),
        SwapIn => (Tone::Memory, 2),
        CpuTemp => (Tone::Hot, 0),
        GpuTemp => (Tone::Hot, 1),
        CpuThrottle => (Tone::Hot, 2),
        GpuThrottle => (Tone::Hot, 3),
        _ if rule.tone == FleetTone::Busy
            || (rule.source == Cpu && rule.tone == FleetTone::Saturated) =>
        {
            (Tone::Working, 0)
        }
        _ => (Tone::Calm, 0),
    }
}

fn primary(health: &FleetHealth) -> Option<&FleetRule> {
    health.rules.iter().min_by_key(|r| {
        let (tone, order) = priority(r);
        (tone, r.since_ns, order, r.device_key.as_deref())
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayGpu {
    pub device: GpuDevice,
    pub load: Option<u8>,
    pub vram_pct: Option<u8>,
    /// Used, total and free in tenths of a GiB.
    pub amounts: Option<[u64; 3]>,
}

fn tenths(bytes: u64) -> u64 {
    ((u128::from(bytes) * 10 + (1 << 29)) >> 30) as u64
}

fn percent(pct: f32) -> u8 {
    pct.clamp(0., 100.).round() as u8
}

/// Values used by cached leaves. Sample times and activity maxima are raw inputs only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetDisplay {
    pub low_minutes: Option<u64>,
    pub link: HostLinkStatus,
    pub failure: Option<HostLinkStatus>,
    pub tone: Tone,
    pub reason: Option<(RuleSource, Option<Arc<str>>)>,
    pub elapsed_secs: u64,
    pub cpu: Option<u8>,
    pub ram_pct: Option<u8>,
    pub used_gib_tenths: Option<u64>,
    pub available_gib_tenths: Option<u64>,
    pub installed: Option<u32>,
    pub complete: bool,
    pub busiest: Option<Arc<str>>,
    pub fullest: Option<Arc<str>>,
    pub devices: Vec<DisplayGpu>,
    pub window_complete: bool,
    pub coverage: Arc<[(RuleSource, Option<Arc<str>>)]>,
    pub units: Option<(u32, Option<Arc<str>>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FleetEvent {
    Sample,
    Freshness,
}
impl EventEmitter<FleetEvent> for FleetHostState {}

pub struct FleetHostState {
    id: Arc<str>,
    queues: Entity<QueueState>,
    activity: activity::Activity,
    host: HostContext,
    subscriptions: Vec<Subscription>,
    pub sample: Option<Arc<FleetSnapshot>>,
    pub gpu: Option<GpuSummary>,
    pub cpu_pct: Option<f32>,
    pub unit_count: Option<u32>,
    pub link: HostLinkStatus,
    pub link_since: Instant,
    pub failure: Option<(HostLinkStatus, Instant)>,
    pub legacy_since: Option<Instant>,
    /// Local receipt time while the last fleet sample is fresh.
    pub received_at: Option<Instant>,
    expiry: Option<Task<()>>,
    pub low_since: Option<Instant>,
    display: Option<FleetDisplay>,
}

impl FleetHostState {
    fn new(
        host: HostContext,
        id: Arc<str>,
        queues: Entity<QueueState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut state = Self {
            id,
            queues,
            activity: Default::default(),
            host: HostContext::default(),
            subscriptions: Vec::new(),
            sample: None,
            gpu: None,
            cpu_pct: None,
            unit_count: None,
            link: HostLinkStatus::Connecting,
            link_since: cx.background_executor().now(),
            failure: None,
            legacy_since: None,
            received_at: None,
            expiry: None,
            low_since: None,
            display: None,
        };
        state.bind(host, cx);
        state
    }

    fn bind(&mut self, host: HostContext, cx: &mut Context<Self>) {
        self.subscriptions.clear();
        // Keep dimmed readings across retries only for the same destination.
        if self.host.target != host.target {
            self.sample = None;
            self.gpu = None;
            self.cpu_pct = None;
            self.unit_count = None;
            self.failure = None;
            self.legacy_since = None;
            self.link = HostLinkStatus::Connecting;
            self.link_since = cx.background_executor().now();
        }
        self.host = host;
        if let Some(hub) = self.host.hub() {
            self.subscriptions
                .push(cx.subscribe(hub, |s, _, ev: &SnapshotChanged, cx| {
                    let mask = if s.host.capabilities().fleet_summary_v1() {
                        ComponentMask::FLEET
                    } else {
                        ComponentMask::SERIES | ComponentMask::DEVICES
                    };
                    if ev.mask.intersects(mask) {
                        s.refresh(true, cx);
                    }
                }));
            self.subscriptions
                .push(cx.subscribe(hub, |s, _, _: &UnitsExpired, cx| s.refresh(false, cx)));
            self.subscriptions
                .push(cx.subscribe(hub, |s, _, event: &LinkChanged, cx| {
                    // A live transition always comes with SnapshotChanged for the full frame.
                    if !event.live {
                        s.refresh(false, cx);
                    }
                }));
            self.subscriptions
                .push(cx.subscribe(hub, |s, _, _: &LinkCheck, cx| s.refresh(false, cx)));
        }
        self.subscriptions
            .push(cx.observe(&self.queues, |s, _, cx| s.queue_changed(cx)));
        self.activity = Default::default();
        self.low_since = None;
        self.received_at = None;
        self.expiry = None;
        self.refresh(true, cx);
    }

    pub fn display(&self) -> &FleetDisplay {
        self.display.as_ref().expect("bound host")
    }

    pub fn health(&self) -> Option<&FleetHealth> {
        self.sample.as_ref()?.health.as_deref()
    }

    pub fn unit_coverage(&self) -> UnitCoverage<'_> {
        let Some((total, units)) = self
            .unit_count
            .zip(self.sample.as_ref().and_then(|f| f.units.as_ref()))
        else {
            return UnitCoverage::Unknown;
        };
        UnitCoverage::Known {
            total,
            active: &units.active,
            more: total.saturating_sub(units.active.len() as u32),
        }
    }

    pub fn ram_pct(&self) -> Option<f64> {
        let f = self.sample.as_ref()?;
        let total = f.ram_total_bytes.filter(|&n| n > 0)?;
        Some(100. * f.ram_used_bytes? as f64 / total as f64)
    }

    fn status(&self, cx: &App) -> HostLinkStatus {
        let status = HostRegistry::status(&self.host, cx);
        if !self.host.is_remote()
            && crate::engine_link::state(cx) == crate::engine_link::EngineLinkState::NoEngine
        {
            return HostLinkStatus::Failed("Can't start the engine".into());
        }
        if status == HostLinkStatus::Connected
            && self.host.hub().is_none_or(|hub| {
                let hub = hub.read(cx);
                !hub.session_current() || hub.never_connected()
            })
        {
            HostLinkStatus::Connecting
        } else {
            status
        }
    }

    // ADR-022 §7 uses one full requested window without a fresh sample.
    fn watch_sample(&mut self, now: Instant, cx: &mut Context<Self>) {
        let duration = activity::duration(activity::settings(cx));
        let timer = cx.background_executor().timer(duration);
        self.received_at = Some(now);
        self.expiry = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |state, cx| {
                state.received_at = None;
                state.activity = Default::default();
                state.low_since = None;
                state.sync_display(cx);
                cx.emit(FleetEvent::Freshness);
            });
        }));
    }

    fn refresh(&mut self, sample: bool, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let link = self.status(cx);
        let changed = link != self.link;
        let old_count = self.unit_count;
        if changed {
            self.link_since = now;
            self.link = link;
            match &self.link {
                HostLinkStatus::Connecting => (),
                HostLinkStatus::Connected => self.failure = None,
                failure => {
                    let since = self
                        .failure
                        .as_ref()
                        .filter(|(old, _)| {
                            std::mem::discriminant(old) == std::mem::discriminant(failure)
                        })
                        .map_or(now, |(_, t)| *t);
                    self.failure = Some((failure.clone(), since));
                }
            }
        }
        let live = self.link == HostLinkStatus::Connected;
        let install = live && (sample || changed);
        if install {
            let hub = self.host.hub().expect("live hub").read(cx);
            let snap = hub.current();
            let caps = self.host.capabilities();
            let legacy = !caps.fleet_health_v1();
            if legacy {
                self.legacy_since.get_or_insert(now);
            } else {
                self.legacy_since = None;
            }
            let next = if caps.fleet_summary_v1() {
                snap.fleet.clone()
            } else {
                None
            };
            let previous = self.sample.as_ref().zip(next.as_ref());
            let same_engine = previous.is_some_and(|(a, b)| {
                (a.engine_instance, &a.machine_id, a.boot_id)
                    == (b.engine_instance, &b.machine_id, b.boot_id)
            });
            let duration = activity::duration(activity::settings(cx));
            if !same_engine
                || previous.is_some_and(|(a, b)| {
                    b.sample_ns < a.sample_ns
                        || Duration::from_nanos(b.sample_ns - a.sample_ns) >= duration
                })
                || self
                    .received_at
                    .is_none_or(|t| now.duration_since(t) >= duration)
            {
                self.activity = Default::default();
                self.low_since = None;
            }
            // Replaying the same engine timestamp cannot extend freshness.
            let repeated = same_engine && previous.is_some_and(|(a, b)| b.sample_ns <= a.sample_ns);
            self.cpu_pct = if caps.fleet_summary_v1() {
                next.as_ref().and_then(|f| f.cpu_pct)
            } else {
                legacy_cpu(snap)
            };
            self.gpu = next
                .as_ref()
                .map(|f| multigpu(&f.devices, f.installed_count, f.inventory_complete));
            self.sample = next;
            self.unit_count = match hub.unit_coverage(cx) {
                UnitCoverage::Known { total, .. } => Some(total),
                UnitCoverage::Unknown => None,
            };
            if self.sample.is_none() {
                self.received_at = None;
                self.expiry = None;
            } else if !repeated {
                self.watch_sample(now, cx);
            }
            self.update_activity(now, cx);
        } else if !live {
            self.expiry = None;
            self.unit_count = None;
            self.legacy_since = None;
            self.received_at = None;
            self.activity = Default::default();
            self.low_since = None;
            if matches!(self.link, HostLinkStatus::Incompatible { .. }) {
                self.sample = None;
                self.cpu_pct = None;
                self.gpu = None;
            }
        } else if self.unit_count.is_some()
            && self
                .host
                .hub()
                .is_some_and(|h| matches!(h.read(cx).unit_coverage(cx), UnitCoverage::Unknown))
        {
            self.unit_count = None;
        }
        if install {
            cx.emit(FleetEvent::Sample);
        } else if changed || old_count != self.unit_count || sample {
            cx.emit(FleetEvent::Freshness);
        } else if self.display.is_some() && self.failure.is_none() && self.legacy_since.is_none() {
            return;
        }
        self.sync_display(cx);
    }

    fn sync_display(&mut self, cx: &mut Context<Self>) {
        let display = self.project(cx.background_executor().now());
        if self.display.as_ref() != Some(&display) {
            self.display = Some(display);
            cx.notify();
        }
    }

    pub fn tone_and_age(&self, now: Instant) -> (Tone, Duration) {
        if let Some((failure, since)) = &self.failure {
            let tone = if matches!(failure, HostLinkStatus::Failed(_)) {
                Tone::Offline
            } else {
                Tone::Incompatible
            };
            return (tone, now.saturating_duration_since(*since));
        }
        if self.link == HostLinkStatus::Connecting {
            return (Tone::Connecting, Duration::ZERO);
        }
        if let Some(since) = self.legacy_since {
            return (Tone::Legacy, now.saturating_duration_since(since));
        }
        let Some((sample, health)) = self.sample.as_ref().zip(self.health()) else {
            return (Tone::Calm, Duration::ZERO);
        };
        let (tone, since) = primary(health).map_or((Tone::Calm, health.since_ns), |r| {
            (priority(r).0, r.since_ns)
        });
        (
            tone,
            Duration::from_nanos(sample.sample_ns.saturating_sub(since)),
        )
    }

    fn project(&self, now: Instant) -> FleetDisplay {
        let (tone, age) = self.tone_and_age(now);
        let f = self.sample.as_deref();
        let health = self.health();
        let gpu = self.gpu.as_ref();
        let reason = health.and_then(primary).filter(|r| priority(r).0 == tone);
        let units = self.unit_count.map(|n| {
            (
                n,
                f.and_then(|f| f.units.as_ref())
                    .and_then(|u| u.active.first())
                    .map(|u| u.name.clone()),
            )
        });
        FleetDisplay {
            low_minutes: self.low_since.map(|t| now.duration_since(t).as_secs() / 60),
            link: self.link.clone(),
            failure: self.failure.as_ref().map(|(f, _)| f.clone()),
            tone,
            reason: reason.map(|r| (r.source, r.device_key.clone())),
            elapsed_secs: age.as_secs() / 10 * 10,
            cpu: self.cpu_pct.filter(|v| v.is_finite()).map(percent),
            ram_pct: self.ram_pct().map(|v| v.round() as u8),
            used_gib_tenths: f.and_then(|f| f.ram_used_bytes).map(tenths),
            available_gib_tenths: f.and_then(|f| f.ram_available_bytes).map(tenths),
            installed: f.and_then(|f| f.installed_count),
            complete: gpu.is_some_and(|g| g.inventory_complete),
            busiest: gpu
                .and_then(|g| g.busiest.as_ref())
                .map(|(d, _)| d.key.clone()),
            fullest: gpu
                .and_then(|g| g.fullest.as_ref())
                .map(|(d, _)| d.key.clone()),
            devices: gpu
                .into_iter()
                .flat_map(|g| &g.rows)
                .map(|row| DisplayGpu {
                    device: row.device.clone(),
                    load: row.utilization_pct.map(percent),
                    vram_pct: row.vram.map(|v| v.percent().round() as u8),
                    amounts: row
                        .vram
                        .map(|v| [v.used_bytes, v.total_bytes, v.free_bytes()].map(tenths)),
                })
                .collect(),
            window_complete: health.is_some_and(|h| h.window_complete),
            coverage: health.map(|h| h.coverage.clone()).unwrap_or_default(),
            units,
        }
    }
}
