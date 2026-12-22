//! Fleet uses every qualifying rule, before Overview picks its winner.

use rustc_hash::FxHashSet;
use std::cmp::Reverse;
use std::sync::Arc;
use tl_model::demand::{CpuDemand, Demand};
use tl_model::devices::DeviceCatalog;
use tl_model::fleet::{
    FleetHealth, FleetRule, FleetTone, MAX_DEVICE_BYTES, MAX_HEALTH_ENTRIES, RuleSource, RuleValue,
};
use tl_model::health::{SourceId, SourceState};
use tl_model::snapshot::Snapshot;
use tl_status::{GAP_NS, MachineState, Reading, Reason, Source, StatusRules};

type Coverage = (RuleSource, Option<Arc<str>>);

fn wire(source: Source, devices: &DeviceCatalog) -> Option<Coverage> {
    use RuleSource as Code;
    let (code, idx) = match source {
        Source::Cpu => (Code::Cpu, None),
        Source::Gpu(i) => (Code::Gpu, Some(i)),
        Source::Disk(i) => (Code::Disk, Some(i)),
        Source::Net(i) => (Code::Net, Some(i)),
        Source::MemPressure => (Code::MemPressure, None),
        Source::MemStall => (Code::MemStall, None),
        Source::SwapIn => (Code::SwapIn, None),
        Source::CpuTemp => (Code::CpuTemp, None),
        Source::GpuTemp(i) => (Code::GpuTemp, Some(i)),
        Source::CpuThrottle => (Code::CpuThrottle, None),
        Source::GpuThrottle(i) => (Code::GpuThrottle, Some(i)),
    };
    let key = if let Some(idx) = idx {
        let d = devices.get(idx)?;
        if !d.present || d.persistent_key.len() > MAX_DEVICE_BYTES {
            return None;
        }
        Some(d.persistent_key.clone())
    } else {
        None
    };
    Some((code, key))
}

fn owner(source: Source, devices: &DeviceCatalog) -> Option<SourceId> {
    Some(match source {
        Source::Cpu | Source::CpuTemp | Source::CpuThrottle => SourceId::Cpu,
        Source::MemPressure | Source::MemStall | Source::SwapIn => SourceId::Memory,
        Source::Gpu(i) | Source::GpuTemp(i) | Source::GpuThrottle(i) => {
            super::super::apply::gpu_owner(&devices.get(i)?.identity)?
        }
        Source::Disk(_) => SourceId::Disk,
        Source::Net(_) => SourceId::Net,
    })
}

fn inputs(s: &Snapshot, paused: impl Fn(Source) -> bool) -> (Reading, Vec<(Source, Coverage)>) {
    let mut r = Reading::from_system(s.published_ns, &s.system, &s.devices);
    let mut coverage = Vec::new();
    let mut covered = |source, valid| {
        if valid
            && !paused(source)
            && owner(source, &s.devices).is_some_and(|id| super::fresh(s, id))
            && let Some(entry) = wire(source, &s.devices)
        {
            coverage.push((source, entry));
            true
        } else {
            false
        }
    };
    if !covered(Source::Cpu, r.cpu_pct.is_some()) {
        r.cpu_pct = None;
    }
    if !covered(
        Source::CpuTemp,
        r.cpu_temp_c.is_some() && r.cpu_hot_c.is_some(),
    ) {
        r.cpu_temp_c = None;
    }
    r.cpu_throttling &= covered(
        Source::CpuThrottle,
        s.system.cpu.throttling.validity.is_valid(),
    );
    if !covered(Source::MemPressure, r.psi_some_pct.is_some()) {
        r.psi_some_pct = None;
    }
    if !covered(Source::MemStall, r.psi_full_pct.is_some()) {
        r.psi_full_pct = None;
    }
    if !covered(Source::SwapIn, r.swap_in_pps.is_some()) {
        r.swap_in_pps = None;
    }
    for (g, (_, totals)) in r.gpus.iter_mut().zip(s.system.gpus.iter()) {
        if !covered(Source::Gpu(g.idx), g.util_pct.is_some()) {
            g.util_pct = None;
        }
        if !covered(
            Source::GpuTemp(g.idx),
            g.temp_c.is_some() && g.hot_c.is_some(),
        ) {
            g.temp_c = None;
        }
        g.throttling &= covered(
            Source::GpuThrottle(g.idx),
            totals.throttling.validity.is_valid(),
        );
    }
    r.disks
        .retain(|d| covered(Source::Disk(d.idx), d.active_pct.is_some()));
    r.nets.retain(|entry| {
        let idx = entry.0;
        let valid = s.system.nets.iter().any(|(i, n)| {
            *i == idx
                && [n.rx_bps, n.tx_bps]
                    .iter()
                    .any(|m| m.validity.is_valid() && m.value.is_finite())
        });
        covered(Source::Net(idx), valid)
    });
    (r, coverage)
}

