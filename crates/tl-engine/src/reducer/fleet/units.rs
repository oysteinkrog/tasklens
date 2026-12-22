//! ADR-022. The user manager worker tracks units even with the Services page closed.

use rustc_hash::FxHashMap;
use std::cmp::Reverse;
use std::sync::Arc;
use tl_collect::counters::Clock;

use tl_model::fleet::{FleetDemand, FleetUnit, FleetUnits, MAX_NAME_BYTES, MAX_UNITS};
use tl_model::health::ManagerState;
use tl_model::snapshot::{ServiceStatus, Snapshot};
use tl_model::table::Manager;

const PERIOD_NS: u64 = 5_000_000_000;

// Keep the first boot-time estimate for each activation. A later suspend
// changes the clock offset, but cannot move the start of an existing job.
#[derive(Default)]
pub(super) struct Starts(FxHashMap<Arc<str>, (u64, u64)>);

impl Starts {
    pub(super) fn update(&mut self, starts: Vec<(Arc<str>, u64)>, clock: Clock) {
        let offset = clock.boot_ns.saturating_sub(clock.mono_ns);
        self.0 = starts
            .into_iter()
            .map(|(name, mono_us)| {
                let boot_ns = match self.0.get(&name) {
                    Some(&(previous, start)) if previous == mono_us => start,
                    _ => mono_us
                        .saturating_mul(1000)
                        .saturating_add(offset)
                        .min(clock.boot_ns),
                };
                (name, (mono_us, boot_ns))
            })
            .collect();
    }
}

#[derive(Default)]
pub(super) struct Collection {
    at: Option<u64>,
    // Keep full names for matching and tie breaks, including for a new subscriber.
    active: Option<Vec<FleetUnit>>,
}

impl Collection {
    pub(super) fn refresh(&mut self, snapshot: &Snapshot, valid: bool, starts: &Starts) {
        let now = snapshot.published_ns;
        let visible = valid && snapshot.services.managers[1] == ManagerState::Connected;
        if visible == self.active.is_some()
            && self.at.is_some_and(|t| now.saturating_sub(t) < PERIOD_NS)
        {
            return;
        }
        self.at = Some(now);
        if !visible {
            self.active = None;
            return;
        }
        let mut active = Vec::new();
        for record in snapshot.services.units.iter() {
            if record.unit.manager != Manager::User
                || &*record.unit.name == "-.slice"
                || !matches!(
                    record.status,
                    ServiceStatus::Running | ServiceStatus::Active
                )
            {
                continue;
            }
            let Some(slice) = record.control_group.as_deref().and_then(parent_slice) else {
                continue;
            };
            let Some(&(_, active_since_ns)) = starts.0.get(&record.unit.name) else {
                continue;
            };
            active.push(FleetUnit {
                name: record.unit.name.clone(),
                slice: Arc::from(slice),
                active_since_ns,
                cpu_time_ns: None,
            });
        }
        active.sort_unstable_by(|a, b| {
            (Reverse(a.active_since_ns), &a.name).cmp(&(Reverse(b.active_since_ns), &b.name))
        });
        self.active = Some(active);
    }

    fn project(&self, demand: &FleetDemand) -> FleetUnits {
        let mut active = Vec::new();
        let total_matches = self.active.as_ref().map(|records| {
            let mut count = 0;
            for unit in records {
                if demand.workload_units.iter().any(|(slice, pattern)| {
                    *slice == unit.slice && matches_name(pattern, &unit.name)
                }) {
                    count += 1;
                    if active.len() < MAX_UNITS {
                        active.push(FleetUnit {
                            name: super::bounded(&unit.name, MAX_NAME_BYTES),
                            ..unit.clone()
                        });
                    }
                }
            }
            count
        });
        FleetUnits {
            workload_units: demand.workload_units.clone(),
            sample_ns: self.at.unwrap_or_default(),
            total_matches,
            active: active.into(),
        }
    }
}

// The user manager owns the tree below user@UID.service. Its root slice
// has no path component of its own. Only the immediate parent counts.
fn parent_slice(path: &str) -> Option<&str> {
    let (parent, _) = path.rsplit_once('/')?;
    let name = parent.rsplit('/').next()?;
    if name.ends_with(".slice") {
        // systemd cg_escape prefixes reserved names and leading underscores.
        // Remove exactly one prefix, preserving the unit name's own escapes.
        Some(name.strip_prefix('_').unwrap_or(name))
    } else if name.starts_with("user@") && name.ends_with(".service") {
        Some("-.slice")
    } else {
        None
    }
}

