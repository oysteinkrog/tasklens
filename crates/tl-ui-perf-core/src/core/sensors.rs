//! Fan sensor lookups (PERF-077).

use std::sync::Arc;

use tl_model::devices::DeviceIdentity;
use tl_model::ids::DeviceIdx;
use tl_model::snapshot::Snapshot;

/// `<hwmon name>:<device path>:temp<n>`, the persistent key of a temperature sensor without its
/// `sensor:` prefix (table (a) `[fans]`).
pub type SensorRef = Arc<str>;

/// The fan's chip and path (`<hwmon name>:<path>`) and index from its persistent key
/// `fan:<chip>:<path>:<n>`.
pub fn fan_key_parts(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix("fan:")?.rsplit_once(':')
}

/// The default sensor of the fan with persistent key `fan_key` (PERF-077): the temperature
/// `temp<n>` of the same chip and path, only when the chip has exactly one fan.
pub fn default_sensor(snap: &Snapshot, fan_key: &str) -> Option<SensorRef> {
    let (chip_path, n) = fan_key_parts(fan_key)?;
    let fans = snap
        .devices
        .entries
        .iter()
        .filter(|e| matches!(e.identity, DeviceIdentity::Fan { .. }))
        .filter(|e| fan_key_parts(&e.persistent_key).is_some_and(|(c, _)| c == chip_path))
        .count();
    if fans != 1 {
        return None;
    }
    let sensor = format!("{chip_path}:temp{n}");
    sensor_device(snap, &sensor).map(|_| SensorRef::from(sensor))
}

/// The catalog device of `sensor` (a [`SensorRef`]).
pub fn sensor_device(snap: &Snapshot, sensor: &str) -> Option<DeviceIdx> {
    snap.devices
        .entries
        .iter()
        .find(|e| {
            e.persistent_key
                .strip_prefix("sensor:")
                .is_some_and(|k| k == sensor)
        })
        .map(|e| e.idx)
}
