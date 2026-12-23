//! One shared 1 Hz resource sample for fleet subscribers (ADR-022).

mod activity;
mod health;
mod units;
use crate::client_session::{ClientSessions, background_demand};
pub(crate) use activity::Window;
use std::fs::File;
use std::io::Read;
use std::sync::Arc;
use tl_model::devices::DeviceKind;
use tl_model::fleet::{
    FleetGpu, FleetSnapshot, MAX_DEVICE_BYTES, MAX_GPUS, MAX_MACHINE_ID_BYTES, MemoryKind,
};
use tl_model::health::{SourceId, SourceState};
use tl_model::remote_proto::HostIdentity;
use tl_model::snapshot::{ComponentHeader, Snapshot};
use tl_model::system::Metric;
use tl_model::time::BootId;
use tl_model::validity::Validity;
use tracing::warn;

/// Who this engine is, for every `Welcome` (ADR-018 Identity and reconnects).
pub(crate) fn host_identity(boot_id: BootId) -> HostIdentity {
    let line = |path: &str| {
        std::fs::read_to_string(path)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    };
    let mut host_name = line("/proc/sys/kernel/hostname");
    if host_name.is_empty() {
        host_name = "localhost".to_owned();
    }
    HostIdentity {
        host_name: Arc::from(host_name),
        machine_id: bounded(&line("/etc/machine-id"), MAX_MACHINE_ID_BYTES),
        boot_id,
        engine_instance: engine_instance(),
    }
}

/// 128 random bits from the kernel.
fn engine_instance() -> u128 {
    let mut bytes = [0u8; 16];
    match File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)) {
        Ok(()) => u128::from_le_bytes(bytes),
        Err(e) => {
            // Still differs between two engine processes: the pid and the start time do.
            warn!(target: "tasklens::engine", "/dev/urandom: {e}; engine instance from pid and time");
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            nanos ^ (u128::from(std::process::id()) << 96)
        }
    }
}

fn bounded(value: &str, max: usize) -> Arc<str> {
    Arc::from(&value[..value.floor_char_boundary(max)])
}

#[derive(Default)]
pub(super) struct Fleet {
    pub(super) tick: bool,
    pub(super) installed: Option<u32>,
    current: Option<Arc<FleetSnapshot>>,
    health: health::Health,
    activity: activity::Activity,
    pub(super) user_listing_valid: bool,
    units: units::Collection,
    starts: units::Starts,
}

impl Fleet {
    pub(super) fn set_user_starts(
        &mut self,
        starts: Vec<(Arc<str>, u64)>,
        clock: tl_collect::counters::Clock,
    ) {
        self.starts.update(starts, clock);
    }

    pub(super) fn publish(
        &mut self,
        snapshot: &mut Snapshot,
        clients: &mut ClientSessions,
        host: &HostIdentity,
        settings: &tl_model::settings::EngineSettings,
    ) {
        let wanted = clients.iter().any(|s| s.demand.fleet.is_some());
        let tick = std::mem::take(&mut self.tick);
        if !wanted {
            if tick || self.current.is_some() {
                let demand =
                    clients.combined(&clients.local().demand, &background_demand(settings));
                self.health.step(snapshot, Some(&demand));
            }
            self.current = None;
            self.installed = None;
            self.activity = activity::Activity::default();
            self.units = units::Collection::default();
        } else if tick || self.current.is_none() {
            let mut next = sample(snapshot, self.installed, host);
            next.health = self.health.step(snapshot, None);
            self.activity.push(&next);
            self.units
                .refresh(snapshot, self.user_listing_valid, &self.starts);
            self.current = Some(Arc::new(next));
        }
        for client in clients.iter_mut() {
            client.fleet_window.update(
                client.demand.fleet.as_ref(),
                self.current.as_ref(),
                snapshot.published_ns,
                &self.activity,
            );
            client
                .fleet_window
                .project_units(client.demand.fleet.as_ref(), &self.units);
        }
        snapshot.fleet = self.current.clone();
    }
}

fn fresh(s: &Snapshot, id: SourceId) -> bool {
    matches!(
        s.health.get(id).state,
        SourceState::Running | SourceState::Late
    )
}

fn valid<T: Copy + Default>(metric: Metric<T>) -> Option<T> {
    (metric.validity == Validity::Valid).then_some(metric.value)
}

