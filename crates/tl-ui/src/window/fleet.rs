//! All reads the registry's shared host states. Only list changes invalidate the page.
use gpui_kit::{
    App, Context, Entity, FocusHandle, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use tl_ui_base::fleet::{FleetEntry, FleetList};
use tl_ui_base::selector::TlSelector;
use tl_ui_base::theme::metrics;

pub struct FleetPage {
    pub focus: FocusHandle,
    hosts: Entity<FleetList>,
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub draws: u64,
}

impl FleetPage {
    pub fn new(hosts: Entity<FleetList>, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            hosts,
            #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
            draws: 0,
        }
    }

    pub fn rows<'a>(&self, cx: &'a App) -> &'a [FleetEntry] {
        &self.hosts.read(cx).entries
    }
}

impl Render for FleetPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
        {
            self.draws += 1;
        }
        let m = metrics(cx);
        div()
            .id("FleetPage")
            .tl_selector(|| "FleetPage".into())
            .track_focus(&self.focus)
            .size_full()
            .overflow_y_scroll()
            .children(
                self.rows(cx)
                    .iter()
                    .map(|entry| {
                        div()
                            .id(("FleetHost", entry.state.entity_id()))
                            .h(px(28. * m.ui_scale))
                            .px(px(8. * m.ui_scale))
                            .flex()
                            .items_center()
                            .child(entry.name.to_string())
                    })
                    .collect::<Vec<_>>(),
            )
    }
}
