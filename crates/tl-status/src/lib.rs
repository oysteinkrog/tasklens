//! Machine status rules shared by Overview and the engine (ADR-022).

use smallvec::SmallVec;
use tl_model::devices::{DeviceCatalog, DeviceIdentity};
use tl_model::ids::DeviceIdx;
use tl_model::snapshot::SystemSnapshot;
use tl_model::system::Metric;
use tl_model::time::TimeNs;

/// The hwmon chips the engine reads the CPU temperature from, in its order (tl-collect
/// `CPU_TEMP_CHIPS`), and the labels it prefers on them.
const CPU_TEMP_CHIPS: [&str; 4] = ["k10temp", "zenpower", "coretemp", "cpu_thermal"];
const CPU_TEMP_LABELS: [&str; 2] = ["Tctl", "Package id 0"];

/// The CPU temperature's `hot_c`: the sensor the engine reads `CpuTotals.temp_c` from, the
/// first CPU chip in the engine's order, the `Tctl` or `Package id 0` input on it, else its
/// first input.
pub fn cpu_hot_c(devices: &DeviceCatalog) -> Option<f32> {
    let sensors = || {
        devices.entries.iter().filter_map(|e| match &e.identity {
            DeviceIdentity::Sensor { chip, label } if e.present => Some((chip, label, e.hot_c)),
            _ => None,
        })
    };
    let chip = CPU_TEMP_CHIPS
        .iter()
        .find(|wanted| sensors().any(|(chip, _, _)| &**chip == **wanted))?;
    let on_chip = || sensors().filter(|(c, _, _)| &***c == *chip);
    on_chip()
        .find(|(_, label, _)| CPU_TEMP_LABELS.contains(&&***label))
        .or_else(|| on_chip().next())
        .and_then(|(_, _, hot)| hot)
}

/// CPU, GPU, disk active time or network use above this percent gives `Busy`.
pub const BUSY_PCT: f32 = 80.;
/// How long a `Busy` rule must hold, s.
pub const BUSY_FOR_S: u64 = 30;
/// Memory PSI `some` avg10 at or above this percent gives `Pressure`.
pub const PRESSURE_PSI_PCT: f32 = 5.;
/// Swap-in above this many pages per second gives `Pressure`.
pub const SWAP_IN_PPS: f32 = 500.;
/// How long the swap-in rule must hold, s.
pub const SWAP_IN_FOR_S: u64 = 10;
/// How long a temperature at or above its threshold must hold for `Hot`, s.
pub const HOT_FOR_S: u64 = 30;
/// CPU above this percent gives `Saturated`.
pub const SATURATED_CPU_PCT: f32 = 95.;
/// How long the CPU `Saturated` rule must hold, s.
pub const SATURATED_FOR_S: u64 = 60;
/// Memory PSI `full` avg10 at or above this percent gives `Saturated`.
pub const SATURATED_PSI_FULL_PCT: f32 = 2.;
/// A shown state holds at least this long before it may drop, s.
pub const HOLD_S: u64 = 10;
/// A step more than this after the last one follows a gap in the samples (the bar was hidden,
/// the engine paused or the UI stalled). The device totals come at 1 Hz and a step can skip one
/// that came a little early, so 2 s between steps is normal.
pub const GAP_NS: u64 = 3 * NS;

const NS: u64 = 1_000_000_000;

/// The machine states, lowest first. The highest true one wins.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub enum MachineState {
    #[default]
    Calm,
    Busy,
    Pressure,
    Hot,
    Saturated,
}

impl MachineState {
    /// `status.warning` for Busy and Pressure, `status.danger` for Hot and Saturated.
    pub fn tone(self) -> Tone {
        match self {
            Self::Calm => Tone::Neutral,
            Self::Busy | Self::Pressure => Tone::Warning,
            Self::Hot | Self::Saturated => Tone::Danger,
        }
    }
}

/// The colour of a chip, an edge or the pill.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub enum Tone {
    #[default]
    Neutral,
    Warning,
    Danger,
}

/// What a rule watches.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Source {
    /// CPU total percent.
    Cpu,
    /// GPU utilization percent.
    Gpu(DeviceIdx),
    /// Disk active time percent.
    Disk(DeviceIdx),
    /// Network use: the busier direction as a percent of the link speed.
    Net(DeviceIdx),
    /// Memory PSI `some` avg10 percent.
    MemPressure,
    /// Memory PSI `full` avg10 percent.
    MemStall,
    /// Pages swapped in per second.
    SwapIn,
    CpuTemp,
    GpuTemp(DeviceIdx),
    CpuThrottle,
    GpuThrottle(DeviceIdx),
}

