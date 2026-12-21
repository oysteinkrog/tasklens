//! Frozen classifier from a4f63c19. Keep the original windows and winner selection independent.
use super::{
    Arc, BoxKind, MachineState, ProcessSnapshot, Reading, Reason, Rule, SmallVec, Source, TimeNs,
    top_process,
};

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
/// A process sweep older than this is not running: the slowest refresh is 10 s.
const SWEEP_FRESH_NS: u64 = 12 * NS;
/// A step more than this after the last one follows a gap in the samples (the bar was hidden,
/// the engine paused or the UI stalled). The device totals come at 1 Hz and a step can skip one
/// that came a little early, so 2 s between steps is normal.
pub const GAP_NS: u64 = 3 * NS;

const NS: u64 = 1_000_000_000;

/// The Overview box that shows this source's device.
fn box_kind(source: Source) -> BoxKind {
    match source {
        Source::Cpu | Source::CpuTemp | Source::CpuThrottle => BoxKind::Cpu,
        Source::MemPressure | Source::MemStall | Source::SwapIn => BoxKind::Memory,
        Source::Gpu(_) | Source::GpuTemp(_) | Source::GpuThrottle(_) => BoxKind::Gpu,
        Source::Disk(_) => BoxKind::Disk,
        Source::Net(_) => BoxKind::Net,
    }
}

