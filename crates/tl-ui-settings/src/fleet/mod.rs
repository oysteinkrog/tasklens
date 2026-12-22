//! Client settings for the fleet view (ADR-022).

mod low_activity;
mod workload_sources;
mod workload_units;

pub use workload_units::WorkloadUnits;

pub use workload_sources::WorkloadSource;

pub use low_activity::LowActivity;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FleetSettings {
    pub low_activity: LowActivity,
    pub workload_units: WorkloadUnits,
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "workload_sources::read"
    )]
    pub workload_sources: Vec<WorkloadSource>,
}
