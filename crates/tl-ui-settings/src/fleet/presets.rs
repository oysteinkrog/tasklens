//! All machines presets (UI-FLT-012). Only edited layouts need a saved definition.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetId {
    #[default]
    Overview,
    Trouble,
    Capacity,
    Gpu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetColumn {
    Host,
    State,
    Cpu,
    Ram,
    Gpu,
    Vram,
    Workload,
}

impl FleetColumn {
    pub const ALL: [Self; 7] = [
        Self::Host,
        Self::State,
        Self::Cpu,
        Self::Ram,
        Self::Gpu,
        Self::Vram,
        Self::Workload,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum FleetSort {
    HostOrder,
    LowActivityFirst,
    Column {
        column: FleetColumn,
        ascending: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetParts {
    pub strip: bool,
    pub queue_line: bool,
    pub table: bool,
    pub workloads: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FleetFilters {
    pub trouble_only: bool,
    pub low_cpu: bool,
    pub low_gpu: bool,
    pub low_activity: bool,
    pub no_running_workload: bool,
    pub free_ram: bool,
    pub free_vram: bool,
    pub min_ram_gib: u32,
    pub min_vram_gib: u32,
}

impl Default for FleetFilters {
    fn default() -> Self {
        Self {
            trouble_only: false,
            low_cpu: false,
            low_gpu: false,
            low_activity: false,
            no_running_workload: false,
            free_ram: false,
            free_vram: false,
            min_ram_gib: 8,
            min_vram_gib: 4,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetLayout {
    pub parts: FleetParts,
    pub columns: Vec<FleetColumn>,
    pub sort: FleetSort,
    pub group_by_role: bool,
    pub filters: FleetFilters,
    pub fold_calm: bool,
    pub heat: bool,
    pub expand_gpus: bool,
}

impl PresetId {
    pub fn layout(self) -> FleetLayout {
        use PresetId::*;
        FleetLayout {
            parts: FleetParts {
                strip: matches!(self, Overview | Trouble),
                queue_line: self == Overview,
                table: true,
                workloads: matches!(self, Overview | Capacity),
            },
            columns: FleetColumn::ALL.to_vec(),
            sort: match self {
                Overview | Gpu => FleetSort::HostOrder,
                Trouble => FleetSort::Column {
                    column: FleetColumn::State,
                    ascending: true,
                },
                Capacity => FleetSort::LowActivityFirst,
            },
            group_by_role: false,
            filters: FleetFilters {
                trouble_only: self == Trouble,
                ..Default::default()
            },
            fold_calm: false,
            heat: false,
            expand_gpus: self == Gpu,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FleetPresets {
    pub selected: PresetId,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    overrides: BTreeMap<PresetId, FleetLayout>,
}

impl FleetPresets {
    pub fn current(&self) -> FleetLayout {
        self.overrides
            .get(&self.selected)
            .cloned()
            .unwrap_or_else(|| self.selected.layout())
    }

    pub fn edit(&mut self) -> &mut FleetLayout {
        self.overrides
            .entry(self.selected)
            .or_insert_with(|| self.selected.layout())
    }

    pub fn reset(&mut self) {
        self.overrides.remove(&self.selected);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    #[test]
    fn built_ins_and_saved_overrides() {
        use FleetColumn::*;
        use FleetSort::*;
        use PresetId::{Capacity, Overview, Trouble};
        let mut settings: Settings = toml::from_str("").unwrap();
        assert_eq!(settings.fleet.presets.selected, Overview);
        for (id, parts, sort) in [
            (Overview, [true, true, true, true], HostOrder),
            (
                Trouble,
                [true, false, true, false],
                Column {
                    column: State,
                    ascending: true,
                },
            ),
            (Capacity, [false, false, true, true], LowActivityFirst),
            (PresetId::Gpu, [false, false, true, false], HostOrder),
        ] {
            let presets = &mut settings.fleet.presets;
            presets.selected = id;
            let original = presets.current();
            let p = original.parts;
            assert_eq!([p.strip, p.queue_line, p.table, p.workloads], parts);
            assert_eq!(original.sort, sort);
            assert_eq!(
                original.columns,
                [Host, State, Cpu, Ram, Gpu, Vram, Workload]
            );
            assert_eq!(original.expand_gpus, id == PresetId::Gpu);
            assert!(!original.heat && !original.fold_calm && !original.group_by_role);
            assert_eq!(
                original.filters,
                FleetFilters {
                    trouble_only: id == Trouble,
                    ..Default::default()
                }
            );
            let edited = presets.edit();
            edited.parts.table = false;
            edited.columns = vec![Host, Ram];
            edited.sort = Column {
                column: Ram,
                ascending: false,
            };
            edited.group_by_role = true;
            edited.filters.free_ram = true;
            edited.filters.min_ram_gib = 12;
            edited.fold_calm = true;
            edited.heat = true;
            edited.expand_gpus = !edited.expand_gpus;
            let saved = toml::to_string(&settings).unwrap();
            let mut loaded: Settings = toml::from_str(&saved).unwrap();
            assert_eq!(loaded.fleet.presets, settings.fleet.presets);
            loaded.fleet.presets.reset();
            assert_eq!(loaded.fleet.presets.current(), original);
            if id != Overview {
                loaded.fleet.presets.selected = Overview;
                assert!(loaded.fleet.presets.current().heat);
            }
        }
    }
}
