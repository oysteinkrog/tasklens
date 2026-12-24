//! UI-FLT-017 reads the registry independently of table membership.
use super::*;
use gpui_kit::WeakEntity;
use tl_ui_base::fleet::{FleetChange, FleetEvent};

const LIMIT: usize = 6;

pub(super) struct Strip {
    hosts: Entity<FleetList>,
    page: WeakEntity<FleetPage>,
    window: gpui_kit::AnyWindowHandle,
    registry: Option<Subscription>,
    pending: bool,
    rebind: bool,
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    refreshes: usize,
    watches: Vec<Subscription>,
    entries: Vec<(Arc<str>, SharedString)>,
    more: Option<SharedString>,
    timer: Option<Task<()>>,
}

impl Strip {
    pub(super) fn new(
        hosts: Entity<FleetList>,
        page: WeakEntity<FleetPage>,
        window: &Window,
    ) -> Self {
        Self {
            hosts,
            page,
            window: window.window_handle(),
            registry: None,
            pending: false,
            rebind: false,
            #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
            refreshes: 0,
            watches: Vec::new(),
            entries: Vec::new(),
            more: None,
            timer: None,
        }
    }

    fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if visible == self.registry.is_some() {
            return;
        }
        if visible {
            self.registry = Some(cx.subscribe(&self.hosts, |strip, _, _: &FleetChange, cx| {
                strip.rebind = true;
                strip.schedule(cx);
            }));
            self.bind(cx);
            self.refresh(cx);
        } else {
            self.registry = None;
            self.watches.clear();
            self.timer = None;
        }
    }

    fn schedule(&mut self, cx: &mut Context<Self>) {
        if self.pending || self.registry.is_none() {
            return;
        }
        self.pending = true;
        let window = self.window;
        let strip = cx.weak_entity();
        // A host event can arrive while the window is already borrowed.
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, _| {
                window.on_next_frame(move |_, cx| {
                    let _ = strip.update(cx, |strip, cx| {
                        strip.pending = false;
                        if strip.registry.is_some() {
                            if strip.rebind {
                                strip.bind(cx);
                            }
                            strip.refresh(cx);
                        }
                    });
                });
            });
        });
    }

    fn bind(&mut self, cx: &mut Context<Self>) {
        self.rebind = false;
        self.watches.clear();
        for i in 0..self.hosts.read(cx).entries.len() {
            let state = self.hosts.read(cx).entries[i].state.clone();
            let mut troubled = state.read(cx).display().tone.trouble();
            self.watches.push(
                cx.subscribe(&state, move |strip, state, _: &FleetEvent, cx| {
                    // Durations can change order even inside a displayed ten-second bucket.
                    let next = state.read(cx).display().tone.trouble();
                    if troubled || next {
                        strip.schedule(cx);
                    }
                    troubled = next;
                }),
            );
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
        {
            self.refreshes += 1;
        }
        let now = cx.background_executor().now();
        let mut ranked = self
            .hosts
            .read(cx)
            .entries
            .iter()
            .filter_map(|host| {
                let state = host.state.read(cx);
                state
                    .display()
                    .tone
                    .trouble()
                    .then(|| (interaction::state_key(state, now), host))
            })
            .collect::<Vec<_>>();
        ranked.sort_unstable_by(|(a, x), (b, y)| a.cmp(b).then_with(|| x.id.cmp(&y.id)));
        let more = (ranked.len() > LIMIT).then(|| {
            tl_ui_base::i18n::tr_args(
                cx,
                "fleet-strip-more",
                &[("n", ((ranked.len() - LIMIT) as u64).into())],
            )
        });
        let mut wait = None;
        let entries = ranked
            .into_iter()
            .take(LIMIT)
            .map(|((_, std::cmp::Reverse(age), _), host)| {
                let state = host.state.read(cx);
                let seconds = age.as_secs() / 10 * 10;
                if state.failure.is_some() || state.legacy_since.is_some() {
                    let remaining = Duration::from_secs(seconds + 10) - age;
                    wait = Some(remaining.min(wait.unwrap_or(remaining)));
                }
                let reason = values::primary_text(state.display(), seconds, cx);
                (
                    host.id.clone(),
                    SharedString::from(format!("{} · {reason}", host.name)),
                )
            })
            .collect::<Vec<_>>();
        self.timer = wait.map(|delay| {
            let timer = cx.background_executor().timer(delay);
            cx.spawn(async move |this, cx| {
                timer.await;
                let _ = this.update(cx, |strip, cx| strip.schedule(cx));
            })
        });
        if self.entries != entries || self.more != more {
            self.entries = entries;
            self.more = more;
            cx.notify();
        }
    }
}

impl Render for Strip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let m = metrics(cx);
        let theme = current(cx);
        let hover = theme.row_hover;
        let mut line = div()
            .id("FleetAttention")
            .flex()
            .items_center()
            .size_full()
            .overflow_x_scroll()
            .text_color(theme.text_primary)
            .gap(m.sp[2]);
        *line.text_style() = tl_ui_base::text::style::t_sm(m);
        if self.entries.is_empty() {
            return line
                .text_color(theme.text_secondary)
                .px(m.sp[4])
                .tl_selector(|| "fleet-no-trouble".into())
                .child(tr(cx, "fleet-no-trouble"));
        }
        for (id, label) in &self.entries {
            let page = self.page.clone();
            let id = id.clone();
            let key = format!("FleetAttention-{id}");
            line = line.child(
                div()
                    .id(SharedString::from(key.clone()))
                    .tl_selector(|| key)
                    .role(Role::Button)
                    .aria_label(label.clone())
                    .cursor_pointer()
                    .flex_none()
                    .whitespace_nowrap()
                    .px(m.sp[4])
                    .hover(move |s| s.bg(hover))
                    .child(label.clone())
                    .on_click(move |ev, window, cx| {
                        let _ = page.update(cx, |page, cx| {
                            page.focus.focus(window, cx);
                            page.select_row(&id, true, true, cx);
                            if ev.click_count() == 2 && page.selected_host() == Some(id.as_ref()) {
                                page.open(window, cx);
                            }
                        });
                    }),
            );
        }
        line.children(
            self.more
                .clone()
                .map(|label| div().flex_none().whitespace_nowrap().child(label)),
        )
    }
}

impl FleetPage {
    pub(in crate::window) fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.visible = visible;
        self.attention.update(cx, |strip, cx| {
            strip.set_visible(visible && self.preset.parts.strip, cx)
        });
    }
}

#[cfg(any(test, debug_assertions, feature = "test-hooks"))]
impl FleetPage {
    pub fn attention_refreshes(&self, cx: &App) -> usize {
        self.attention.read(cx).refreshes
    }

    pub fn attention_labels(&self, cx: &App) -> Vec<SharedString> {
        let strip = self.attention.read(cx);
        strip
            .entries
            .iter()
            .map(|(_, label)| label.clone())
            .chain(strip.more.clone())
            .collect()
    }
}
