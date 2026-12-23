use super::*;
use gpui_kit::{RenderOnce, WeakEntity};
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
        div().flex().flex_none().p(m.sp[2]).child(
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
        if self.preset.columns != next.columns {
            self.columns = Rc::new(columns(&next.columns, cx));
            for block in &self.list.blocks {
                for view in std::iter::once(&block.view).chain(&block.children) {
                    view.update(cx, |row, cx| {
                        row.columns = self.columns.clone();
                        cx.notify();
                    });
                }
            }
        }
        self.preset = next;
        self.apply_order(cx);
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
