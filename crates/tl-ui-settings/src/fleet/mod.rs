//! Client settings for the fleet view (ADR-022).

mod low_activity;

pub use low_activity::LowActivity;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FleetSettings {
    pub low_activity: LowActivity,
}
