//! Scripted hosts for fleet UI tests and frame measurements.
use gpui_kit::{Entity, TestAppContext};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tl_model::{
    client::EngineClient, fleet::FleetSnapshot, remote_proto::Capabilities,
    snapshot::ComponentHeader,
};
use tl_ui_base::{
    app_env::AppEnv,
    fleet::FleetList,
    host::HostRegistry,
    hosts_api::{HostLinkStatus, HostsApi},
};
use tl_ui_settings::settings::{HostEntry, Settings};
use tl_ui_testkit::fake_engine::FakeEngine;

use crate::PageHost;

#[derive(Clone)]
pub struct FakeFleet {
    engines: Arc<Mutex<Vec<Arc<FakeEngine>>>>,
    links: Arc<Mutex<Vec<HostLinkStatus>>>,
}

fn engine() -> Arc<FakeEngine> {
    let e = FakeEngine::new();
    e.set_capabilities(Capabilities::ALL);
    e
}

impl FakeFleet {
    /// Index zero is local. The other indices stay fixed across settings edits.
    pub fn new(count: usize) -> Self {
        assert!(count > 0);
        Self {
            engines: Arc::new(Mutex::new((0..count).map(|_| engine()).collect())),
            links: Arc::new(Mutex::new(vec![HostLinkStatus::Connected; count])),
        }
    }

    pub fn engine(&self, index: usize) -> Arc<FakeEngine> {
        self.engines.lock().expect("fake fleet lock")[index].clone()
    }

    pub fn link(&self, index: usize, status: HostLinkStatus) {
        assert_ne!(index, 0, "only remote hosts use HostsApi");
        self.links.lock().expect("fake fleet lock")[index] = status;
    }

    /// The caller sets readings and engine identity. Each publish advances the part version.
    pub fn publish(&self, index: usize, sample_ns: u64, edit: impl FnOnce(&mut FleetSnapshot)) {
        self.engine(index).publish_with(|s| {
            let mut part = FleetSnapshot {
                header: ComponentHeader {
                    version: s.sequence,
                    ..Default::default()
                },
                engine_instance: 1,
                machine_id: format!("machine-{index}").into(),
                boot_id: s.boot_id,
                sample_ns,
                cpu_pct: None,
                ram_total_bytes: None,
                ram_used_bytes: None,
                ram_available_bytes: None,
                installed_count: Some(0),
                inventory_complete: true,
                devices: Arc::default(),
                health: None,
                units: None,
            };
            edit(&mut part);
            s.boot_id = part.boot_id;
            s.published_ns = part.sample_ns;
            s.fleet = Some(Arc::new(part));
        });
    }

    pub fn settings(&self) -> Settings {
        Settings {
            hosts: (1..self.links.lock().expect("fake fleet lock").len())
                .map(|i| HostEntry {
                    id: format!("{i:032x}"),
                    group: None,
                    name: format!("host-{i}"),
                    target: format!("host-{i}"),
                    enabled: true,
                })
                .collect(),
            ..Default::default()
        }
    }

    pub fn api(&self) -> HostsApi {
        let names = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        let targets = Mutex::new(HashMap::new());
        let connected = names.clone();
        let removed = names.clone();
        let reconnect = names.clone();
        let fleet = self.clone();
        let replacements = self.engines.clone();
        let links = self.links.clone();
        HostsApi {
            connect: Arc::new(move |entry| {
                let i = usize::from_str_radix(&entry.id, 16).map_err(|e| e.to_string())?;
                if targets
                    .lock()
                    .expect("fake targets")
                    .insert(i, entry.target.clone())
                    .is_some_and(|old| old != entry.target)
                {
                    fleet.engines.lock().expect("fake fleet lock")[i] = engine();
                    fleet.link(i, HostLinkStatus::Connecting);
                }
                connected
                    .lock()
                    .expect("fake fleet lock")
                    .insert(entry.name.clone(), i);
                Ok(fleet.engine(i) as Arc<dyn EngineClient>)
            }),
            reconnect: Arc::new(move |name| {
                let i = reconnect.lock().expect("fake fleet lock")[name];
                let next = engine();
                replacements.lock().expect("fake fleet lock")[i] = next.clone();
                Ok(next)
            }),
            status: Arc::new(move |name| {
                let i = *names.lock().expect("fake fleet lock").get(name)?;
                Some(links.lock().expect("fake fleet lock")[i].clone())
            }),
            remove: Arc::new(move |name| {
                removed
                    .lock()
                    .expect("fake fleet lock")
                    .remove(name)
                    .is_some()
            }),
            sync: Arc::new(|_| Vec::new()),
            test: Arc::new(|_| panic!("fleet fixtures do not open SSH connections")),
        }
    }

