//! Unit coverage expires on the client even when the host stops sending frames.
use super::SnapshotHub;
use gpui_kit::{App, Context, EventEmitter, Task};
use std::time::{Duration, Instant};
use tl_model::{fleet::FleetUnit, snapshot::Snapshot};

#[derive(Debug, PartialEq, Eq)]
pub enum UnitCoverage<'a> {
    Unknown,
    Known {
        total: u32,
        active: &'a [FleetUnit],
        more: u32,
    },
}

impl UnitCoverage<'_> {
    pub fn no_running_workload(&self) -> bool {
        matches!(self, Self::Known { total: 0, .. })
    }
}

/// Read coverage again even if no snapshot arrived.
pub struct UnitsExpired;
impl EventEmitter<UnitsExpired> for SnapshotHub {}

pub(super) struct Expiry {
    deadline: Instant,
    _timer: Task<()>,
}

impl SnapshotHub {
    /// Reject frames still in flight for the previous filters. A timestamp alone
    /// cannot identify which filters the engine applied to a shared listing.
    pub fn expect_unit_filters(
        &mut self,
        request: &tl_model::fleet::FleetDemand,
        cx: &mut Context<Self>,
    ) {
        if self.unit_filters != request.workload_units {
            self.unit_filters = request.workload_units.clone();
            if self.unit_expiry.take().is_some() {
                cx.emit(UnitsExpired);
            }
        }
    }

