//! Local jobd worker identities (ADR-022 section 12).
use serde::{Deserialize, Deserializer, Serialize, de::Error};
use std::collections::HashSet;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct WorkerMap(Vec<Entry>);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    source_id: String,
    worker_id: String,
    host_id: String,
}

impl<'de> Deserialize<'de> for WorkerMap {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let entries = Vec::<Entry>::deserialize(d)?;
        let mut keys = HashSet::new();
        let mut hosts = HashSet::new();
        for entry in &entries {
            let host = &entry.host_id;
            if entry.source_id.trim().is_empty()
                || entry.worker_id.trim().is_empty()
                || !(host == "local"
                    || host.len() == 32 && host.bytes().all(|b| b.is_ascii_hexdigit()))
                || !keys.insert((&entry.source_id, &entry.worker_id))
                || !hosts.insert(host)
            {
                return Err(D::Error::custom(
                    "Invalid or duplicate fleet worker mapping",
                ));
            }
        }
        Ok(Self(entries))
    }
}

impl WorkerMap {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn host(&self, source: &str, worker: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|e| e.source_id == source && e.worker_id == worker)
            .map(|e| e.host_id.as_str())
    }

    pub fn worker(&self, host: &str) -> Option<(&str, &str)> {
        self.0
            .iter()
            .find(|e| e.host_id == host)
            .map(|e| (e.source_id.as_str(), e.worker_id.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use crate::settings::Settings;
    const LOCAL: &str =
        "[[fleet.worker_map]]\nsource_id='office'\nworker_id='desk'\nhost_id='local'\n";

    #[test]
    fn both_sides_are_unique_and_no_names_are_inferred() {
        let remote = LOCAL.replace("local", "0123456789abcdef0123456789abcdef");
        for bad in [
            remote.clone(),
            LOCAL.replace("office", "other"),
            LOCAL.replace("desk", "home"),
        ] {
            assert!(toml::from_str::<Settings>(&format!("{LOCAL}{bad}")).is_err());
        }
        let text = format!("{LOCAL}{}", remote.replace("office", "other"));
        let settings: Settings = toml::from_str(&text).unwrap();
        let saved = toml::to_string(&settings).unwrap();
        let map = toml::from_str::<Settings>(&saved).unwrap().fleet.worker_map;
        assert_eq!(map.host("office", "desk"), Some("local"));
        assert_eq!(map.worker("local"), Some(("office", "desk")));
        assert_eq!(map.host("office", "local"), None);
        assert_eq!(map.host("unknown", "desk"), None);
    }
}
