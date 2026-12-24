use super::*;
use gpui_kit::{RenderOnce, WeakEntity};
use tl_ui_kit::components::checkbox::TlCheckbox;
use tl_ui_kit::components::select::{TlSelect, TlSelectItem, TlSelectState};

const ITEMS: [(PresetId, &str); 4] = [
    (PresetId::Overview, "fleet-preset-overview"),
    (PresetId::Trouble, "fleet-preset-trouble"),
    (PresetId::Capacity, "fleet-preset-capacity"),
    (PresetId::Gpu, "fleet-preset-gpu"),
];

#[derive(IntoElement)]
pub(super) struct PresetMenu(pub WeakEntity<FleetPage>);

impl RenderOnce for PresetMenu {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let selected = TlSettings::settings(cx).fleet.presets.selected;
        let mut items = Vec::new();
        let mut value = "";
        for (id, key) in ITEMS {
            if id == selected {
                value = key;
            }
            items.push(TlSelectItem::new(key, tr(cx, key)));
        }
        items.push(TlSelectItem::new("reset", tr(cx, "fleet-preset-reset")));
        let state = window.use_keyed_state("fleet-presets", cx, |_, cx| {
            TlSelectState::new(items.clone(), Some(value), cx)
        });
        state.update(cx, |st, cx| {
            if !st
                .items()
                .iter()
                .map(|i| &i.label)
                .eq(items.iter().map(|i| &i.label))
            {
                st.set_items(items, cx);
            }
            st.set_selected_value(value, cx);
        });
        let m = metrics(cx);
        let target = self.0.clone();
        let groups = self.0.clone();
        let grouped = groups
            .read_with(cx, |page, _| page.preset.group_by_role)
            .unwrap_or(false);
        let heat = self
            .0
            .read_with(cx, |page, _| page.preset.heat)
            .unwrap_or(false);
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(m.sp[4])
            .p(m.sp[2])
            .child(
                TlSelect::new("FleetPreset", &state)
                    .compact()
                    .aria_label(tr(cx, "fleet-preset"))
                    .on_change(move |picked, window, cx| {
                        let _ = self.0.update(cx, |page, cx| {
                            page.focus.focus(window, cx);
                            if picked == "reset" {
                                TlSettings::update(cx, |d| d.settings.fleet.presets.reset());
                                page.apply_preset(cx);
                            } else if let Some((id, _)) =
                                ITEMS.iter().find(|(_, key)| picked == *key)
                            {
                                page.select_preset(*id, cx);
                            }
                        });
                    }),
            )
            .child(
                div().tl_selector(|| "FleetGrouping".into()).child(
                    TlCheckbox::new("fleet-group-by-role")
                        .inline(true)
                        .label(tr(cx, "fleet-group-by-role"))
                        .checked(Some(grouped))
                        .on_change(move |enabled, _, cx| {
                            let _ = groups.update(cx, |page, cx| {
                                let anchor = page.list.anchor(cx);
                                TlSettings::update(cx, |d| {
                                    d.settings.fleet.presets.edit().group_by_role = enabled
                                });
                                page.preset.group_by_role = enabled;
                                page.list.grouped = enabled;
                                page.list.expanded_groups.clear();
                                page.restore_list(anchor, cx);
                                cx.notify();
                            });
                        }),
                ),
            )
            .child(
                div().tl_selector(|| "FleetHeat".into()).child(
                    TlCheckbox::new("fleet-heat")
                        .inline(true)
                        .label(tr(cx, "fleet-heat"))
                        .checked(Some(heat))
                        .on_change(move |enabled, _, cx| {
                            let _ = target.update(cx, |page, cx| {
                                TlSettings::update(cx, |d| {
                                    d.settings.fleet.presets.edit().heat = enabled
                                });
                                page.preset.heat = enabled;
                                page.refresh_rows(cx);
                                cx.notify();
                            });
                        }),
                ),
            )
    }
}

impl FleetPage {
    pub fn preset(&self) -> &FleetLayout {
        &self.preset
    }

    pub fn select_preset(&mut self, id: PresetId, cx: &mut Context<Self>) {
        TlSettings::update(cx, |d| d.settings.fleet.presets.selected = id);
        self.apply_preset(cx);
    }