    pub fn unit_coverage(&self, cx: &App) -> UnitCoverage<'_> {
        if !self.session_current()
            || !self.client.capabilities().fleet_units_v1()
            || self
                .unit_expiry
                .as_ref()
                .is_none_or(|e| cx.background_executor().now() >= e.deadline)
        {
            return UnitCoverage::Unknown;
        }
        let Some(units) = self.current.fleet.as_ref().and_then(|f| f.units.as_ref()) else {
            return UnitCoverage::Unknown;
        };
        let Some(total) = units.total_matches else {
            return UnitCoverage::Unknown;
        };
        let Some(more) = total.checked_sub(units.active.len() as u32) else {
            return UnitCoverage::Unknown;
        };
        UnitCoverage::Known {
            total,
            active: &units.active,
            more,
        }
    }

    pub(super) fn schedule_units(
        &mut self,
        next: &Snapshot,
        reset: bool,
        prior_now: u64,
        cx: &mut Context<Self>,
    ) {
        let Some((fleet, units)) = next
            .fleet
            .as_ref()
            .and_then(|f| Some((f, f.units.as_ref()?)))
        else {
            self.unit_expiry = None;
            return;
        };
        if units.workload_units != self.unit_filters
            || units.total_matches.is_none()
            || !self.client.capabilities().fleet_units_v1()
        {
            self.unit_expiry = None;
            return;
        }
        let now = cx.background_executor().now();
        // The fleet and unit samples may have spent time in transit together.
        let age = if units.sample_ns <= fleet.sample_ns {
            self.now_ns().max(prior_now).max(fleet.sample_ns) - units.sample_ns
        } else {
            u64::MAX
        };
        let deadline = now + Duration::from_secs(10).saturating_sub(Duration::from_nanos(age));
        if !reset
            && self.current.fleet.as_ref().is_some_and(|old| {
                old.engine_instance == fleet.engine_instance
                    && old.machine_id == fleet.machine_id
                    && old.boot_id == fleet.boot_id
                    && old
                        .units
                        .as_ref()
                        .is_some_and(|u| u.sample_ns == units.sample_ns)
            })
            && self
                .unit_expiry
                .as_ref()
                .is_some_and(|e| e.deadline <= deadline)
        {
            return;
        }
        let timer = cx.background_executor().timer(deadline - now);
        self.unit_expiry = Some(Expiry {
            deadline,
            _timer: cx.spawn(async move |this, cx| {
                timer.await;
                let _ = this.update(cx, |_, cx| cx.emit(UnitsExpired));
            }),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{AppContext, TestAppContext};
    use std::{cell::Cell, rc::Rc, sync::Arc};
    use tl_model::{
        fleet::{FleetSnapshot, FleetUnits},
        remote_proto::Capabilities,
        snapshot::ComponentHeader,
    };
    use tl_ui_testkit::fake_engine::FakeEngine;

    const SEC: u64 = 1_000_000_000;

    fn publish(engine: &FakeEngine, sample: u64, stamp: u64, total: Option<u32>) {
        engine.publish_with(|s| {
            s.published_ns = sample * SEC;
            let active = (0..total.unwrap_or_default().min(8))
                .map(|i| FleetUnit {
                    name: format!("job-{i}.service").into(),
                    slice: "builds.slice".into(),
                    active_since_ns: stamp * SEC,
                    cpu_time_ns: None,
                })
                .collect();
            s.fleet = Some(Arc::new(FleetSnapshot {
                header: ComponentHeader {
                    version: s.sequence,
                    ..Default::default()
                },
                engine_instance: 1,
                machine_id: "home".into(),
                boot_id: s.boot_id,
                sample_ns: sample * SEC,
                cpu_pct: None,
                ram_total_bytes: None,
                ram_used_bytes: None,
                ram_available_bytes: None,
                installed_count: None,
                inventory_complete: false,
                devices: Arc::default(),
                health: None,
                units: Some(Arc::new(FleetUnits {
                    workload_units: tl_model::fleet::FleetDemand::default().workload_units,
                    sample_ns: stamp * SEC,
                    total_matches: total,
                    active,
                })),
            }));
        });
    }

    #[gpui_kit::test]
    fn delayed_zero_is_already_unknown_at_receipt(cx: &mut TestAppContext) {
        let engine = FakeEngine::new();
        engine.set_capabilities(Capabilities::ALL);
        let hub = cx.new(|cx| SnapshotHub::new_remote(engine.clone(), cx));
        engine.publish_with(|s| s.published_ns = 100 * SEC);
        cx.run_until_parked();
        hub.read_with(cx, |h, _| h.clock().shift_local(20 * SEC as i64));
        publish(&engine, 105, 105, Some(0));
        cx.run_until_parked();
        hub.read_with(cx, |h, cx| {
            assert_eq!(h.unit_coverage(cx), UnitCoverage::Unknown);
        });
    }

    #[gpui_kit::test]
    fn repeated_samples_cannot_extend_coverage(cx: &mut TestAppContext) {
        let engine = FakeEngine::new();
        engine.set_capabilities(Capabilities::ALL);
        let hub = cx.new(|cx| SnapshotHub::new_remote(engine.clone(), cx));
        let expired = Rc::new(Cell::new(0));
        let count = expired.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&hub, move |_, _: &UnitsExpired, _| {
                count.set(count.get() + 1)
            })
        });
        publish(&engine, 100, 100, Some(0));
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(9));
        publish(&engine, 108, 100, Some(0));
        cx.run_until_parked();
        hub.read_with(cx, |h, cx| {
            assert!(h.unit_coverage(cx).no_running_workload())
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(expired.get(), 1);
        hub.read_with(cx, |h, cx| {
            assert_eq!(h.unit_coverage(cx), UnitCoverage::Unknown)
        });
        publish(&engine, 110, 108, Some(11));
        cx.run_until_parked();
        hub.read_with(cx, |h, cx| {
            let UnitCoverage::Known {
                total,
                active,
                more,
            } = h.unit_coverage(cx)
            else {
                panic!("missing units")
            };
            assert_eq!((total, active.len(), more), (11, 8, 3));
            assert_eq!(&*active[0].name, "job-0.service");
        });
        cx.executor().advance_clock(Duration::from_secs(8));
        cx.run_until_parked();
        assert_eq!(expired.get(), 2);
        for (sample, stamp, total) in [(120, 110, Some(0)), (121, 121, None), (122, 123, Some(0))] {
            publish(&engine, sample, stamp, total);
            cx.run_until_parked();
            hub.read_with(cx, |h, cx| {
                assert_eq!(h.unit_coverage(cx), UnitCoverage::Unknown)
            });
        }
    }
}