// Patterns are validated ASCII. On a mismatch let the last star consume
// one more character. This bounds retries without recursive backtracking.
fn matches_name(pattern: &str, name: &str) -> bool {
    let mut rest = pattern.as_bytes();
    let mut text = name;
    let mut star = None;
    while let Some(c) = text.chars().next() {
        match rest.split_first() {
            Some((b'*', tail)) => {
                rest = tail;
                star = Some((rest, text));
            }
            Some((&b, tail)) if b == b'?' || char::from(b) == c => {
                rest = tail;
                text = &text[c.len_utf8()..];
            }
            _ => {
                let Some((tail, before)) = star else {
                    return false;
                };
                rest = tail;
                text = &before[before.ceil_char_boundary(1)..];
                star = Some((rest, text));
            }
        }
    }
    rest.iter().all(|&b| b == b'*')
}

#[derive(Default)]
pub(super) struct Projection {
    previous: Option<(FleetDemand, Arc<FleetUnits>)>,
}

impl super::Window {
    pub(super) fn project_units(&mut self, request: Option<&FleetDemand>, collection: &Collection) {
        let (Some(demand), Some(sample)) = (request, &mut self.sample) else {
            return;
        };
        if self.units.previous.as_ref().is_none_or(|(old, units)| {
            Some(units.sample_ns) != collection.at || old.workload_units != demand.workload_units
        }) {
            self.units.previous = Some((demand.clone(), Arc::new(collection.project(demand))));
        }
        if let Some((_, units)) = &self.units.previous
            && sample
                .units
                .as_ref()
                .is_none_or(|old| !Arc::ptr_eq(old, units))
        {
            Arc::make_mut(sample).units = Some(units.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client_session::{ClientSessionId, ClientSessions, SessionLink};
    use crate::reducer::fleet::{Fleet, host_identity};
    use crate::reducer::sys_table::tests::unit;
    use arc_swap::ArcSwap;
    use tl_model::time::BootId;

    #[test]
    fn user_manager_root_is_a_slice_only_for_its_direct_children() {
        let root = "/user.slice/user-1000.slice/user@1000.service";
        assert_eq!(
            parent_slice(&format!("{root}/job.service")),
            Some("-.slice")
        );
        assert_eq!(
            parent_slice(&format!("{root}/a.slice/job.service")),
            Some("a.slice")
        );
        assert_eq!(parent_slice(&format!("{root}/job.service/child")), None);
    }

    #[test]
    fn escaped_slice_matches_only_its_original_name() {
        for (directory, expected, wrong) in [
            ("__builds.slice", "_builds.slice", "__builds.slice"),
            ("___builds.slice", "__builds.slice", "_builds.slice"),
            ("_cpu.slice", "cpu.slice", "_cpu.slice"),
        ] {
            let path = format!("/user@1000.service/{directory}/job-1.service");
            let slice = parent_slice(&path).unwrap();
            assert_eq!(slice, expected);
            assert_ne!(slice, wrong);
        }
    }

    #[test]
    fn whole_name_globs_are_case_sensitive() {
        for (pattern, name, expected) in [
            ("job-*.service", "job-.service", true),
            ("job-?.service", "job-å.service", true),
            ("job-?.service", "job-12.service", false),
            ("*a**b?c", "aabbac", true),
            ("*a*b", "ababx", false),
            ("job", "job.service", false),
            ("job*", "Job", false),
            ("*?", "", false),
        ] {
            assert_eq!(matches_name(pattern, name), expected, "{pattern} {name}");
        }
    }

    #[test]
    fn wall_clock_step_does_not_move_or_reorder_activations() {
        let mut s = Snapshot::empty(BootId(1), 1);
        let mut starts = Starts::default();
        let mut collection = Collection::default();
        let job = |name: &str, realtime_us| {
            let mut r = unit(Manager::User, name, ServiceStatus::Running);
            r.control_group = Some(format!("/builds.slice/{name}").into());
            r.active_since_us = Some(realtime_us);
            r
        };
        let old = job("job-old.service", 1_000_000_000);
        let services = Arc::make_mut(&mut s.services);
        services.managers[1] = ManagerState::Connected;
        services.units = Arc::from([old.clone()]);
        s.published_ns = 30_000_000_000;
        starts.update(
            vec![(old.unit.name.clone(), 10_000_000)],
            Clock {
                boot_ns: s.published_ns,
                mono_ns: 20_000_000_000,
            },
        );
        collection.refresh(&s, true, &starts);
        let first = collection.project(&FleetDemand::default());
        assert_eq!(first.active[0].active_since_ns, 20_000_000_000);

        // Realtime stepped backward before the second job started. The host
        // also slept for 5 s after the first sample.
        let new = job("job-new.service", 900_000_000);
        s.published_ns += 10_000_000_000;
        starts.update(
            vec![
                (old.unit.name.clone(), 10_000_000),
                (new.unit.name.clone(), 24_000_000),
            ],
            Clock {
                boot_ns: s.published_ns,
                mono_ns: 25_000_000_000,
            },
        );
        Arc::make_mut(&mut s.services).units = Arc::from([old, new]);
        collection.refresh(&s, true, &starts);
        let second = collection.project(&FleetDemand::default());
        assert_eq!(&*second.active[0].name, "job-new.service");
        assert_eq!(second.active[0].active_since_ns, 39_000_000_000);
        assert_eq!(second.active[1], first.active[0]);
    }

    #[test]
    fn sessions_share_one_listing_but_count_and_limit_their_own_matches() {
        let mut s = Snapshot::empty(BootId(1), 1);
        let host = host_identity(s.boot_id);
        let mut clients = ClientSessions::new(&s);
        let mut fleet = Fleet::default();
        clients.iter_mut().next().unwrap().demand.fleet = Some(FleetDemand {
            workload_units: Arc::from([
                ("builds.slice".into(), "job-*.service".into()),
                ("builds.slice".into(), "job-?.service".into()),
            ]),
            ..Default::default()
        });
        let remote = ClientSessionId(1);
        let link = SessionLink {
            latest: Arc::new(ArcSwap::from_pointee(s.clone())),
            wake_tx: async_channel::bounded(1).0,
            events_tx: async_channel::unbounded().0,
            requests_tx: async_channel::unbounded().0,
        };
        clients.open(remote, link, &s).unwrap().demand.fleet = Some(FleetDemand {
            workload_units: Arc::from([("other.slice".into(), "job-*".into())]),
            ..Default::default()
        });
        let now = 20_000_000;
        let running = |name: &str, slice: &str, age: u64| {
            let mut u = unit(Manager::User, name, ServiceStatus::Running);
            u.control_group = Some(format!("/user.slice/{slice}/{name}").into());
            u.active_since_us = Some(now - age * 1_000_000);
            u
        };
        let mut records: Vec<_> = (0..10)
            .map(|i| running(&format!("job-{i}.service"), "builds.slice", 12 - i))
            .collect();
        records.push(running("job-b.service", "builds.slice", 1));
        records.push(running("job-a.service", "builds.slice", 1));
        records.push(running("job-nested.service", "builds.slice/sub.slice", 1));
        records.push(running(
            &format!("job-{}é.service", "a".repeat(59)),
            "other.slice",
            1,
        ));
        let mut stopped = running("job-off.service", "builds.slice", 1);
        stopped.status = ServiceStatus::Stopped;
        records.push(stopped);
        let mut system = running("job-system.service", "builds.slice", 1);
        system.unit.manager = Manager::System;
        records.push(system);
        fleet.set_user_starts(
            records
                .iter()
                .filter(|r| r.unit.manager == Manager::User)
                .map(|r| (r.unit.name.clone(), r.active_since_us.unwrap()))
                .collect(),
            Clock {
                boot_ns: now * 1000,
                mono_ns: now * 1000,
            },
        );
        let services = Arc::make_mut(&mut s.services);
        services.units = records.into();
        services.managers[1] = ManagerState::Connected;
        let start = now * 1000;
        let mut tick = |s: &mut Snapshot, t, valid| {
            s.sequence += 1;
            s.published_ns = start + t;
            fleet.tick = true;
            fleet.user_listing_valid = valid;
            fleet.publish(s, &mut clients, &host, &Default::default());
            let units = |id| {
                clients
                    .get(id)
                    .unwrap()
                    .snapshot(s.clone())
                    .fleet
                    .unwrap()
                    .units
                    .clone()
                    .unwrap()
            };
            (units(ClientSessionId::LOCAL), units(remote))
        };
        let (local, other) = tick(&mut s, 0, true);
        assert_eq!(local.total_matches, Some(12));
        assert_eq!(local.active.len(), 8);
        assert_eq!(&*local.active[0].name, "job-a.service");
        assert_eq!(&*local.active[1].name, "job-b.service");
        assert_eq!(&*local.active[2].name, "job-9.service");
        assert_eq!(other.sample_ns, local.sample_ns);
        assert_eq!(other.total_matches, Some(1));
        assert_eq!(other.active[0].name.len(), 63);
        assert_eq!(&*other.active[0].slice, "other.slice");
        Arc::make_mut(&mut s.services).units = Arc::from([]);
        assert!(Arc::ptr_eq(&tick(&mut s, PERIOD_NS - 1, true).0, &local));
        assert_eq!(tick(&mut s, PERIOD_NS, true).0.total_matches, Some(0));
        assert_eq!(tick(&mut s, PERIOD_NS + 1, false).0.total_matches, None);
        Arc::make_mut(&mut s.services).managers[1] = ManagerState::Unavailable;
        assert_eq!(tick(&mut s, PERIOD_NS * 2, true).1.total_matches, None);
    }
}
