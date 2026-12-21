//! Local settings.toml only. Layouts and engine settings have separate schemas.
use serde::{Deserialize, Deserializer, Serialize, de::Error};
use std::{collections::HashSet, fmt, path::Path};

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadSource {
    pub id: String,
    pub command: Vec<String>,
    #[serde(default = "refresh")]
    pub refresh_seconds: u32,
    #[serde(default = "timeout")]
    pub timeout_seconds: u32,
}

fn refresh() -> u32 {
    5
}
fn timeout() -> u32 {
    2
}

impl fmt::Debug for WorkloadSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkloadSource")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

pub(super) fn read<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<WorkloadSource>, D::Error> {
    let sources = Vec::<WorkloadSource>::deserialize(d)?;
    let mut ids = HashSet::new();
    for source in &sources {
        if source.id.trim().is_empty()
            || source.id.contains('\0')
            || !ids.insert(&source.id)
            || !source
                .command
                .first()
                .is_some_and(|p| Path::new(p).is_absolute())
            || source.command.iter().any(|arg| arg.contains('\0'))
            || source.refresh_seconds == 0
            || !(1..=2).contains(&source.timeout_seconds)
        {
            return Err(D::Error::custom("invalid fleet workload source"));
        }
    }
    Ok(sources)
}

#[cfg(test)]
mod tests {
    use crate::settings::Settings;

    const SOURCE: &str =
        "[[fleet.workload_sources]]\nid='local'\ncommand=['/bin/example', 'literal argument']\n";

    #[test]
    fn local_settings_round_trip_without_debugging_argv() {
        let settings: Settings = toml::from_str(SOURCE).unwrap();
        let sources = &settings.fleet.workload_sources;
        assert_eq!(
            (sources[0].refresh_seconds, sources[0].timeout_seconds),
            (5, 2)
        );
        assert!(!format!("{settings:?}").contains("literal argument"));
        let saved = toml::to_string(&settings).unwrap();
        assert_eq!(
            &toml::from_str::<Settings>(&saved)
                .unwrap()
                .fleet
                .workload_sources,
            sources
        );
        assert!(
            toml::from_str::<Settings>("[fleet.low_activity]")
                .unwrap()
                .fleet
                .workload_sources
                .is_empty()
        );
    }

    #[test]
    fn reject_invalid_sources_before_polling() {
        for text in [
            SOURCE.repeat(2),
            SOURCE.replace("local", " "),
            SOURCE.replace("/bin/example", "relative"),
            SOURCE.replace("['/bin/example', 'literal argument']", "[]"),
            SOURCE.replace("'literal argument'", r#""bad\u0000arg""#),
            SOURCE.replace("command", "cmd"),
            format!("{SOURCE}refresh_seconds=0"),
            format!("{SOURCE}timeout_seconds=0"),
            format!("{SOURCE}timeout_seconds=3"),
            format!("{SOURCE}timeout_seconds='1'"),
        ] {
            assert!(toml::from_str::<Settings>(&text).is_err());
        }
    }
}
