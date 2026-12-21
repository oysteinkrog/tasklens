use super::{DeviceIdx, FleetGpu, MAX_GPUS, MAX_PERCENT, MemoryKind};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuDevice {
    pub key: Arc<str>,
    pub index: DeviceIdx,
    pub label: Arc<str>,
    pub memory_kind: MemoryKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VramUsage {
    pub used_bytes: u64,
    pub total_bytes: u64,
}

impl VramUsage {
    fn dedicated(gpu: &FleetGpu) -> Option<Self> {
        let used_bytes = gpu.vram_used_bytes?;
        let total_bytes = gpu.vram_total_bytes?;
        (gpu.memory_kind == MemoryKind::Dedicated && total_bytes > 0 && used_bytes <= total_bytes)
            .then_some(Self {
                used_bytes,
                total_bytes,
            })
    }

    pub fn percent(self) -> f64 {
        100.0 * self.used_bytes as f64 / self.total_bytes as f64
    }

    pub fn free_bytes(self) -> u64 {
        self.total_bytes - self.used_bytes
    }

    fn fuller_than(self, other: Self) -> bool {
        // Compare exact ratios even when both percentages round to the same float.
        u128::from(self.used_bytes) * u128::from(other.total_bytes)
            > u128::from(other.used_bytes) * u128::from(self.total_bytes)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuRow {
    pub device: GpuDevice,
    pub utilization_pct: Option<f32>,
    pub vram: Option<VramUsage>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuSummary {
    pub busiest: Option<(GpuDevice, f32)>,
    pub fullest: Option<(GpuDevice, VramUsage)>,
    /// The +N marker counts all other installed GPUs, including omitted devices.
    pub plus_n: Option<String>,
    /// None means the installed count is unknown.
    pub unlisted: Option<u32>,
    pub inventory_complete: bool,
    pub rows: Vec<GpuRow>,
}

/// Summarize the device list and inventory fields from one fleet sample.
pub fn multigpu(
    devices: &[FleetGpu],
    installed_count: Option<u32>,
    inventory_complete: bool,
) -> GpuSummary {
    let mut rows: Vec<_> = devices
        .iter()
        .map(|gpu| GpuRow {
            device: GpuDevice {
                key: gpu.key.clone(),
                index: gpu.index,
                label: gpu.label.clone(),
                memory_kind: gpu.memory_kind,
            },
            utilization_pct: gpu
                .utilization_pct
                .filter(|pct| (0.0..=f32::from(MAX_PERCENT)).contains(pct)),
            vram: VramUsage::dedicated(gpu),
        })
        .collect();
    rows.sort_unstable_by(|a, b| a.device.key.cmp(&b.device.key));
    rows.truncate(MAX_GPUS);

    // In key order, keeping the first equal reading breaks both ties.
    let mut busiest = None;
    let mut fullest = None;
    for row in &rows {
        if let Some(pct) = row.utilization_pct
            && busiest.as_ref().is_none_or(|(_, best)| pct > *best)
        {
            busiest = Some((row.device.clone(), pct));
        }
        if let Some(usage) = row.vram
            && fullest
                .as_ref()
                .is_none_or(|(_, best)| usage.fuller_than(*best))
        {
            fullest = Some((row.device.clone(), usage));
        }
    }
    let unlisted = installed_count.and_then(|n| n.checked_sub(rows.len() as u32));
    GpuSummary {
        busiest,
        fullest,
        plus_n: installed_count
            .filter(|&n| n > 1)
            .map(|n| format!("+{}", n - 1)),
        unlisted,
        inventory_complete: inventory_complete && unlisted == Some(0) && devices.len() <= MAX_GPUS,
        rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(index: u16, pct: f32, used: u64, total: u64) -> FleetGpu {
        FleetGpu {
            key: format!("pci-{index}").into(),
            index: DeviceIdx(index),
            label: format!("G{index}").into(),
            utilization_pct: Some(pct),
            memory_kind: MemoryKind::Dedicated,
            vram_used_bytes: Some(used),
            vram_total_bytes: Some(total),
        }
    }

    #[test]
    fn separate_winners_keep_their_labels_and_paired_readings() {
        let devices = [gpu(0, 96.0, 120, 200), gpu(1, 20.0, 96, 100)];
        let summary = multigpu(&devices, Some(2), true);
        let (busy, pct) = summary.busiest.expect("GPU");
        let (full, usage) = summary.fullest.expect("VRAM");
        assert_eq!((&*busy.label, pct), ("G0", 96.0));
        assert_eq!((&*full.label, usage.percent()), ("G1", 96.0));
        assert_eq!(
            (usage.used_bytes, usage.total_bytes, usage.free_bytes()),
            (96, 100, 4)
        );
        assert_eq!(summary.rows[0].device, busy);
        assert_eq!(summary.rows[0].vram.expect("G0").free_bytes(), 80);
        assert_eq!(summary.rows[1].device, full);
        assert_eq!(summary.rows[1].utilization_pct, Some(20.0));
        assert_eq!(summary.plus_n.as_deref(), Some("+1"));
        assert_eq!(summary.unlisted, Some(0));
        assert!(summary.inventory_complete);
    }

    #[test]
    fn ties_follow_keys_across_reorder_and_dropout_keeps_the_engine_index() {
        let mut devices = [gpu(0, 50.0, 1, 2), gpu(7, 50.0, 2, 4)];
        devices[1].key = "a".into();
        let summary = multigpu(&devices, Some(2), true);
        devices.reverse();
        assert_eq!(summary, multigpu(&devices, Some(2), true));
        let single = multigpu(&devices[..1], Some(1), true);
        assert_eq!(single.rows[0].device.index, DeviceIdx(7));
        assert_eq!(single.busiest, summary.busiest);
        assert_eq!(single.fullest, summary.fullest);
        assert_eq!(single.plus_n, None);
        assert_eq!(single.unlisted, Some(0));
    }

    #[test]
    fn overflow_counts_installed_devices_and_never_claims_complete_coverage() {
        let devices: Vec<_> = (0..8).map(|i| gpu(i, 0.0, 0, 1)).collect();
        for complete in [false, true] {
            let summary = multigpu(&devices, Some(10), complete);
            assert_eq!(summary.plus_n.as_deref(), Some("+9"));
            assert_eq!(summary.rows.len(), 8);
            assert_eq!(summary.unlisted, Some(2));
            assert!(!summary.inventory_complete);
        }
        assert!(!multigpu(&devices, Some(8), false).inventory_complete);
    }

    #[test]
    fn empty_inventory_differs_from_a_failed_scan() {
        let empty = multigpu(&[], Some(0), true);
        assert!(empty.inventory_complete);
        assert!(empty.rows.is_empty());
        assert_eq!(empty.busiest, None);
        assert_eq!(empty.fullest, None);
        assert_eq!(empty.plus_n, None);
        let failed = multigpu(&[], None, false);
        assert!(!failed.inventory_complete);
        assert_eq!(failed.unlisted, None);
        assert_eq!(failed.plus_n, None);
    }

    #[test]
    fn invalid_readings_do_not_hide_valid_zeroes() {
        let mut devices = [
            gpu(0, f32::NAN, 1, 0),
            gpu(1, -1.0, 2, 1),
            gpu(2, 101.0, 1, 1),
            gpu(3, f32::INFINITY, 1, 1),
            gpu(4, 0.0, 0, 1),
        ];
        devices[2].vram_total_bytes = None;
        devices[3].vram_used_bytes = None;
        let summary = multigpu(&devices, Some(5), true);
        assert!(
            summary.rows[..4]
                .iter()
                .all(|row| row.utilization_pct.is_none() && row.vram.is_none())
        );
        assert_eq!(summary.busiest.expect("idle").1, 0.0);
        assert_eq!(summary.fullest.expect("unused").1.percent(), 0.0);
    }

    #[test]
    fn shared_memory_can_win_utilization_only() {
        let mut devices = [gpu(0, 100.0, 100, 100), gpu(1, 0.0, 1, 2)];
        devices[0].memory_kind = MemoryKind::Shared;
        devices[1].utilization_pct = None;
        let summary = multigpu(&devices, Some(2), true);
        assert_eq!(summary.busiest.expect("shared").0.index, DeviceIdx(0));
        assert_eq!(summary.rows[0].vram, None);
        assert_eq!(summary.fullest.expect("dedicated").0.index, DeviceIdx(1));
    }

    #[test]
    fn one_byte_breaks_a_tie_even_at_large_capacities() {
        let devices = [
            gpu(0, 0.0, u64::MAX - 1, u64::MAX),
            gpu(1, 0.0, u64::MAX, u64::MAX),
        ];
        let summary = multigpu(&devices, Some(2), true);
        assert_eq!(summary.fullest.expect("full").0.index, DeviceIdx(1));
    }
}
