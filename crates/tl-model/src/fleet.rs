//! Fleet v1 data shared by the engine and window (ADR-022).
//! All times use the engine's CLOCK_BOOTTIME. A missing metric means unknown.

use crate::{
    ids::DeviceIdx,
    snapshot::ComponentHeader,
    time::{BootId, TimeNs},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const MIN_MINUTES: u8 = 1;
pub const MAX_MINUTES: u8 = 60;
pub const MAX_PAIRS: usize = 4;
pub const MAX_NAME_BYTES: usize = 64;
pub const MAX_GPUS: usize = 8;
pub const MAX_UNITS: usize = 8;
pub const MAX_PERCENT: u8 = 100;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetDemand {
    pub for_minutes: u8,
    /// Exact slice and unit glob. Each glob applies only to its own slice.
    pub workload_units: Arc<[(Arc<str>, Arc<str>)]>,
}

impl Default for FleetDemand {
    fn default() -> Self {
        Self {
            for_minutes: 15,
            workload_units: Arc::from([(Arc::from("builds.slice"), Arc::from("job-*.service"))]),
        }
    }
}

impl FleetDemand {
    pub fn is_valid(&self) -> bool {
        (MIN_MINUTES..=MAX_MINUTES).contains(&self.for_minutes)
            && self.workload_units.len() <= MAX_PAIRS
            && self.workload_units.iter().all(|(slice, glob)| {
                valid_slice(slice)
                    && !glob.is_empty()
                    && glob.len() <= MAX_NAME_BYTES
                    && glob
                        .bytes()
                        .all(|b| unit_byte(b) || matches!(b, b'*' | b'?' | b'@'))
            })
    }
}

fn unit_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"_.:-".contains(&b)
}

fn valid_slice(slice: &str) -> bool {
    slice.len() <= MAX_NAME_BYTES
        && slice
            .strip_suffix(".slice")
            .is_some_and(|name| !name.is_empty() && name.bytes().all(unit_byte))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FleetSnapshot {
    pub header: ComponentHeader,
    pub engine_instance: u128,
    pub machine_id: Arc<str>,
    pub boot_id: BootId,
    pub sample_ns: TimeNs,
    pub cpu_pct: Option<f32>,
    pub ram_total_bytes: Option<u64>,
    pub ram_used_bytes: Option<u64>,
    pub ram_available_bytes: Option<u64>,
    pub installed_count: Option<u32>,
    pub inventory_complete: bool,
    /// Up to eight devices in ascending persistent key order.
    pub devices: Arc<[FleetGpu]>,
    pub health: Option<Arc<FleetHealth>>,
    pub units: Option<Arc<FleetUnits>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryKind {
    Dedicated,
    Shared,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FleetGpu {
    pub key: Arc<str>,
    pub index: DeviceIdx,
    pub label: Arc<str>,
    pub utilization_pct: Option<f32>,
    pub memory_kind: MemoryKind,
    pub vram_used_bytes: Option<u64>,
    pub vram_total_bytes: Option<u64>,
}

/// The variant positions are v1 wire codes. Append new codes at the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleSource {
    Cpu,
    Gpu,
    Disk,
    Net,
    MemPressure,
    MemStall,
    SwapIn,
    CpuTemp,
    GpuTemp,
    CpuThrottle,
    GpuThrottle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FleetTone {
    Calm,
    Busy,
    Pressure,
    Hot,
    Saturated,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum RuleValue {
    Reading(f32),
    Flag(bool),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FleetRule {
    pub source: RuleSource,
    pub device_key: Option<Arc<str>>,
    pub tone: FleetTone,
    pub value: RuleValue,
    pub since_ns: TimeNs,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FleetHealth {
    pub tone: FleetTone,
    pub since_ns: TimeNs,
    pub rules: Arc<[FleetRule]>,
    pub coverage: Arc<[(RuleSource, Option<Arc<str>>)]>,
    pub window_complete: bool,
    pub cpu_max_pct: Option<f32>,
    pub gpu_max_pct: Arc<[(Arc<str>, Option<f32>)]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetUnits {
    pub sample_ns: TimeNs,
    /// None means the user manager could not list units.
    pub total_matches: Option<u32>,
    pub active: Arc<[FleetUnit]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetUnit {
    pub name: Arc<str>,
    pub slice: Arc<str>,
    pub active_since_ns: TimeNs,
    pub cpu_time_ns: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demand_limits() {
        let mut d = FleetDemand::default();
        assert!(d.is_valid());
        for minutes in [0, 1, 60, 61] {
            d.for_minutes = minutes;
            assert_eq!(d.is_valid(), matches!(minutes, 1 | 60));
        }
        d.for_minutes = 15;
        for (slice, glob, count, valid) in [
            ("builds.slice", "job-*.service", 4, true),
            ("builds.slice", "job-*.service", 5, false),
            ("*.slice", "*", 1, false),
            ("builds.slice", "../*", 1, false),
            ("builds.slice", "", 1, false),
            ("builds.slice", &"x".repeat(64), 1, true),
            ("builds.slice", &"x".repeat(65), 1, false),
        ] {
            d.workload_units = vec![(Arc::from(slice), Arc::from(glob)); count].into();
            assert_eq!(d.is_valid(), valid);
        }
    }
}