    fn apply_preset(&mut self, cx: &mut Context<Self>) {
        let next = TlSettings::settings(cx).fleet.presets.current();
        let parts_changed = self.preset.parts != next.parts;
        let columns_changed = self.preset.columns != next.columns;
        if columns_changed {
            self.columns = Rc::new(columns(&next.columns, cx));
        }
        if columns_changed || self.preset.heat != next.heat {
            self.refresh_rows(cx);
        }
        self.preset = next;
        if parts_changed {
            self.sync_parts(cx);
        }
        self.set_visible(self.visible, cx);
        self.apply_order(cx);
    }

    fn refresh_rows(&self, cx: &mut Context<Self>) {
        for block in &self.list.blocks {
            for view in std::iter::once(&block.view).chain(&block.children) {
                view.update(cx, |row, cx| {
                    row.columns = self.columns.clone();
                    cx.notify();
                });
            }
        }
    }

    pub(super) fn apply_order(&mut self, cx: &mut Context<Self>) {
        let sort = match self.preset.sort {
            FleetSort::Column { column, ascending } => Some((TableField(column), ascending)),
            _ => None,
        };
        self.apply_table_preset(
            sort,
            self.preset.sort == FleetSort::LowActivityFirst,
            self.preset.expand_gpus,
            cx,
        );
    }
}

#[derive(IntoElement)]
pub(super) struct FilterBar(pub WeakEntity<FleetPage>);

impl RenderOnce for FilterBar {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        use gpui_kit::component::input::InputState;
        use tl_ui_kit::components::stepper::TlStepper;
        use tl_ui_settings::fleet::FleetFilters;

        let layout = TlSettings::settings(cx).fleet.presets.current();
        let mut f = layout.filters;
        let m = *metrics(cx);
        let mut bar = div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap(m.sp[4])
            .px(m.sp[2])
            .pb(m.sp[2]);
        type Toggle = (&'static str, fn(&mut FleetFilters) -> &mut bool);
        let toggles: [Toggle; 7] = [
            ("fleet-low-cpu", |f| &mut f.low_cpu),
            ("fleet-low-gpu", |f| &mut f.low_gpu),
            ("fleet-filter-low", |f| &mut f.low_activity),
            ("fleet-idle-units", |f| &mut f.no_running_workload),
            ("fleet-trouble-only", |f| &mut f.trouble_only),
            ("fleet-free-ram", |f| &mut f.free_ram),
            ("fleet-free-vram", |f| &mut f.free_vram),
        ];
        for (key, field) in toggles {
            let page = self.0.clone();
            let checked = *field(&mut f);
            let mut control = div().flex().items_center().gap(m.sp[1]).child(
                div().tl_selector(|| key.into()).child(
                    TlCheckbox::new(key)
                        .inline(true)
                        .label(tr(cx, key))
                        .checked(Some(checked))
                        .on_change(move |on, _, cx| {
                            let _ = page
                                .update(cx, |page, cx| page.edit_filters(|f| *field(f) = on, cx));
                        }),
                ),
            );
            if matches!(key, "fleet-free-ram" | "fleet-free-vram") {
                let ram = key == "fleet-free-ram";
                let id = if ram { "FleetMinRam" } else { "FleetMinVram" };
                let input = window.use_keyed_state(id, cx, InputState::new);
                let page = self.0.clone();
                control = control.child(
                    TlStepper::new(id, &input)
                        .aria_label(tr(cx, key))
                        .range(0, i64::from(u32::MAX), 1)
                        .value(i64::from(if ram { f.min_ram_gib } else { f.min_vram_gib }))
                        .suffix("GiB")
                        .on_change(move |n, _, cx| {
                            let _ = page.update(cx, |page, cx| {
                                page.edit_filters(
                                    |f| {
                                        if ram {
                                            f.min_ram_gib = n as u32
                                        } else {
                                            f.min_vram_gib = n as u32
                                        }
                                    },
                                    cx,
                                )
                            });
                        }),
                );
            }
            bar = bar.child(control);
        }
        bar.child(
            div().tl_selector(|| "FleetFoldCalm".into()).child(
                TlCheckbox::new("fleet-fold-calm")
                    .inline(true)
                    .label(tr(cx, "fleet-fold-calm"))
                    .checked(Some(layout.fold_calm))
                    .on_change(move |on, _, cx| {
                        let _ = self.0.update(cx, |page, cx| {
                            let anchor = page.list.anchor(cx);
                            TlSettings::update(cx, |d| {
                                d.settings.fleet.presets.edit().fold_calm = on
                            });
                            page.preset.fold_calm = on;
                            page.list.folding = on;
                            page.list.expanded_groups.clear();
                            page.restore_list(anchor, cx);
                            cx.notify();
                        });
                    }),
            ),
        )
    }
}
