//! Keep queue failures and their age independent of the table header and rows.
use gpui_kit::{
    App, Context, Entity, IntoElement, ParentElement, Render, SharedString, Styled, Subscription,
    Task, Window, div,
};
use std::time::{Duration, Instant};
use tl_ui_base::{
    i18n::tr_args,
    queue::QueueState,
    theme::{current, metrics},
};

pub(super) struct QueueStatus {
    queues: Entity<QueueState>,
    _subscription: Subscription,
    timer: Option<Task<()>>,
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub(super) drawn: Vec<SharedString>,
}

impl QueueStatus {
    pub(super) fn new(queues: Entity<QueueState>, cx: &mut Context<Self>) -> Self {
        Self {
            _subscription: cx.observe(&queues, |status: &mut Self, _, cx| {
                status.timer = None;
                cx.notify();
            }),
            queues,
            timer: None,
            #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
            drawn: Vec::new(),
        }
    }
}

fn message(source: &str, age: Option<Duration>, cx: &App) -> SharedString {
    let source = ("source", source.into());
    let Some(age) = age else {
        return tr_args(cx, "fleet-queue-unavailable", &[source]);
    };
    let seconds = age.as_secs();
    let (key, n) = if seconds < 60 {
        ("fleet-seconds", seconds)
    } else {
        ("fleet-minutes", seconds / 60)
    };
    let age = tr_args(cx, key, &[("n", n.into())]);
    tr_args(
        cx,
        "fleet-queue-last-good",
        &[source, ("age", age.to_string().into())],
    )
}

impl Render for QueueStatus {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = Instant::now();
        let mut ticking = false;
        let lines: Vec<_> = self
            .queues
            .read(cx)
            .unavailable(now)
            .map(|(id, age)| {
                ticking |= age.is_some();
                message(id, age, cx)
            })
            .collect();
        if ticking && self.timer.is_none() {
            let timer = cx.background_executor().timer(Duration::from_secs(1));
            self.timer = Some(cx.spawn(async move |this, cx| {
                timer.await;
                let _ = this.update(cx, |status, cx| {
                    status.timer = None;
                    cx.notify();
                });
            }));
        }
        #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
        {
            self.drawn.clone_from(&lines);
        }
        div()
            .flex_none()
            .text_color(current(cx).text_primary)
            .text_size(metrics(cx).text.sm)
            .children(lines.into_iter().map(|line| div().child(line)))
    }
}
