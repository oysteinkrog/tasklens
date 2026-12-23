//! Fleet v1 data shared by the engine and window (ADR-022).
//! All times use the engine's CLOCK_BOOTTIME. A missing metric means unknown.

use crate::{
    ids::DeviceIdx,
    snapshot::ComponentHeader,
    time::{BootId, TimeNs},
};
use serde::de::{Error as _, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::sync::Arc;

mod multigpu;
pub use multigpu::{GpuDevice, GpuRow, GpuSummary, VramUsage, multigpu};

pub const MIN_MINUTES: u8 = 1;
pub const MAX_MINUTES: u8 = 60;
pub const MAX_PAIRS: usize = 4;
pub const MAX_NAME_BYTES: usize = 64;
pub const MAX_GPUS: usize = 8;
pub const MAX_UNITS: usize = 8;
pub const MAX_PERCENT: u8 = 100;
/// Health can include disks and interfaces in addition to the eight GPU rows.
pub const MAX_HEALTH_ENTRIES: usize = 256;
pub const MAX_DEVICE_BYTES: usize = 1024;
pub const MAX_MACHINE_ID_BYTES: usize = 64;

// Postcard lends us the input string. Check its byte length before copying it.
fn text<'de, D: Deserializer<'de>, const MAX: usize>(d: D) -> Result<Arc<str>, D::Error> {
    let value = <&str>::deserialize(d)?;
    if value.len() > MAX {
        return Err(D::Error::custom("fleet string too long"));
    }
    Ok(Arc::from(value))
}

#[derive(Deserialize)]
struct Key(#[serde(deserialize_with = "text::<_, MAX_DEVICE_BYTES>")] Arc<str>);

fn optional_key<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Arc<str>>, D::Error> {
    Ok(Option::<Key>::deserialize(d)?.map(|key| key.0))
}

// These tuple types keep the public model unchanged while bounding nested strings.
#[derive(Deserialize)]
struct Coverage(
    RuleSource,
    #[serde(deserialize_with = "optional_key")] Option<Arc<str>>,
);

impl From<Coverage> for (RuleSource, Option<Arc<str>>) {
    fn from(entry: Coverage) -> Self {
        (entry.0, entry.1)
    }
}

#[derive(Deserialize)]
struct Maximum(Key, Option<f32>);

impl From<Maximum> for (Arc<str>, Option<f32>) {
    fn from(Maximum(Key(key), value): Maximum) -> Self {
        (key, value)
    }
}

fn list<'de, D, Wire, T, const MAX: usize>(d: D) -> Result<Arc<[T]>, D::Error>
where
    D: Deserializer<'de>,
    Wire: Deserialize<'de> + Into<T>,
{
    struct Entries<W, T, const N: usize>(std::marker::PhantomData<(W, T)>);

    impl<'de, W: Deserialize<'de> + Into<T>, T, const N: usize> Visitor<'de> for Entries<W, T, N> {
        type Value = Arc<[T]>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "at most {N} fleet entries")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let count = seq.size_hint().unwrap_or(0);
            if count > N {
                return Err(A::Error::invalid_length(count, &self));
            }
            // Postcard can omit the hint for a truncated sequence.
            let mut items = Vec::with_capacity(count);
            while let Some(item) = seq.next_element::<W>()? {
                if items.len() == N {
                    return Err(A::Error::invalid_length(N + 1, &self));
                }
                items.push(item.into());
            }
            Ok(items.into())
        }
    }

    d.deserialize_seq(Entries::<Wire, T, MAX>(std::marker::PhantomData))
}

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
        && slice.strip_suffix(".slice").is_some_and(|name| {
            name == "-"
                || (name.split('-').all(|part| !part.is_empty()) && name.bytes().all(unit_byte))
        })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FleetSnapshot {
    pub header: ComponentHeader,
    pub engine_instance: u128,
    #[serde(deserialize_with = "text::<_, MAX_MACHINE_ID_BYTES>")]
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
    #[serde(deserialize_with = "list::<_, FleetGpu, _, MAX_GPUS>")]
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
    #[serde(deserialize_with = "text::<_, MAX_DEVICE_BYTES>")]
    pub key: Arc<str>,
    pub index: DeviceIdx,
    #[serde(deserialize_with = "text::<_, MAX_DEVICE_BYTES>")]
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
    #[serde(deserialize_with = "optional_key")]
    pub device_key: Option<Arc<str>>,
    pub tone: FleetTone,
    pub value: RuleValue,
    pub since_ns: TimeNs,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FleetHealth {
    pub tone: FleetTone,
    pub since_ns: TimeNs,
    #[serde(deserialize_with = "list::<_, FleetRule, _, MAX_HEALTH_ENTRIES>")]
    pub rules: Arc<[FleetRule]>,
    #[serde(deserialize_with = "list::<_, Coverage, _, MAX_HEALTH_ENTRIES>")]
    pub coverage: Arc<[(RuleSource, Option<Arc<str>>)]>,
    pub window_complete: bool,
    pub cpu_max_pct: Option<f32>,
    #[serde(deserialize_with = "list::<_, Maximum, _, MAX_GPUS>")]
    pub gpu_max_pct: Arc<[(Arc<str>, Option<f32>)]>,
}

#[derive(Deserialize)]
struct UnitFilter(
    #[serde(deserialize_with = "text::<_, MAX_NAME_BYTES>")] Arc<str>,
    #[serde(deserialize_with = "text::<_, MAX_NAME_BYTES>")] Arc<str>,
);

impl From<UnitFilter> for (Arc<str>, Arc<str>) {
    fn from(UnitFilter(slice, glob): UnitFilter) -> Self {
        (slice, glob)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetUnits {
    /// The filters used for this result. A new demand can reuse the same collection.
    #[serde(deserialize_with = "list::<_, UnitFilter, _, MAX_PAIRS>")]
    pub workload_units: Arc<[(Arc<str>, Arc<str>)]>,
    pub sample_ns: TimeNs,
    /// None means the user manager could not list units.
    pub total_matches: Option<u32>,
    #[serde(deserialize_with = "list::<_, FleetUnit, _, MAX_UNITS>")]
    pub active: Arc<[FleetUnit]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetUnit {
    #[serde(deserialize_with = "text::<_, MAX_NAME_BYTES>")]
    pub name: Arc<str>,
    #[serde(deserialize_with = "text::<_, MAX_NAME_BYTES>")]
    pub slice: Arc<str>,
    pub active_since_ns: TimeNs,
    pub cpu_time_ns: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricted_gpu_round_trips_with_a_fleet_v1_peer() {
        use crate::devices::{gpu_access_error, restricted_gpu_key};
        use crate::gpu_proto::InitFailure;
        use crate::remote_proto::{HEADER_LEN, decode_payload, encode_message};
        // Freeze the original v1 field order independently of FleetGpu.
        type OldGpu = (
            String,
            u16,
            String,
            Option<f32>,
            MemoryKind,
            Option<u64>,
            Option<u64>,
        );
        let gpu = FleetGpu {
            key: restricted_gpu_key("0000:01:00.0"),
            index: DeviceIdx(4),
            label: "NVIDIA GPU 2882".into(),
            utilization_pct: None,
            memory_kind: MemoryKind::Unknown,
            vram_used_bytes: None,
            vram_total_bytes: None,
        };
        let mut frame = Vec::new();
        encode_message(&gpu, &mut frame).unwrap();
        let mut old: OldGpu = decode_payload(&frame[HEADER_LEN..]).unwrap();
        assert_eq!(old.2, "NVIDIA GPU 2882");
        assert_eq!((old.3, old.5, old.6), (None, None, None));
        assert_eq!(gpu_access_error(&old.0), Some(InitFailure::NoPermission));
        old.0 = "gpu:0000:01:00.0".into();
        old.3 = Some(0.);
        frame.clear();
        encode_message(&old, &mut frame).unwrap();
        let current: FleetGpu = decode_payload(&frame[HEADER_LEN..]).unwrap();
        assert_eq!(gpu_access_error(&current.key), None);
        assert_eq!(current.utilization_pct, Some(0.));
    }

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
            ("-.slice", "*", 1, true),
            ("a-b.slice", "x@?.service", 1, true),
            ("a--b.slice", "*", 1, false),
            ("a-.slice", "*", 1, false),
            ("-a.slice", "*", 1, false),
            ("bad/name.slice", "*", 1, false),
            (&format!("{}.slice", "a".repeat(59)), "*", 1, false),
            ("builds.slice", "job-[0-9]", 1, false),
            ("builds.slice", "job-\0", 1, false),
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