// The aggregate uses Busy for working and Pressure or Hot for trouble.
// Individual rules retain their original states, including both Saturated rules.
fn tone(source: Source) -> FleetTone {
    match source {
        Source::MemStall | Source::MemPressure | Source::SwapIn => FleetTone::Pressure,
        Source::CpuTemp | Source::GpuTemp(_) | Source::CpuThrottle | Source::GpuThrottle(_) => {
            FleetTone::Hot
        }
        Source::Cpu | Source::Gpu(_) | Source::Disk(_) | Source::Net(_) => FleetTone::Busy,
    }
}

fn priority(source: Source) -> u8 {
    match tone(source) {
        FleetTone::Pressure => 3,
        FleetTone::Hot => 2,
        _ => 1,
    }
}

// Keep evaluating every valid input so a late device can report trouble.
// Reserve coverage for the rules we send before filling space with quiet inputs.
fn limit_health(
    active: &mut smallvec::SmallVec<[Reason; 16]>,
    coverage: &mut Vec<(Source, Coverage)>,
    devices: &DeviceCatalog,
) {
    if active.len() <= MAX_HEALTH_ENTRIES && coverage.len() <= MAX_HEALTH_ENTRIES {
        return;
    }
    if active.len() > MAX_HEALTH_ENTRIES {
        active.sort_by_cached_key(|r| {
            let source = r.rule.source;
            let order = match source {
                Source::MemStall | Source::CpuTemp => 0,
                Source::MemPressure | Source::GpuTemp(_) => 1,
                Source::SwapIn | Source::CpuThrottle => 2,
                Source::GpuThrottle(_) => 3,
                _ => 4,
            };
            (
                Reverse(priority(source)),
                Reverse(r.for_ns),
                order,
                wire(source, devices).and_then(|(_, key)| key),
            )
        });
        active.truncate(MAX_HEALTH_ENTRIES);
        // CPU can have two active rules. Leave the extra coverage slot empty
        // rather than claim coverage for a rule that did not fit.
        let kept: FxHashSet<_> = active.iter().map(|r| r.rule.source).collect();
        coverage.retain(|(source, _)| kept.contains(source));
    } else {
        let live: FxHashSet<_> = active.iter().map(|r| r.rule.source).collect();
        coverage.sort_by_key(|(source, _)| !live.contains(source));
    }
    coverage.truncate(MAX_HEALTH_ENTRIES);
}

fn rule(reason: &Reason, s: &Snapshot) -> Option<FleetRule> {
    let (source, device_key) = wire(reason.rule.source, &s.devices)?;
    let value = match source {
        RuleSource::CpuThrottle | RuleSource::GpuThrottle => RuleValue::Flag(true),
        _ => RuleValue::Reading(reason.value),
    };
    Some(FleetRule {
        source,
        device_key,
        value,
        tone: match reason.rule.state {
            MachineState::Calm => FleetTone::Calm,
            MachineState::Busy => FleetTone::Busy,
            MachineState::Pressure => FleetTone::Pressure,
            MachineState::Hot => FleetTone::Hot,
            MachineState::Saturated => FleetTone::Saturated,
        },
        since_ns: s.published_ns - reason.for_ns,
    })
}

