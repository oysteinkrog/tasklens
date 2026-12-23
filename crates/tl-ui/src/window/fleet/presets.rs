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
                            TlSettings::update(cx, |d| {
                                let presets = &mut d.settings.fleet.presets;
                                if picked == "reset" {
                                    presets.reset();
                                } else if let Some((id, _)) =
                                    ITEMS.iter().find(|(_, key)| picked == *key)
                                {
                                    presets.selected = *id;
                                }
                            });
                            page.apply_preset(cx);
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
                                page.list.restore(anchor, cx);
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

    fn apply_preset(&mut self, cx: &mut Context<Self>) {
        let next = TlSettings::settings(cx).fleet.presets.current();
        if self.preset.parts.queue_line != next.parts.queue_line {
            self.queue_status = Self::queue_view(&self.hosts, next.parts.queue_line, cx);
        }
        let columns_changed = self.preset.columns != next.columns;
        if columns_changed {
            self.columns = Rc::new(columns(&next.columns, cx));
        }
        if columns_changed || self.preset.heat != next.heat {
            self.refresh_rows(cx);
        }
        self.preset = next;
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
