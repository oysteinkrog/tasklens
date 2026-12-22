//! One ring per engine. Only the warm-up clock belongs to a session.

use std::collections::VecDeque;
use std::sync::Arc;
use tl_model::fleet::{FleetDemand, FleetSnapshot, MAX_GPUS, MAX_MINUTES};
use tl_status::GAP_NS;

const MINUTE: u64 = 60_000_000_000;
const HORIZON: u64 = MAX_MINUTES as u64 * MINUTE;
type Load = (Arc<str>, Option<f32>);

struct Slot {
    at: u64,
    cpu: Option<f32>,
    complete: bool,
    gpus: smallvec::SmallVec<[Load; MAX_GPUS]>,
}

#[derive(Default)]
pub(super) struct Activity(VecDeque<Slot>);

impl Activity {
    pub(super) fn push(&mut self, f: &FleetSnapshot) {
        if self
            .0
            .back()
            .is_some_and(|last| f.sample_ns < last.at || f.sample_ns - last.at > GAP_NS)
        {
            self.0.clear();
        }
        // A 1 Hz timer can fire early. Keep the last sample at or before the
        // boundary to prove coverage, even when the hour spans more than 3,601 ticks.
        if let Some(start) = f.sample_ns.checked_sub(HORIZON) {
            while self.0.get(1).is_some_and(|next| next.at <= start) {
                self.0.pop_front();
            }
        }
        self.0.push_back(Slot {
            at: f.sample_ns,
            cpu: f.cpu_pct,
            complete: f.inventory_complete,
            gpus: f
                .devices
                .iter()
                .map(|g| (g.key.clone(), g.utilization_pct))
                .collect(),
        });
    }

    fn maxima(&self, start: u64, f: &mut FleetSnapshot) {
        let Some(health) = &mut f.health else { return };
        let health = Arc::make_mut(health);
        if self.0.front().is_none_or(|oldest| oldest.at > start) {
            return;
        }
        let mut cpu = 0_f32;
        let mut gpus: Vec<_> = f
            .devices
            .iter()
            .map(|g| (g.key.clone(), Some(0_f32)))
            .collect();
        for slot in self.0.iter().rev().take_while(|slot| slot.at > start) {
            let Some(load) = slot.cpu else { return };
            cpu = cpu.max(load);
            if !slot.complete || slot.gpus.len() != gpus.len() {
                return;
            }
            // Fleet samples are sorted by persistent key. Replacing a card breaks coverage.
            for ((key, value), (expected, peak)) in slot.gpus.iter().zip(&mut gpus) {
                let Some(load) = value else { return };
                if key != expected {
                    return;
                }
                *peak = Some(peak.unwrap_or_default().max(*load));
            }
        }
        health.cpu_max_pct = Some(cpu);
        health.gpu_max_pct = gpus.into();
        health.window_complete = true;
    }
}

#[derive(Default)]
pub(crate) struct Window {
    request: Option<(u8, u64)>,
    pub(super) units: super::units::Projection,
    pub(crate) sample: Option<Arc<FleetSnapshot>>,
}