// A process sweep keeps the memory worker alive without requesting PSI or swap-in.
fn requested(d: &Demand, source: Source) -> bool {
    d.device_history
        || match source {
            Source::Cpu | Source::CpuTemp => {
                d.cpu != CpuDemand::Off || d.process_table || d.recording
            }
            Source::CpuThrottle => d.cpu != CpuDemand::Off,
            Source::MemPressure | Source::MemStall | Source::SwapIn => d.memory,
            Source::Gpu(_) | Source::GpuTemp(_) | Source::GpuThrottle(_) => {
                d.gpus || d.recording || (d.any_surface_visible && d.gpu_process)
            }
            Source::Disk(_) => d.disks || d.recording,
            Source::Net(_) => d.nets || d.recording,
        }
}

#[derive(Default)]
pub(super) struct Health {
    rules: StatusRules,
    state: Option<(Option<Source>, u64)>,
    live: Option<(FleetTone, u64)>,
    last: Option<u64>,
    paused: bool,
}

impl Health {
    // When fleet is hidden, advance only inputs still requested by other consumers.
    pub(super) fn step(
        &mut self,
        s: &Snapshot,
        background: Option<&Demand>,
    ) -> Option<Arc<FleetHealth>> {
        let now = s.published_ns;
        let paused = |source| {
            background.is_some_and(|d| !requested(d, source))
                || owner(source, &s.devices)
                    .is_some_and(|id| s.health.get(id).state == SourceState::Off)
        };
        let (reading, mut coverage) = inputs(s, paused);
        let mut active = self.rules.step_with_pauses(&reading, paused).active;
        limit_health(&mut active, &mut coverage, &s.devices);
        let elapsed = now.saturating_sub(self.last.replace(now).unwrap_or(now));
        let winner = active
            .iter()
            .map(|r| r.rule.source)
            .max_by_key(|s| priority(*s));
        let current = winner.map_or(FleetTone::Calm, tone);
        let (old, start) = self.state.unwrap_or((winner, now));
        // A consumer of another resource can keep sampling while this winner sleeps.
        // Preserve the clock unless a live rule takes over at the same or higher rank.
        let idle = match old {
            Some(source) => {
                paused(source) && winner.is_none_or(|live| priority(live) < priority(source))
            }
            None => {
                winner.is_none()
                    && coverage.is_empty()
                    && paused(Source::Cpu)
                    && paused(Source::MemPressure)
            }
        };
        let same = old.map(tone) == winner.map(tone);
        let since = if idle || (same && self.paused) {
            start.saturating_add(elapsed).min(now)
        } else if same && elapsed <= GAP_NS && start <= now {
            start
        } else {
            now
        };
        // The live tone can outlast the pause if the old rule clears on return.
        let live_since = match self.live {
            _ if same => since,
            Some((previous, at)) if previous == current && elapsed <= GAP_NS && at <= now => at,
            _ => now,
        };
        self.live = Some((current, live_since));
        self.paused = idle;
        self.state = Some(if idle {
            (old, since)
        } else {
            (winner, live_since)
        });
        background.is_none().then(|| {
            Arc::new(FleetHealth {
                tone: current,
                since_ns: live_since,
                rules: active.iter().filter_map(|r| rule(r, s)).collect(),
                coverage: coverage.into_iter().map(|(_, entry)| entry).collect(),
                window_complete: false,
                cpu_max_pct: None,
                gpu_max_pct: Arc::from([]),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tl_model::{system::Metric, time::BootId};

    const SEC: u64 = 1_000_000_000;

    fn running() -> Snapshot {
        let mut s = Snapshot::empty(BootId(1), 1);
        for id in [SourceId::Cpu, SourceId::Memory] {
            Arc::make_mut(&mut s.health).sources[id.index()].state = SourceState::Running;
        }
        s
    }

    #[test]
    fn busy_clock_advances_while_memory_trouble_is_paused() {
        for still_stalled in [false, true] {
            let mut s = running();
            let mut h = Health::default();
            let sys = Arc::make_mut(&mut s.system);
            sys.cpu.util_pct = Metric::valid(88.);
            sys.memory.psi_full_pct = Metric::valid(3.);
            for t in 0..=35 {
                s.published_ns = t * SEC;
                h.step(&s, None);
            }
            Arc::make_mut(&mut s.health).sources[SourceId::Memory.index()].state = SourceState::Off;
            for t in 36..=40 {
                s.published_ns = t * SEC;
                let f = h.step(&s, None).unwrap();
                assert_eq!(f.tone, FleetTone::Busy);
                assert_eq!(f.since_ns, 36 * SEC);
            }
            Arc::make_mut(&mut s.health).sources[SourceId::Memory.index()].state =
                SourceState::Running;
            if !still_stalled {
                Arc::make_mut(&mut s.system).memory.psi_full_pct = Metric::valid(0.);
            }
            s.published_ns = 41 * SEC;
            let f = h.step(&s, None).unwrap();
            if still_stalled {
                assert_eq!(f.tone, FleetTone::Pressure);
                assert_eq!(f.since_ns, 6 * SEC);
            } else {
                assert_eq!(f.tone, FleetTone::Busy);
                assert_eq!(f.since_ns, 36 * SEC);
            }
        }
    }

    #[test]
    fn oversized_inventory_keeps_late_trouble_and_its_coverage() {
        use tl_model::{
            devices::{DeviceEntry, DeviceIdentity},
            ids::DeviceIdx,
        };
        let mut s = running();
        let mut h = Health::default();
        Arc::make_mut(&mut s.health).sources[SourceId::GpuDrm.index()].state = SourceState::Running;
        let last = MAX_HEALTH_ENTRIES as u16;
        Arc::make_mut(&mut s.devices).entries = (0..=last)
            .map(|i| {
                let key: Arc<str> = format!("gpu:{i}").into();
                DeviceEntry {
                    idx: DeviceIdx(i),
                    identity: DeviceIdentity::Gpu {
                        uuid: [0; 16],
                        pci_bus_id: key.clone(),
                    },
                    generation: 0,
                    display_name: key.clone(),
                    present: true,
                    parent: None,
                    persistent_key: key,
                    net_kind: None,
                    hot_c: None,
                }
            })
            .collect();
        let sys = Arc::make_mut(&mut s.system);
        sys.cpu.util_pct = Metric::valid(96.);
        sys.gpus = (0..=last)
            .map(|i| {
                let mut g = crate::workers::gpu_drm::amd_totals(&Default::default(), &[]);
                g.device = DeviceIdx(i);
                g.util_pct = Metric::valid(90.);
                g.throttling = Metric::valid(i == last);
                (g.device, g)
            })
            .collect();
        let key = s
            .devices
            .get(DeviceIdx(last))
            .unwrap()
            .persistent_key
            .clone();
        for t in 0..=60 {
            s.published_ns = t * SEC;
            let f = h.step(&s, None).unwrap();
            assert_eq!(f.tone, FleetTone::Hot);
            assert!(f.coverage.len() <= MAX_HEALTH_ENTRIES);
            assert!(f.rules.iter().any(
                |r| r.source == RuleSource::GpuThrottle && r.device_key.as_ref() == Some(&key)
            ));
            assert!(
                f.rules
                    .iter()
                    .all(|r| f.coverage.contains(&(r.source, r.device_key.clone())))
            );
            if t >= 30 {
                assert_eq!(f.rules.len(), MAX_HEALTH_ENTRIES);
            }
        }
        Arc::make_mut(&mut s.system).memory.psi_full_pct = Metric::valid(3.);
        s.published_ns += SEC;
        let f = h.step(&s, None).unwrap();
        assert_eq!(f.tone, FleetTone::Pressure);
        assert_eq!(f.rules[0].source, RuleSource::MemStall);
        assert!(f.coverage.contains(&(RuleSource::MemStall, None)));
    }

    #[test]
    fn memory_only_demand_freezes_the_cpu_state_clock() {
        let mut s = running();
        let mut h = Health::default();
        let sys = Arc::make_mut(&mut s.system);
        sys.cpu.util_pct = Metric::valid(88.);
        sys.memory.psi_some_pct = Metric::valid(0.);
        for t in 0..=35 {
            s.published_ns = t * SEC;
            h.step(&s, None);
        }
        let memory = Demand {
            memory: true,
            ..Default::default()
        };
        for t in 36..=3634 {
            s.published_ns = t * SEC;
            assert!(h.step(&s, Some(&memory)).is_none());
        }
        s.published_ns = 3635 * SEC;
        let f = h.step(&s, None).unwrap();
        assert_eq!(f.tone, FleetTone::Busy);
        assert_eq!(f.since_ns, 3630 * SEC);
        assert_eq!(f.rules[0].since_ns, 3600 * SEC);
    }

    #[test]
    fn trouble_beats_both_cpu_rules_and_missing_sensors_are_uncovered() {
        let mut s = running();
        let mut h = Health::default();
        Arc::make_mut(&mut s.system).cpu.util_pct = Metric::valid(96.);
        for t in 0..=60 {
            s.published_ns = t * SEC;
            let f = h.step(&s, None).unwrap();
            assert_eq!(
                f.tone,
                if t < 30 {
                    FleetTone::Calm
                } else {
                    FleetTone::Busy
                }
            );
            assert_eq!(&*f.coverage, &[(RuleSource::Cpu, None)]);
            if t == 60 {
                assert_eq!(f.since_ns, 30 * SEC);
                assert_eq!(f.rules.len(), 2);
                assert_eq!(f.rules[0].tone, FleetTone::Saturated);
                assert_eq!(f.rules[0].since_ns, 0);
            }
        }
        s.published_ns += SEC;
        Arc::make_mut(&mut s.system).cpu.throttling = Metric::valid(true);
        let f = h.step(&s, None).unwrap();
        assert_eq!(f.tone, FleetTone::Hot);
        assert_eq!(f.rules[2].value, RuleValue::Flag(true));
        s.published_ns += SEC;
        Arc::make_mut(&mut s.system).memory.psi_some_pct = Metric::valid(6.);
        let f = h.step(&s, None).unwrap();
        assert_eq!(f.tone, FleetTone::Pressure);
        assert_eq!(f.rules.len(), 4);
        s.published_ns += GAP_NS + 1;
        let f = h.step(&s, None).unwrap();
        assert_eq!(f.since_ns, s.published_ns);
        assert_eq!(f.rules.len(), 2);
        assert!(!f.window_complete);
    }

    #[test]
    fn memory_stall_alone_is_trouble_and_stale_data_is_uncovered() {
        let mut s = running();
        let mut h = Health::default();
        Arc::make_mut(&mut s.system).memory.psi_full_pct = Metric::valid(2.5);
        let f = h.step(&s, None).unwrap();
        assert_eq!(f.tone, FleetTone::Pressure);
        assert_eq!(f.rules[0].source, RuleSource::MemStall);
        assert_eq!(f.rules[0].value, RuleValue::Reading(2.5));
        Arc::make_mut(&mut s.health).sources[SourceId::Memory.index()].state = SourceState::Stale;
        let f = h.step(&s, None).unwrap();
        assert!(f.rules.is_empty() && f.coverage.is_empty());
    }
}