fn sample(s: &Snapshot, installed: Option<u32>, host: &HostIdentity) -> FleetSnapshot {
    let fresh = |id| fresh(s, id);
    let memory = &s.system.memory;
    let ram = fresh(SourceId::Memory) && memory.validity == Validity::Valid;
    let mut cards: Vec<_> = s.devices.present_of(DeviceKind::Gpu).collect();
    cards.sort_unstable_by_key(|card| &card.persistent_key);
    let count = cards.len();
    cards.retain(|card| card.persistent_key.len() <= MAX_DEVICE_BYTES);
    cards.dedup_by_key(|card| &card.persistent_key);
    cards.truncate(MAX_GPUS);
    let inventory_complete = installed == Some(count as u32) && count == cards.len();
    let devices = cards
        .into_iter()
        .map(|card| {
            let totals = s
                .system
                .gpus
                .iter()
                .find(|(idx, _)| *idx == card.idx)
                .map(|(_, g)| g)
                .filter(|_| super::apply::gpu_owner(&card.identity).is_some_and(fresh));
            let total = totals.and_then(|g| valid(g.mem_total));
            let memory_kind = match totals {
                Some(_) if total.is_some() => MemoryKind::Dedicated,
                Some(g) if valid(g.shared_used).is_some() || valid(g.shared_total).is_some() => {
                    MemoryKind::Shared
                }
                _ => MemoryKind::Unknown,
            };
            FleetGpu {
                key: card.persistent_key.clone(),
                index: card.idx,
                label: bounded(&card.display_name, MAX_DEVICE_BYTES),
                utilization_pct: totals
                    .and_then(|g| valid(g.util_pct))
                    .filter(|n| n.is_finite()),
                memory_kind,
                vram_used_bytes: totals.and_then(|g| valid(g.mem_used)),
                vram_total_bytes: total,
            }
        })
        .collect();
    FleetSnapshot {
        header: ComponentHeader {
            version: s.sequence,
            observed_start: s.published_ns,
            observed_end: s.published_ns,
            validity: Validity::Valid,
        },
        engine_instance: host.engine_instance,
        machine_id: host.machine_id.clone(),
        boot_id: s.boot_id,
        sample_ns: s.published_ns,
        cpu_pct: valid(s.system.cpu.util_pct).filter(|n| fresh(SourceId::Cpu) && n.is_finite()),
        ram_total_bytes: ram.then_some(memory.total),
        ram_used_bytes: ram.then_some(memory.used),
        ram_available_bytes: ram.then_some(memory.available),
        installed_count: installed,
        inventory_complete,
        devices,
        health: None,
        units: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tl_model::devices::{DeviceEntry, DeviceIdentity};
    use tl_model::ids::DeviceIdx;

    #[test]
    fn restricted_gpu_in_fleet_disappears_only_after_confirmed_removal() {
        use crate::reducer::devices::Catalog;
        use crate::update::SourceUpdate;
        use crate::workers::gpu_nvidia::failed_inventory;
        use tl_collect::SysRoot;
        use tl_model::devices::gpu_access_error;
        use tl_model::gpu_proto::InitFailure;

        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tl-collect/tests/fixtures");
        let present = SysRoot::at(&fixtures.join("drm-basic"));
        let removed = SysRoot::at(&fixtures.join("drm-intel"));
        let unknown = tempfile::tempdir().unwrap();
        let unreadable = SysRoot::at(unknown.path());
        let Some(SourceUpdate::Devices(list)) =
            failed_inventory(&present, Some(InitFailure::NoPermission))
        else {
            panic!("expected the restricted device list");
        };
        for failure in [
            InitFailure::DriverNotLoaded,
            InitFailure::LibraryNotFound,
            InitFailure::Other,
        ] {
            let mut catalog = Catalog::new();
            catalog.apply_list(&list).unwrap();
            let mut s = Snapshot::empty(BootId(1), 1);
            s.devices = catalog.publish().unwrap();
            let host = host_identity(s.boot_id);
            let fleet = sample(&s, Some(1), &host);
            assert!(fleet.inventory_complete);
            let [card] = fleet.devices.as_ref() else {
                panic!("expected exactly one card")
            };
            assert_eq!(card.label.as_ref(), "NVIDIA GPU 2684");
            assert_eq!(gpu_access_error(&card.key), Some(InitFailure::NoPermission));
            assert_eq!(
                (
                    card.utilization_pct,
                    card.vram_used_bytes,
                    card.vram_total_bytes
                ),
                (None, None, None)
            );

            assert!(failed_inventory(&unreadable, Some(failure)).is_none());
            let retry = |root| {
                let Some(SourceUpdate::NvidiaSlots(slots)) = failed_inventory(root, Some(failure))
                else {
                    panic!("expected a slot check after {failure:?}");
                };
                slots
            };
            assert!(!catalog.retain_restricted_gpus(&retry(&present)));
            assert!(catalog.retain_restricted_gpus(&retry(&removed)));
            s.devices = catalog.publish().unwrap();
            assert!(sample(&s, Some(0), &host).devices.is_empty());
        }
    }

    #[test]
    fn history_setting_does_not_change_fleet_maxima_or_shorten_warmup() {
        use tl_model::{demand::Demand, fleet::FleetDemand, settings::EngineSettings};
        let mut s = Snapshot::empty(BootId(1), 1);
        let host = host_identity(s.boot_id);
        Arc::make_mut(&mut s.health).sources[SourceId::Cpu.index()].state = SourceState::Running;
        for history in [false, true] {
            let mut settings = EngineSettings::default();
            settings.history.device_metrics = history;
            let mut clients = ClientSessions::new(&s);
            let mut fleet = Fleet::default();
            let request = Demand {
                fleet: Some(FleetDemand {
                    for_minutes: 1,
                    ..Default::default()
                }),
                ..Default::default()
            };
            for t in 0..=181 {
                if t == 60 || t == 122 {
                    clients.set_local_demand(request.clone());
                } else if t == 121 {
                    clients.set_local_demand(Demand::default());
                }
                s.published_ns = t * 1_000_000_000;
                s.sequence = t;
                Arc::make_mut(&mut s.system).cpu.util_pct =
                    Metric::valid(if t == 85 { 73. } else { 5. });
                fleet.installed = Some(0);
                fleet.tick = true;
                fleet.publish(&mut s, &mut clients, &host, &settings);
                let projected = clients.local().snapshot(s.clone());
                if t < 60 || t == 121 {
                    assert!(projected.fleet.is_none());
                } else {
                    let health = projected.fleet.unwrap().health.clone().unwrap();
                    assert_eq!(health.cpu_max_pct, (t == 120).then_some(73.));
                    assert_eq!(health.window_complete, t == 120);
                }
            }
        }
    }

    #[test]
    fn inventory_distinguishes_failed_empty_and_truncated_scans() {
        let mut s = Snapshot::empty(BootId(1), 1);
        let host = host_identity(s.boot_id);
        let unknown = sample(&s, None, &host);
        assert!(unknown.installed_count.is_none() && !unknown.inventory_complete);
        assert!(sample(&s, Some(0), &host).inventory_complete);
        Arc::make_mut(&mut s.devices).entries = (0..10)
            .map(|i| {
                let key: Arc<str> = format!("gpu:{}", 9 - i).into();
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
        let mut totals = crate::workers::gpu_drm::amd_totals(
            &tl_collect::gpu_drm::AmdSample {
                gpu_busy_pct: Some(52),
                vram_used: Some(123),
                vram_total: Some(456),
                ..Default::default()
            },
            &[],
        );
        totals.device = DeviceIdx(9);
        Arc::make_mut(&mut s.system).gpus = Arc::from([(totals.device, totals)]);
        Arc::make_mut(&mut s.health).sources[SourceId::GpuDrm.index()].state = SourceState::Running;
        let f = sample(&s, Some(10), &host);
        assert_eq!(f.installed_count, Some(10));
        assert!(!f.inventory_complete);
        assert_eq!(f.devices.len(), 8);
        assert!(f.devices.windows(2).all(|w| w[0].key < w[1].key));
        let gpu = &f.devices[0];
        assert_eq!(gpu.index, DeviceIdx(9));
        assert_eq!(gpu.utilization_pct, Some(52.0));
        assert_eq!(gpu.memory_kind, MemoryKind::Dedicated);
        assert_eq!(
            (gpu.vram_used_bytes, gpu.vram_total_bytes),
            (Some(123), Some(456))
        );
        assert_eq!(f.devices[1].utilization_pct, None);
    }
}