impl Window {
    pub(super) fn update(
        &mut self,
        request: Option<&FleetDemand>,
        base: Option<&Arc<FleetSnapshot>>,
        now: u64,
        ring: &Activity,
    ) {
        let (Some(d), Some(base)) = (request, base) else {
            *self = Self::default();
            return;
        };
        let minutes = d.for_minutes;
        if self
            .request
            .is_none_or(|(m, since)| m != minutes || since > now)
        {
            self.request = Some((minutes, now));
            self.sample = None;
        }
        if self
            .sample
            .as_ref()
            .is_some_and(|old| old.header.version == base.header.version)
        {
            return;
        }
        let mut sample = base.clone();
        if let Some(start) = base.sample_ns.checked_sub(u64::from(minutes) * MINUTE)
            && self.request.is_some_and(|(_, since)| since <= start)
        {
            ring.maxima(start, Arc::make_mut(&mut sample));
        }
        self.sample = Some(sample);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reducer::fleet::{health::Health, host_identity, sample};
    use tl_model::{
        fleet::{FleetGpu, MemoryKind},
        ids::DeviceIdx,
        snapshot::Snapshot,
        time::BootId,
    };

    const SEC: u64 = 1_000_000_000;

    fn fixture() -> FleetSnapshot {
        let s = Snapshot::empty(BootId(1), 1);
        let mut f = sample(&s, Some(0), &host_identity(s.boot_id));
        f.health = Health::default().step(&s, None);
        f.cpu_pct = Some(12.);
        f
    }

    fn tick(ring: &mut Activity, f: &mut FleetSnapshot, second: u64) {
        f.sample_ns = second * SEC;
        f.header.version = second;
        ring.push(f);
    }

    #[test]
    fn uneven_ticks_keep_the_boundary_but_exclude_its_load() {
        let mut ring = Activity::default();
        let mut f = fixture();
        for t in 0..=3602 {
            f.cpu_pct = Some(match t {
                0 => 99.,
                1 => 85.,
                _ => 12.,
            });
            f.sample_ns = t * SEC;
            if t > 3600 {
                f.sample_ns -= SEC / 4;
            }
            ring.push(&f);
            if t >= 3600 {
                let mut out = f.clone();
                ring.maxima(f.sample_ns - HORIZON, &mut out);
                let h = out.health.unwrap();
                assert!(h.window_complete);
                assert_eq!(h.cpu_max_pct, Some(if t == 3602 { 12. } else { 85. }));
                assert_eq!(ring.0.front().unwrap().at, if t == 3602 { SEC } else { 0 });
            }
        }
    }

    #[test]
    fn exact_endpoints_session_warmup_and_gap() {
        let mut ring = Activity::default();
        let mut f = fixture();
        let mut first = Window::default();
        let mut late = Window::default();
        let mut demand = FleetDemand {
            for_minutes: 1,
            ..Default::default()
        };
        for t in 0..=121 {
            f.cpu_pct = Some(match t {
                0 => 99.,
                60 => 26.,
                _ => 12.,
            });
            tick(&mut ring, &mut f, t);
            let base = Arc::new(f.clone());
            first.update(Some(&demand), Some(&base), f.sample_ns, &ring);
            let h = first.sample.as_ref().unwrap().health.as_ref().unwrap();
            assert_eq!(h.window_complete, t >= 60);
            assert_eq!(
                h.cpu_max_pct,
                match t {
                    0..60 => None,
                    60..120 => Some(26.),
                    _ => Some(12.),
                }
            );
            if t >= 40 {
                late.update(Some(&demand), Some(&base), f.sample_ns, &ring);
                assert_eq!(
                    late.sample
                        .as_ref()
                        .unwrap()
                        .health
                        .as_ref()
                        .unwrap()
                        .window_complete,
                    t >= 100
                );
            }
        }
        late.update(None, None, f.sample_ns, &ring);
        demand.for_minutes = 2;
        for t in 125..=245 {
            tick(&mut ring, &mut f, t);
            let base = Arc::new(f.clone());
            for window in [&mut first, &mut late] {
                window.update(Some(&demand), Some(&base), f.sample_ns, &ring);
                assert_eq!(
                    window
                        .sample
                        .as_ref()
                        .unwrap()
                        .health
                        .as_ref()
                        .unwrap()
                        .window_complete,
                    t == 245
                );
            }
        }
    }

    #[test]
    fn missing_gpu_invalidates_the_interval_and_ring_wraps() {
        let mut f = fixture();
        f.installed_count = Some(1);
        f.devices = Arc::from([FleetGpu {
            key: "card".into(),
            index: DeviceIdx(0),
            label: "GPU".into(),
            utilization_pct: Some(50.),
            memory_kind: MemoryKind::Unknown,
            vram_total_bytes: None,
            vram_used_bytes: None,
        }]);
        let mut ring = Activity::default();
        for t in 0..=3602 {
            Arc::make_mut(&mut f.devices)[0].utilization_pct = match t {
                2 => None,
                3 => Some(73.),
                _ => Some(1.),
            };
            tick(&mut ring, &mut f, t);
            if t >= 3600 {
                let mut out = f.clone();
                ring.maxima(f.sample_ns - 60 * MINUTE, &mut out);
                let h = out.health.unwrap();
                assert_eq!(h.window_complete, t == 3602);
                if h.window_complete {
                    assert_eq!(h.gpu_max_pct[0].1, Some(73.));
                }
            }
        }
        assert_eq!(ring.0.len(), 3601);
        tick(&mut ring, &mut f, 3606);
        ring.maxima(f.sample_ns - MINUTE, &mut f);
        assert!(!f.health.unwrap().window_complete);
    }
}