/// One rule: the state it gives and what it watches.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Rule {
    pub state: MachineState,
    pub source: Source,
}

impl Rule {
    /// How long the rule must be true before it counts, ns.
    fn window_ns(self) -> u64 {
        let s = match (self.state, self.source) {
            (MachineState::Busy, _) => BUSY_FOR_S,
            (MachineState::Pressure, Source::SwapIn) => SWAP_IN_FOR_S,
            (MachineState::Hot, Source::CpuTemp | Source::GpuTemp(_)) => HOT_FOR_S,
            (MachineState::Saturated, Source::Cpu) => SATURATED_FOR_S,
            _ => 0,
        };
        s * NS
    }
}

/// Why the shown state is what it is.
#[derive(Clone, Debug, PartialEq)]
pub struct Reason {
    pub rule: Rule,
    /// The value at the last step: percent, °C or pages/s. NaN for a throttling flag.
    pub value: f32,
    /// How long the rule has been true, ns.
    pub for_ns: u64,
}

/// One GPU's values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuReading {
    pub idx: DeviceIdx,
    pub util_pct: Option<f32>,
    pub temp_c: Option<f32>,
    /// The device catalog's `hot_c` (ADR-016).
    pub hot_c: Option<f32>,
    pub throttling: bool,
}

/// One disk's values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiskReading {
    pub idx: DeviceIdx,
    pub active_pct: Option<f32>,
    pub temp_c: Option<f32>,
    pub hot_c: Option<f32>,
}

/// What the rules and chips read from one snapshot. `None` is a value that is not valid now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    /// CLOCK_BOOTTIME of the snapshot, ns. Also the uptime.
    pub t_ns: TimeNs,
    pub cpu_pct: Option<f32>,
    pub cpu_temp_c: Option<f32>,
    pub cpu_hot_c: Option<f32>,
    pub cpu_throttling: bool,
    pub gpus: SmallVec<[GpuReading; 2]>,
    pub disks: SmallVec<[DiskReading; 4]>,
    /// Per adapter with a link speed: the busier direction as a percent of it.
    pub nets: SmallVec<[(DeviceIdx, f32); 4]>,
    pub psi_some_pct: Option<f32>,
    pub psi_full_pct: Option<f32>,
    pub swap_in_pps: Option<f32>,
    pub load1: Option<f32>,
    pub logical_cpus: u32,
}

fn valid(m: Metric<f32>) -> Option<f32> {
    (m.validity.is_valid() && m.value.is_finite()).then_some(m.value)
}

fn flag(m: Metric<bool>) -> bool {
    m.validity.is_valid() && m.value
}

impl Reading {
    pub fn from_system(t_ns: TimeNs, sys: &SystemSnapshot, devices: &DeviceCatalog) -> Self {
        let hot = |idx: DeviceIdx| devices.get(idx).and_then(|e| e.hot_c);
        let gpus = sys
            .gpus
            .iter()
            .map(|(idx, g)| GpuReading {
                idx: *idx,
                util_pct: valid(g.util_pct),
                temp_c: valid(g.temp_c),
                hot_c: hot(*idx),
                throttling: flag(g.throttling),
            })
            .collect();
        let disks = sys
            .disks
            .iter()
            .map(|(idx, d)| DiskReading {
                idx: *idx,
                active_pct: valid(d.active_pct),
                temp_c: valid(d.temp_c),
                hot_c: hot(*idx),
            })
            .collect();
        let nets = sys
            .nets
            .iter()
            .filter_map(|(idx, n)| {
                let speed = n.link_speed_mbps;
                if !speed.validity.is_valid() || speed.value == 0 {
                    return None;
                }
                let rate = |m: Metric<f64>| if m.validity.is_valid() { m.value } else { 0. };
                let busier = rate(n.rx_bps).max(rate(n.tx_bps));
                let pct = busier * 8. / (f64::from(speed.value) * 1e6) * 100.;
                pct.is_finite().then_some((*idx, pct as f32))
            })
            .collect();
        let load = sys.cpu.load_avg;
        Self {
            t_ns,
            cpu_pct: valid(sys.cpu.util_pct),
            cpu_temp_c: valid(sys.cpu.temp_c),
            cpu_hot_c: cpu_hot_c(devices),
            cpu_throttling: flag(sys.cpu.throttling),
            gpus,
            disks,
            nets,
            psi_some_pct: valid(sys.memory.psi_some_pct),
            psi_full_pct: valid(sys.memory.psi_full_pct),
            swap_in_pps: valid(sys.memory.swap_in_pps),
            load1: (load.validity.is_valid() && load.value[0].is_finite()).then_some(load.value[0]),
            logical_cpus: sys.cpu_topology.online.count(),
        }
    }