/// How long the rule must be true before it counts, ns.
fn window_ns(rule: Rule) -> u64 {
    let s = match (rule.state, rule.source) {
        (MachineState::Busy, _) => BUSY_FOR_S,
        (MachineState::Pressure, Source::SwapIn) => SWAP_IN_FOR_S,
        (MachineState::Hot, Source::CpuTemp | Source::GpuTemp(_)) => HOT_FOR_S,
        (MachineState::Saturated, Source::Cpu) => SATURATED_FOR_S,
        _ => 0,
    };
    s * NS
}
/// Every rule that is true now, with its value, in a fixed order.
fn true_rules(reading: &Reading, out: &mut SmallVec<[(Rule, f32); 16]>) {
    use MachineState::{Busy, Hot, Pressure, Saturated};
    let mut push = |state, source, value| out.push((Rule { state, source }, value));
    if let Some(v) = reading.cpu_pct {
        if v > SATURATED_CPU_PCT {
            push(Saturated, Source::Cpu, v);
        }
        if v > BUSY_PCT {
            push(Busy, Source::Cpu, v);
        }
    }
    if let Some(v) = reading
        .psi_full_pct
        .filter(|v| *v >= SATURATED_PSI_FULL_PCT)
    {
        push(Saturated, Source::MemStall, v);
    }
    if let (Some(t), Some(hot)) = (reading.cpu_temp_c, reading.cpu_hot_c)
        && t >= hot
    {
        push(Hot, Source::CpuTemp, t);
    }
    if reading.cpu_throttling {
        push(Hot, Source::CpuThrottle, f32::NAN);
    }
    for g in &reading.gpus {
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
    if let Some(v) = reading.psi_some_pct.filter(|v| *v >= PRESSURE_PSI_PCT) {
        push(Pressure, Source::MemPressure, v);
    }
    if let Some(v) = reading.swap_in_pps.filter(|v| *v > SWAP_IN_PPS) {
        push(Pressure, Source::SwapIn, v);
    }
    for d in &reading.disks {
        if let Some(v) = d.active_pct.filter(|v| *v > BUSY_PCT) {
            push(Busy, Source::Disk(d.idx), v);
        }
    }
    for &(idx, v) in &reading.nets {
        if v > BUSY_PCT {
            push(Busy, Source::Net(idx), v);
        }
    }
}

/// A shown state and when it was entered.
#[derive(Clone, Debug, Default, PartialEq)]
struct Held {
    state: MachineState,
    since_ns: TimeNs,
    reason: Option<Reason>,
}

impl Held {
    /// Rises at once; drops only after the state was shown [`HOLD_S`].
    fn step(&mut self, raw: MachineState, reason: Option<Reason>, now: TimeNs) {
        let drop_ok = now.saturating_sub(self.since_ns) >= HOLD_S * NS;
        if raw > self.state || (raw < self.state && drop_ok) {
            self.state = raw;
            self.since_ns = now;
            self.reason = reason;
        } else if raw == self.state {
            self.reason = reason;
        }
    }
}

/// The box kinds that get a state edge, in [`StatusRules::boxes`] order.
pub const EDGE_BOXES: [BoxKind; 5] = [
    BoxKind::Cpu,
    BoxKind::Memory,
    BoxKind::Gpu,
    BoxKind::Disk,
    BoxKind::Net,
];

/// The rule tracker. One per status bar.
#[derive(Debug, Default)]
pub struct StatusRules {
    /// Each true rule and when it became true.
    since: SmallVec<[(Rule, TimeNs); 16]>,
    shown: Held,
    /// Per box in [`EDGE_BOXES`] order.
    boxes: [Held; 5],
    last_ns: Option<TimeNs>,
}

impl StatusRules {
    /// Whether `t_ns` is at least a second after the last step (or the first, or after the clock
    /// went back).
    pub fn due(&self, t_ns: TimeNs) -> bool {
        self.last_ns
            .is_none_or(|last| t_ns < last || t_ns - last >= NS)
    }

    /// One evaluation. `processes` names the top process while a sweep runs. Returns whether
    /// the shown state, its reason or a box state changed.
    pub fn step(&mut self, r: &Reading, processes: Option<&ProcessSnapshot>) -> bool {
        let now = r.t_ns;
        if self.last_ns.is_some_and(|last| now < last) {
            // A new engine session: start over.
            *self = Self::default();
        }
        if self.last_ns.is_none() {
            self.shown.since_ns = now;
            for b in &mut self.boxes {
                b.since_ns = now;
            }
        }
        if self.last_ns.is_some_and(|last| now - last > GAP_NS) {
            // Nothing was seen in the gap, so it does not count toward a window: each rule
            // that is still true starts its window again now.
            self.since.clear();
        }
        self.last_ns = Some(now);
        let mut truths = SmallVec::new();
        true_rules(r, &mut truths);
        self.since
            .retain(|(rule, _)| truths.iter().any(|(t, _)| t == rule));
        for (rule, _) in &truths {
            if !self.since.iter().any(|(r, _)| r == rule) {
                self.since.push((*rule, now));
            }
        }
        // Rules whose window has passed, with value and how long they held.
        let active: SmallVec<[(Rule, f32, u64); 16]> = truths
            .iter()
            .filter_map(|&(rule, value)| {
                let since = self.since.iter().find(|(r, _)| *r == rule)?.1;
                let held = now - since;
                (held >= window_ns(rule)).then_some((rule, value, held))
            })
            .collect();
        let sweep = processes.filter(|p| {
            p.header.validity.is_valid()
                && !p.records.is_empty()
                && now.saturating_sub(p.header.observed_end) <= SWEEP_FRESH_NS
        });
        let before = (self.shown.clone(), self.boxes.clone());
        let (raw, reason) = pick(&active, |_| true, sweep);
        self.shown.step(raw, reason, now);
        for (held, kind) in self.boxes.iter_mut().zip(EDGE_BOXES) {
            let (raw, reason) = pick(&active, |s| box_kind(s) == kind, None);
            held.step(raw, reason, now);
        }
        before != (self.shown.clone(), self.boxes.clone())
    }

    pub fn state(&self) -> MachineState {
        self.shown.state
    }

    /// `None` while Calm.
    pub fn reason(&self) -> Option<&Reason> {
        self.shown.reason.as_ref()
    }

    /// The state of `kind`'s device, for its edge. `TopProcs` is always Calm.
    pub fn box_state(&self, kind: BoxKind) -> MachineState {
        EDGE_BOXES
            .iter()
            .position(|k| *k == kind)
            .map_or(MachineState::Calm, |i| self.boxes[i].state)
    }
}

/// The highest state among the active rules `keep` accepts, and the reason: the rule of that
/// state with the highest value (a throttling flag last).
fn pick(
    active: &[(Rule, f32, u64)],
    keep: impl Fn(Source) -> bool,
    sweep: Option<&ProcessSnapshot>,
) -> (MachineState, Option<Reason>) {
    let kept = || active.iter().filter(|(r, _, _)| keep(r.source));
    let Some(state) = kept().map(|(r, _, _)| r.state).max() else {
        return (MachineState::Calm, None);
    };
    let rank = |v: f32| if v.is_nan() { f32::NEG_INFINITY } else { v };
    let best =
        kept()
            .filter(|(r, _, _)| r.state == state)
            .fold(None::<&(Rule, f32, u64)>, |best, cur| match best {
                Some(b) if rank(b.1) >= rank(cur.1) => Some(b),
                _ => Some(cur),
            });
    let reason = best.map(|&(rule, value, for_ns)| Reason {
        rule,
        value,
        for_ns,
        process: sweep
            .and_then(|p| top_process(&p.records, rule.source))
            .map(|r| Arc::clone(&r.meta.name)),
    });
    (state, reason)
}
