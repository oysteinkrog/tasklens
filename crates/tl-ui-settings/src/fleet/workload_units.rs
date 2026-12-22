use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tl_model::fleet::FleetDemand;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    slice: Arc<str>,
    unit_glob: Arc<str>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct WorkloadUnits(#[serde(deserialize_with = "read")] Vec<Entry>);

impl Default for WorkloadUnits {
    fn default() -> Self {
        Self(
            FleetDemand::default()
                .workload_units
                .iter()
                .map(|(slice, unit_glob)| Entry {
                    slice: slice.clone(),
                    unit_glob: unit_glob.clone(),
                })
                .collect(),
        )
    }
}

fn read<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Entry>, D::Error> {
    let entries = WorkloadUnits(Vec::deserialize(d)?);
    if !entries
        .demand(FleetDemand::default().for_minutes)
        .is_valid()
    {
        return Err(serde::de::Error::custom("invalid fleet workload units"));
    }
    Ok(entries.0)
}

impl WorkloadUnits {
    fn demand(&self, for_minutes: u8) -> FleetDemand {
        FleetDemand {
            for_minutes,
            workload_units: self
                .0
                .iter()
                .map(|e| (e.slice.clone(), e.unit_glob.clone()))
                .collect(),
        }
    }
}

impl super::FleetSettings {
    pub fn demand(&self) -> FleetDemand {
        self.workload_units.demand(if self.low_activity.is_valid() {
            self.low_activity.for_minutes
        } else {
            FleetDemand::default().for_minutes
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::settings::Settings;
    use tl_model::fleet::FleetDemand;

    #[test]
    fn workload_pairs_round_trip_and_validate() {
        let parse = |s: &str| toml::from_str::<Settings>(s);
        assert_eq!(parse("").unwrap().fleet.demand(), FleetDemand::default());
        let entry = "[[fleet.workload_units]]\nslice='jobs.slice'\nunit_glob='a?.service'\n";
        let settings = parse(&entry.repeat(4)).unwrap();
        let saved = toml::to_string(&settings).unwrap();
        assert!(saved.contains("[[fleet.workload_units]]"));
        assert_eq!(parse(&saved).unwrap().fleet, settings.fleet);
        assert!(
            parse("[fleet]\nworkload_units=[]")
                .unwrap()
                .fleet
                .demand()
                .workload_units
                .is_empty()
        );
        for bad in [
            entry.repeat(5),
            entry.replace("jobs.slice", "*"),
            entry.replace("a?", "[x]"),
            entry.replace("a?", &"x".repeat(65)),
        ] {
            assert!(parse(&bad).is_err());
        }
    }
}
