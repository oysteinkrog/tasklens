//! One shared 1 Hz resource sample for fleet subscribers (ADR-022).

use std::fs::File;
use std::io::Read;
use std::sync::{Arc, LazyLock};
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
pub fn host_identity(boot_id: BootId) -> HostIdentity {
    static HOST: LazyLock<HostIdentity> = LazyLock::new(|| {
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
            boot_id: BootId(0),
            engine_instance: engine_instance(),
        }
    });
    HostIdentity {
        boot_id,
        ..HOST.clone()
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
}

impl Fleet {
    pub(super) fn publish(&mut self, snapshot: &mut Snapshot, wanted: bool) {
        let tick = std::mem::take(&mut self.tick);
        if !wanted {
            self.current = None;
            self.installed = None;
        } else if tick || self.current.is_none() {
            self.current = Some(Arc::new(sample(snapshot, self.installed)));
        }
        snapshot.fleet = self.current.clone();
    }
}

fn valid<T: Copy + Default>(metric: Metric<T>) -> Option<T> {
    (metric.validity == Validity::Valid).then_some(metric.value)
}

fn sample(s: &Snapshot, installed: Option<u32>) -> FleetSnapshot {
    let host = host_identity(s.boot_id);
    let fresh = |id| {
        matches!(
            s.health.get(id).state,
            SourceState::Running | SourceState::Late
        )
    };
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
        machine_id: host.machine_id,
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
    fn inventory_distinguishes_failed_empty_and_truncated_scans() {
        let mut s = Snapshot::empty(BootId(1), 1);
        let unknown = sample(&s, None);
        assert!(unknown.installed_count.is_none() && !unknown.inventory_complete);
        assert!(sample(&s, Some(0)).inventory_complete);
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
        let f = sample(&s, Some(10));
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