    /// Every rule that is true now, with its value, in a fixed order.
    fn true_rules(&self, out: &mut SmallVec<[(Rule, f32); 16]>) {
        use MachineState::{Busy, Hot, Pressure, Saturated};
        let mut push = |state, source, value| out.push((Rule { state, source }, value));
        if let Some(v) = self.cpu_pct {
            if v > SATURATED_CPU_PCT {
                push(Saturated, Source::Cpu, v);
            }
            if v > BUSY_PCT {
                push(Busy, Source::Cpu, v);
            }
        }
        if let Some(v) = self.psi_full_pct.filter(|v| *v >= SATURATED_PSI_FULL_PCT) {
            push(Saturated, Source::MemStall, v);
        }
        if let (Some(t), Some(hot)) = (self.cpu_temp_c, self.cpu_hot_c)
            && t >= hot
        {
            push(Hot, Source::CpuTemp, t);
        }
        if self.cpu_throttling {
            push(Hot, Source::CpuThrottle, f32::NAN);
        }
        for g in &self.gpus {
            if let (Some(t), Some(hot)) = (g.temp_c, g.hot_c)
                && t >= hot
            {
                push(Hot, Source::GpuTemp(g.idx), t);
            }
            if g.throttling {
                push(Hot, Source::GpuThrottle(g.idx), f32::NAN);
            }
            if let Some(v) = g.util_pct.filter(|v| *v > BUSY_PCT) {
                push(Busy, Source::Gpu(g.idx), v);
            }
        }
        if let Some(v) = self.psi_some_pct.filter(|v| *v >= PRESSURE_PSI_PCT) {
            push(Pressure, Source::MemPressure, v);
        }
        if let Some(v) = self.swap_in_pps.filter(|v| *v > SWAP_IN_PPS) {
            push(Pressure, Source::SwapIn, v);
        }
        for d in &self.disks {
            if let Some(v) = d.active_pct.filter(|v| *v > BUSY_PCT) {
                push(Busy, Source::Disk(d.idx), v);
            }
        }
        for &(idx, v) in &self.nets {
            if v > BUSY_PCT {
                push(Busy, Source::Net(idx), v);
            }
        }
    }
}

/// A shown state and when it was entered.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Held {
    state: MachineState,
    since_ns: TimeNs,
    reason: Option<Reason>,
}

impl Held {
    pub fn state(&self) -> MachineState {
        self.state
    }

    pub fn since_ns(&self) -> TimeNs {
        self.since_ns
    }

    pub fn reason(&self) -> Option<&Reason> {
        self.reason.as_ref()
    }

    /// Keep the previous reason during a hold. Return true when the current sample wins.
    pub fn step(&mut self, active: &[Reason], keep: impl Fn(Source) -> bool, now: TimeNs) -> bool {
        let reason = active
            .iter()
            .filter(|r| keep(r.rule.source))
            .reduce(|best, cur| {
                let rank = |v: f32| if v.is_nan() { f32::NEG_INFINITY } else { v };
                if (best.rule.state, rank(best.value)) >= (cur.rule.state, rank(cur.value)) {
                    best
                } else {
                    cur
                }
            });
        let raw = reason.map_or(MachineState::Calm, |r| r.rule.state);
        let drop_ok = now.saturating_sub(self.since_ns) >= HOLD_S * NS;
        if raw > self.state || (raw < self.state && drop_ok) {
            self.state = raw;
            self.since_ns = now;
        } else if raw != self.state {
            return false;
        }
        self.reason = reason.cloned();
        true
    }
}

/// Tracks qualifying windows and the machine-wide winner.
#[derive(Debug, Default)]
pub struct StatusRules {
    since: SmallVec<[(Rule, TimeNs); 16]>,
    paused: SmallVec<[Source; 8]>,
    shown: Held,
    last_ns: Option<TimeNs>,
}

