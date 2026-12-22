//! All reads the registry's shared host states. Only list changes invalidate the page.
use std::sync::Arc;

use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, StyleRefinement, Styled,
    Subscription, Window, div, px,
};
use tl_ui_base::fleet::{FleetEntry, FleetHostState, FleetList};
use tl_ui_base::i18n::tr;
use tl_ui_base::selector::TlSelector;
use tl_ui_base::theme::metrics;

struct HostRow {
    state: Entity<FleetHostState>,
    name: Arc<str>,
    cpu: Option<u8>,
    _subscription: Subscription,
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    drawn: (u64, SharedString),
}

impl HostRow {
    fn new(name: Arc<str>, state: Entity<FleetHostState>, cx: &mut Context<Self>) -> Self {
        Self {
            name,
            cpu: state.read(cx).display().cpu,
            _subscription: cx.observe(&state, |row, state, cx| {
                let cpu = state.read(cx).display().cpu;
                if row.cpu != cpu {
                    row.cpu = cpu;
                    cx.notify();
                }
            }),
            #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
            drawn: (0, SharedString::default()),
            state,
        }
    }
}

impl Render for HostRow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scale = metrics(cx).ui_scale;
        let value: SharedString = self
            .cpu
            .map_or_else(|| "–".into(), |pct| format!("{pct}%").into());
        #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
        {
            self.drawn = (self.drawn.0 + 1, value.clone());
        }
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_between()
            .px(px(8. * scale))
            .child(self.name.to_string())
            .child(value)
    }
}

pub struct FleetPage {
    pub focus: FocusHandle,
    hosts: Entity<FleetList>,
    views: Vec<Entity<HostRow>>,
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub draws: u64,
}

impl FleetPage {
    pub fn new(hosts: Entity<FleetList>, cx: &mut Context<Self>) -> Self {
        let mut page = Self {
            focus: cx.focus_handle(),
            hosts,
            views: Vec::new(),
            #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
            draws: 0,
        };
        page.sync_rows(cx);
        page
    }

    pub fn rows<'a>(&self, cx: &'a App) -> &'a [FleetEntry] {
        &self.hosts.read(cx).entries
    }

    pub(super) fn sync_rows(&mut self, cx: &mut Context<Self>) {
        let mut old = std::mem::take(&mut self.views);
        for i in 0..self.rows(cx).len() {
            let entry = &self.rows(cx)[i];
            let view = if let Some(ix) = old.iter().position(|v| v.read(cx).state == entry.state) {
                let view = old.swap_remove(ix);
                if view.read(cx).name != entry.name {
                    let name = entry.name.clone();
                    view.update(cx, |row, cx| {
                        row.name = name;
                        cx.notify();
                    });
                }
                view
            } else {
                let state = entry.state.clone();
                let name = entry.name.clone();
                cx.new(|cx| HostRow::new(name, state, cx))
            };
            self.views.push(view);
        }
        cx.notify();
    }

    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub fn drawn_rows(&self, cx: &App) -> Vec<(u64, SharedString)> {
        self.views
            .iter()
            .map(|view| view.read(cx).drawn.clone())
            .collect()
    }

    /// GPUI invalidates the ancestors of a dirty row. Mount the row caches beside
    /// the page cache so a sample leaves the header and the other rows alone.
    pub(super) fn layout(page: &Entity<Self>, cx: &App) -> impl IntoElement + use<> {
        let height = px(28. * metrics(cx).ui_scale);
        let style = StyleRefinement::default().w_full().h(height);
        let this = page.read(cx);
        let rows = this
            .views
            .iter()
            .map(|v| v.clone().cached(style.clone()))
            .collect::<Vec<_>>();
        div()
            .tl_selector(|| "FleetPage".into())
            .track_focus(&this.focus)
            .size_full()
            .flex()
            .flex_col()
            .child(page.clone().cached(style))
            .child(
                div()
                    .id("FleetRows")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(rows),
            )
    }
}

impl Render for FleetPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
        {
            self.draws += 1;
        }
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_between()
            .px(px(8. * metrics(cx).ui_scale))
            .child(tr(cx, "shell-fleet-host"))
            .child(tr(cx, "shell-fleet-cpu"))
    }
}