    pub fn install(&self, cx: &mut TestAppContext) -> Entity<FleetList> {
        let mut env = AppEnv::test();
        env.hosts = Some(self.api());
        PageHost::install_with(cx, self.engine(0), self.settings(), Default::default(), env);
        cx.update(HostRegistry::fleet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        time::Duration,
    };
    use tl_model::{
        fleet::{
            FleetDemand, FleetHealth, FleetRule, FleetTone, FleetUnits, RuleSource, RuleValue,
        },
        remote_proto::BootPrefix,
    };
    use tl_ui_base::{
        fleet::{FleetChange, FleetEvent, Tone},
        settings_global::TlSettings,
    };

    const SEC: u64 = 1_000_000_000;
    fn advance(cx: &mut TestAppContext, millis: u64) {
        cx.executor().advance_clock(Duration::from_millis(millis));
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn raw_crossing_and_expiry_without_rendering_unchanged_samples(cx: &mut TestAppContext) {
        let fleet = FakeFleet::new(15);
        let list = fleet.install(cx);
        let state = list.read_with(cx, |l, _| l.entries[1].state.clone());
        let publish = |t, pct| {
            fleet.publish(1, t, |f| {
                f.cpu_pct = Some(pct);
                f.units = Some(Arc::new(FleetUnits {
                    workload_units: FleetDemand::default().workload_units,
                    sample_ns: 100 * SEC,
                    total_matches: Some(0),
                    active: Arc::default(),
                }));
            })
        };
        publish(100 * SEC, 19.99);
        cx.run_until_parked();
        let calls = Rc::new(Cell::new(0));
        let count = calls.clone();
        let events = Rc::new(RefCell::new(Vec::new()));
        let log = events.clone();
        let _watch = cx.update(|cx| cx.observe(&state, move |_, _| count.set(count.get() + 1)));
        let _sub = cx.update(|cx| {
            cx.subscribe(&state, move |s, e: &FleetEvent, cx| {
                log.borrow_mut().push((*e, s.read(cx).cpu_pct))
            })
        });
        publish(101 * SEC, 20.01);
        cx.run_until_parked();
        publish(102 * SEC, 20.01);
        cx.run_until_parked();
        assert_eq!(calls.get(), 0);
        assert_eq!(&*events.borrow(), &[(FleetEvent::Sample, Some(20.01)); 2]);
        state.read_with(cx, |s, _| assert!(s.unit_coverage().no_running_workload()));
        advance(cx, 10_000);
        assert_eq!(events.borrow().last().unwrap().0, FleetEvent::Freshness);
        assert_eq!(calls.get(), 1);
        state.read_with(cx, |s, _| assert_eq!(s.unit_count, None));
    }

    #[gpui_kit::test]
    fn silent_connected_host_expires_once_without_unit_coverage(cx: &mut TestAppContext) {
        let fleet = FakeFleet::new(2);
        let list = fleet.install(cx);
        let state = list.read_with(cx, |l, _| l.entries[1].state.clone());
        cx.update(|cx| TlSettings::update(cx, |d| d.settings.fleet.low_activity.for_minutes = 1));
        let send = |stamp| fleet.publish(1, stamp, |f| f.cpu_pct = Some(12.));
        send(100 * SEC);
        cx.run_until_parked();
        let expired = Rc::new(Cell::new(0));
        let count = expired.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&state, move |_, event: &FleetEvent, _| {
                if *event == FleetEvent::Freshness {
                    count.set(count.get() + 1);
                }
            })
        });
        advance(cx, 30_000);
        send(130 * SEC);
        cx.run_until_parked();
        advance(cx, 30_000);
        send(130 * SEC);
        cx.run_until_parked();
        advance(cx, 29_999);
        assert_eq!(expired.get(), 0);
        state.read_with(cx, |s, _| {
            assert!(s.received_at.is_some());
            assert!(s.unit_count.is_none());
        });
        advance(cx, 1);
        assert_eq!(expired.get(), 1);
        state.read_with(cx, |s, _| {
            assert_eq!(s.link, HostLinkStatus::Connected);
            assert!(s.received_at.is_none());
            assert_eq!(s.display().cpu, Some(12));
        });
        advance(cx, 60_000);
        assert_eq!(expired.get(), 1);
        send(220 * SEC);
        cx.run_until_parked();
        state.read_with(cx, |s, _| assert!(s.received_at.is_some()));
    }

    #[gpui_kit::test]
    fn registry_changes_rebind_and_release_subscriptions(cx: &mut TestAppContext) {
        let fleet = FakeFleet::new(3);
        let list = fleet.install(cx);
        let changes = Rc::new(RefCell::new(Vec::new()));
        let log = changes.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&list, move |_, event: &FleetChange, _| {
                log.borrow_mut().push(event.clone())
            })
        });
        let (id, state) = list.read_with(cx, |l, _| {
            (l.entries[1].id.clone(), l.entries[1].state.clone())
        });
        cx.update(|cx| {
            TlSettings::update(cx, |d| {
                d.settings.hosts[0].name = "renamed".into();
                d.settings.hosts.swap(0, 1);
            });
            HostRegistry::sync(cx);
            assert!(HostRegistry::reconnect("renamed", cx));
        });
        list.read_with(cx, |l, _| assert_eq!(l.entries[2].state, state));
        fleet.publish(1, SEC, |f| f.cpu_pct = Some(18.));
        cx.run_until_parked();
        state.read_with(cx, |s, _| assert_eq!(s.cpu_pct, Some(18.)));
        let retained = cx.update(|cx| HostRegistry::tabs(cx)[2].host.clone());
        cx.update(|cx| {
            TlSettings::update(cx, |d| d.settings.hosts[1].enabled = false);
            HostRegistry::sync(cx);
        });
        fleet.publish(1, 2 * SEC, |f| f.cpu_pct = Some(87.));
        cx.run_until_parked();
        retained.hub().unwrap().read_with(cx, |h, _| {
            assert_eq!(h.current().fleet.as_ref().unwrap().cpu_pct, Some(87.))
        });
        state.read_with(cx, |s, _| assert_eq!(s.cpu_pct, Some(18.)));
        cx.update(|cx| {
            TlSettings::update(cx, |d| d.settings.hosts[1].enabled = true);
            HostRegistry::sync(cx);
        });
        assert_eq!(
            &*changes.borrow(),
            &[
                FleetChange::Renamed(id.clone()),
                FleetChange::Removed(id.clone()),
                FleetChange::Added(id)
            ]
        );
    }

    #[gpui_kit::test]
    fn changing_destination_clears_readings_before_first_frame(cx: &mut TestAppContext) {
        let fleet = FakeFleet::new(2);
        let list = fleet.install(cx);
        let state = list.read_with(cx, |l, _| l.entries[1].state.clone());
        fleet.publish(1, SEC, |f| {
            f.cpu_pct = Some(82.);
            f.health = Some(Arc::new(FleetHealth {
                tone: FleetTone::Calm,
                since_ns: 0,
                window_complete: true,
                coverage: Arc::default(),
                rules: Arc::default(),
                cpu_max_pct: Some(82.),
                gpu_max_pct: Arc::default(),
            }));
        });
        cx.run_until_parked();
        fleet.link(1, HostLinkStatus::Failed("old target".into()));
        advance(cx, 500);
        cx.update(|cx| assert!(HostRegistry::reconnect("host-1", cx)));
        state.read_with(cx, |s, _| {
            assert_eq!(s.display().tone, Tone::Offline);
            assert_eq!(s.cpu_pct, Some(82.));
            assert!(s.health().is_some() && s.gpu.is_some());
        });
        cx.update(|cx| {
            TlSettings::update(cx, |d| d.settings.hosts[0].target = "other".into());
            assert!(HostRegistry::sync(cx));
        });
        list.read_with(cx, |l, _| assert_eq!(l.entries[1].state, state));
        state.read_with(cx, |s, _| {
            assert_eq!(s.display().tone, Tone::Connecting);
            assert!(s.failure.is_none() && s.display().failure.is_none());
            assert!(s.sample.is_none() && s.health().is_none() && s.gpu.is_none());
            assert!(s.cpu_pct.is_none() && s.display().cpu.is_none());
        });
        fleet.link(1, HostLinkStatus::Connected);
        fleet.publish(1, SEC, |f| f.cpu_pct = Some(7.));
        cx.run_until_parked();
        state.read_with(cx, |s, _| assert_eq!(s.cpu_pct, Some(7.)));
    }

    #[gpui_kit::test]
    fn failures_survive_retries_and_restart_replaces_readings(cx: &mut TestAppContext) {
        let fleet = FakeFleet::new(2);
        let list = fleet.install(cx);
        let state = list.read_with(cx, |l, _| l.entries[1].state.clone());
        fleet.publish(1, 100 * SEC, |f| {
            f.cpu_pct = Some(99.);
            f.health = Some(Arc::new(FleetHealth {
                tone: FleetTone::Saturated,
                since_ns: 0,
                window_complete: true,
                coverage: Arc::default(),
                cpu_max_pct: Some(99.),
                gpu_max_pct: Arc::default(),
                rules: [
                    (RuleSource::Cpu, 0),
                    (RuleSource::CpuTemp, 2),
                    (RuleSource::MemStall, 7),
                    (RuleSource::SwapIn, 5),
                ]
                .map(|(source, t)| FleetRule {
                    source,
                    device_key: None,
                    tone: FleetTone::Saturated,
                    value: RuleValue::Reading(99.),
                    since_ns: t * SEC,
                })
                .into(),
            }));
        });
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert_eq!(s.display().tone, Tone::Memory);
            assert_eq!(s.display().reason, Some((RuleSource::SwapIn, None)));
        });
        fleet.engine(1).bump_generation();
        fleet.link(1, HostLinkStatus::Failed("offline".into()));
        advance(cx, 500);
        fleet.link(1, HostLinkStatus::Connecting);
        advance(cx, 10_000);
        state.read_with(cx, |s, _| {
            assert_eq!(s.display().tone, Tone::Offline);
            assert_eq!(s.display().elapsed_secs, 10);
            assert_eq!(s.cpu_pct, Some(99.));
        });
        fleet.link(1, HostLinkStatus::Connected);
        advance(cx, 500);
        state.read_with(cx, |s, _| assert_eq!(s.display().tone, Tone::Offline));
        let samples = Rc::new(Cell::new(0));
        let seen = samples.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&state, move |_, event: &FleetEvent, _| {
                if *event == FleetEvent::Sample {
                    seen.set(seen.get() + 1);
                }
            })
        });
        fleet.publish(1, SEC, |f| f.engine_instance = 2);
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert_eq!(samples.get(), 1);
            assert_eq!(s.display().tone, Tone::Calm);
            assert!(s.failure.is_none() && s.cpu_pct.is_none() && s.health().is_none());
        });
        fleet.link(
            1,
            HostLinkStatus::Incompatible {
                engine: BootPrefix::ours(),
                needs: 99,
            },
        );
        advance(cx, 500);
        state.read_with(cx, |s, _| {
            assert_eq!(s.display().tone, Tone::Incompatible);
            assert!(s.sample.is_none());
        });
    }
}