pub struct Evaluation {
    /// All rules whose windows have elapsed, in tie-breaking order.
    pub active: SmallVec<[Reason; 16]>,
    /// False while a previous sample still supplies the reason.
    pub refreshed: bool,
    /// The first sample of a session, including after a clock reset.
    pub first: bool,
}

impl StatusRules {
    pub fn shown(&self) -> &Held {
        &self.shown
    }

    /// Whether `t_ns` is at least a second after the last step (or the first, or after the clock
    /// went back).
    pub fn due(&self, t_ns: TimeNs) -> bool {
        self.last_ns
            .is_none_or(|last| t_ns < last || t_ns - last >= NS)
    }

    pub fn step(&mut self, r: &Reading) -> Evaluation {
        self.step_with_pauses(r, |_| false)
    }

    /// The caller omits paused inputs from the reading. Freeze each affected clock
    /// through the first sample back, then evaluate that sample normally.
    pub fn step_with_pauses(&mut self, r: &Reading, paused: impl Fn(Source) -> bool) -> Evaluation {
        let now = r.t_ns;
        if self.last_ns.is_some_and(|last| now < last) {
            // A new engine session: start over.
            *self = Self::default();
        }
        let first = self.last_ns.is_none();
        if first {
            self.shown.since_ns = now;
        }
        let elapsed = now - self.last_ns.replace(now).unwrap_or(now);
        let frozen = |source| paused(source) || self.paused.contains(&source);
        if let Some(reason) = self.shown.reason()
            && frozen(reason.rule.source)
        {
            self.shown.since_ns += elapsed;
        }
        let mut truths = SmallVec::new();
        r.true_rules(&mut truths);
        self.since.retain_mut(|(rule, since)| {
            if frozen(rule.source) {
                *since += elapsed;
            } else if elapsed > GAP_NS {
                return false;
            }
            paused(rule.source) || truths.iter().any(|(t, _)| t == rule)
        });
        self.paused.clear();
        for (rule, _) in &self.since {
            if paused(rule.source) {
                self.paused.push(rule.source);
            }
        }
        if let Some(reason) = self.shown.reason()
            && paused(reason.rule.source)
        {
            self.paused.push(reason.rule.source);
        }
        for (rule, _) in &truths {
            if !self.since.iter().any(|(r, _)| r == rule) {
                self.since.push((*rule, now));
            }
        }
        // Rules whose window has passed, with value and how long they held.
        let active: SmallVec<[Reason; 16]> = truths
            .iter()
            .filter_map(|&(rule, value)| {
                let since = self.since.iter().find(|(r, _)| *r == rule)?.1;
                let held = now - since;
                (held >= rule.window_ns()).then_some(Reason {
                    rule,
                    value,
                    for_ns: held,
                })
            })
            .collect();
        let refreshed = self.shown.step(&active, |_| true, now);
        Evaluation {
            active,
            refreshed,
            first,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demand_pause_freezes_only_the_affected_windows_and_hold() {
        let mut rules = StatusRules::default();
        let mut step = |second, cpu, paused| {
            let r = Reading {
                t_ns: second * NS,
                cpu_pct: cpu,
                psi_some_pct: Some(6.),
                ..Default::default()
            };
            rules
                .step_with_pauses(&r, |s| paused && s == Source::Cpu)
                .active
        };
        for t in 0..=20 {
            step(t, Some(90.), false);
        }
        step(21, None, true);
        for t in 3620..3630 {
            assert_eq!(step(t, Some(90.), false).len(), 1);
        }
        let active = step(3630, Some(90.), false);
        let duration = |source| {
            active
                .iter()
                .find(|r| r.rule.source == source)
                .map(|r| r.for_ns)
        };
        assert_eq!(duration(Source::Cpu), Some(30 * NS));
        // Memory was still requested, so its unexpected gap restarted the rule.
        assert_eq!(duration(Source::MemPressure), Some(10 * NS));

        let mut rules = StatusRules::default();
        for t in 0..=6 {
            rules.step(&Reading {
                t_ns: t * NS,
                cpu_throttling: true,
                ..Default::default()
            });
        }
        rules.step_with_pauses(
            &Reading {
                t_ns: 7 * NS,
                ..Default::default()
            },
            |_| true,
        );
        for t in 3606..=3610 {
            rules.step(&Reading {
                t_ns: t * NS,
                ..Default::default()
            });
            assert_eq!(
                rules.shown().state(),
                if t < 3610 {
                    MachineState::Hot
                } else {
                    MachineState::Calm
                }
            );
        }
    }
}
