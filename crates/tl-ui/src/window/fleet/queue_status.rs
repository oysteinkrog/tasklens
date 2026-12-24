//! Independent, read-only views for the fleet presets (UI-FLT-018 and UI-FLT-019).
use gpui_kit::{
    App, Context, Entity, IntoElement, ParentElement, Render, SharedString, Styled, Subscription,
    Task, Window, div, px, uniform_list,
};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tl_model::fleet::MAX_UNITS;
use tl_ui_base::{
    fleet::{FleetChange, FleetEvent, FleetList},
    hub::UnitCoverage,
    i18n::{Strings, tr, tr_args},
    queue::Snapshot,
    selector::TlSelector,
    theme::{current, metrics},
};
use tl_ui_kit::components::tooltip::{DELAY_CONTROL, HoverTooltip, TlTooltip};
use tl_ui_settings::fleet::WorkerMap;

const LIMIT: usize = 200;

#[derive(Clone, Copy, PartialEq)]
enum Part {
    Failures,
    Line,
    Panel,
}

/// Use one entity per visible part. Drop it when the preset hides that part.
pub struct Workloads {
    hosts: Entity<FleetList>,
    part: Part,
    visible: Option<Vec<Arc<str>>>,
    messages: Vec<SharedString>,
    running: Running,
    waiting: Vec<Row>,
    _language: Subscription,
    timer: Option<Task<()>>,
    _queues: Subscription,
    _list: Subscription,
    samples: Vec<Subscription>,
}

impl Workloads {
    /// For presets showing neither queue component.
    pub(super) fn failures(hosts: Entity<FleetList>, cx: &mut Context<Self>) -> Self {
        Self::new(hosts, Part::Failures, cx)
    }

    pub fn queue_line(hosts: Entity<FleetList>, cx: &mut Context<Self>) -> Self {
        Self::new(hosts, Part::Line, cx)
    }

    pub fn panel(hosts: Entity<FleetList>, cx: &mut Context<Self>) -> Self {
        Self::new(hosts, Part::Panel, cx)
    }

    fn new(hosts: Entity<FleetList>, part: Part, cx: &mut Context<Self>) -> Self {
        let queues = hosts.read(cx).queues.clone();
        let mut view = Self {
            _queues: cx.observe(&queues, |view: &mut Self, _, cx| view.refresh(cx)),
            _list: cx.subscribe(&hosts, |view: &mut Self, _, _: &FleetChange, cx| {
                view.subscribe_hosts(cx);
                view.refresh(cx);
            }),
            hosts,
            part,
            visible: None,
            messages: vec![],
            running: Running::default(),
            waiting: vec![],
            _language: cx.observe_global::<Strings>(|view: &mut Self, cx| view.refresh(cx)),
            timer: None,
            samples: vec![],
        };
        view.subscribe_hosts(cx);
        view.refresh(cx);
        view
    }

    /// Filtering affects only the worker count. None means all configured hosts.
    pub fn set_visible_hosts(&mut self, ids: Option<Vec<Arc<str>>>, cx: &mut Context<Self>) {
        if self.visible == ids {
            return;
        }
        self.visible = ids;
        self.refresh_queue(cx);
    }

    pub fn messages(&self) -> &[SharedString] {
        &self.messages
    }

    fn subscribe_hosts(&mut self, cx: &mut Context<Self>) {
        if self.part != Part::Panel {
            return;
        }
        self.samples.clear();
        for index in 0..self.hosts.read(cx).entries.len() {
            let state = self.hosts.read(cx).entries[index].state.clone();
            self.samples.push(
                cx.subscribe(&state, move |view, state, event: &FleetEvent, cx| {
                    let fleet = view.hosts.read(cx);
                    if !fleet.queues.read(cx).is_visible() {
                        return;
                    }
                    let Some(entry) = fleet.entries.get(index).filter(|e| e.state == state) else {
                        return;
                    };
                    let Some(block) = view.running.blocks.get_mut(index) else {
                        return;
                    };
                    // Queue changes also emit Freshness for each host. Only unit
                    // coverage can change a running row without a new sample.
                    if *event == FleetEvent::Freshness && block.total == state.read(cx).unit_count {
                        return;
                    }
                    if block.update(&Host::read(entry, cx), cx) {
                        cx.notify();
                    }
                }),
            );
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let fleet = self.hosts.read(cx);
        let queues = fleet.queues.read(cx);
        if !queues.is_visible() {
            self.timer = None;
            self.messages.clear();
            self.running = Running::default();
            self.waiting.clear();
            return;
        }
        if self.part == Part::Panel {
            let now = Instant::now();
            let hosts: Vec<_> = fleet
                .entries
                .iter()
                .map(|entry| Host::read(entry, cx))
                .collect();
            let sources = queues
                .queues()
                .filter_map(|(id, q)| Some((id, q.fresh(now)?.0)));
            let next = Running::new(&hosts, sources, &queues.map, cx);
            if !self.running.rows().eq(next.rows()) {
                cx.notify();
            }
            self.running = next;
        }
        self.refresh_queue(cx);
    }

    fn refresh_queue(&mut self, cx: &mut Context<Self>) {
        let fleet = self.hosts.read(cx);
        let queues = fleet.queues.read(cx);
        self.timer = None;
        if !queues.is_visible() {
            return;
        }
        let now = Instant::now();
        let mut messages = vec![];
        let mut waiting = vec![];
        let mut tick = false;
        for (source, receipt) in queues.unavailable(now) {
            tick |= receipt.is_some();
            messages.push(message(source, receipt.map(|r| r.age(now)), cx));
        }
        if self.part != Part::Failures {
            for (id, queue) in queues.queues() {
                let Some((snapshot, receipt)) = queue.fresh(now) else {
                    continue;
                };
                tick = true;
                let shown = snapshot
                    .workers
                    .iter()
                    .filter(|w| {
                        queues.map.host(id, &w.id).is_some_and(|host| {
                            fleet.entries.iter().any(|e| &*e.id == host)
                                && self
                                    .visible
                                    .as_ref()
                                    .is_none_or(|ids| ids.iter().any(|i| &**i == host))
                        })
                    })
                    .count();
                let age = receipt.age(now).as_secs();
                let summary = summary(snapshot, shown, age, self.part, cx);
                messages.push(format!("{id} · {summary}").into());
                if self.part == Part::Panel {
                    waiting.extend(waiting_rows(snapshot, age, cx));
                }
            }
        }
        if self.messages != messages || self.waiting != waiting {
            self.messages = messages;
            self.waiting = waiting;
            cx.notify();
        }
        if tick {
            let timer = cx.background_executor().timer(Duration::from_secs(1));
            self.timer = Some(cx.spawn(async move |this, cx| {
                timer.await;
                let _ = this.update(cx, |view, cx| view.refresh_queue(cx));
            }));
        }
    }
}

fn duration(seconds: u64, cx: &App) -> SharedString {
    let (key, n) = if seconds < 60 {
        ("fleet-seconds", seconds)
    } else {
        ("fleet-minutes", seconds / 60)
    };
    tr_args(cx, key, &[("n", n.into())])
}

fn aged(key: &str, seconds: u64, cx: &App) -> SharedString {
    tr_args(
        cx,
        key,
        &[("age", duration(seconds, cx).to_string().into())],
    )
}

fn message(source: &str, age: Option<Duration>, cx: &App) -> SharedString {
    let source = ("source", source.into());
    match age {
        None => tr_args(cx, "fleet-queue-unavailable", &[source]),
        Some(d) => tr_args(
            cx,
            "fleet-queue-last-good",
            &[
                source,
                ("age", duration(d.as_secs(), cx).to_string().into()),
            ],
        ),
    }
}

fn summary(s: &Snapshot, shown: usize, age: u64, part: Part, cx: &App) -> String {
    let scope = tr_args(
        cx,
        if part == Part::Line {
            "fleet-line-scope"
        } else {
            "fleet-queue-scope"
        },
        &[
            ("scope", s.scope.as_str().into()),
            ("waiting", s.waiting_total.into()),
            ("shown", shown.into()),
            ("total", s.workers_total.into()),
        ],
    );
    let mut parts = vec![];
    if s.waiting_total == 0 && s.starting_total == 0 {
        parts.push(tr(cx, "fleet-queue-empty"));
    } else if part == Part::Line {
        parts.push(tr_args(
            cx,
            "fleet-queue-jobs",
            &[("n", s.waiting_total.into())],
        ));
    }
    if let Some(oldest) = s.oldest_waiting_submitted {
        parts.push(aged(
            "fleet-queue-oldest",
            s.observed_at.saturating_sub(oldest).saturating_add(age),
            cx,
        ));
    }
    parts.push(aged("fleet-queue-updated", age, cx));
    let mut text = parts
        .iter()
        .map(|s| s.as_ref())
        .collect::<Vec<&str>>()
        .join(", ");
    if s.starting_total > 0 {
        let starts = tr_args(cx, "fleet-queue-starts", &[("n", s.starting_total.into())]);
        text.push_str(&format!(" · {starts}"));
    }
    format!("{scope} · {text}")
}

#[derive(Clone, PartialEq)]
struct Row {
    text: SharedString,
    reason: Option<SharedString>,
}

impl Row {
    fn plain(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            reason: None,
        }
    }
}

fn more(rows: &mut Vec<Row>, n: u64, cx: &App) {
    if n > 0 {
        rows.push(Row::plain(tr_args(cx, "fleet-more", &[("n", n.into())])));
    }
}
struct Host<'a> {
    id: &'a str,
    name: &'a str,
    units: UnitCoverage<'a>,
    sample: u64,
}

impl<'a> Host<'a> {
    fn read(entry: &'a tl_ui_base::fleet::FleetEntry, cx: &'a App) -> Self {
        let state = entry.state.read(cx);
        Self {
            id: &entry.id,
            name: &entry.name,
            units: state.unit_coverage(),
            sample: state.sample.as_ref().map_or(0, |s| s.sample_ns),
        }
    }
}

#[derive(Default)]
struct Running {
    heading: Option<Row>,
    blocks: Vec<HostRows>,
    other: Vec<Row>,
}

#[derive(Default)]
struct HostRows {
    total: Option<u32>,
    #[cfg(test)]
    updates: usize,
    by_id: HashMap<String, usize>,
    attempts: Vec<Attempt>,
    rows: Vec<Row>,
}

struct Attempt {
    name: String,
    fallback: Row,
    duplicate: bool,
    matched: bool,
}

impl Running {
    fn rows(&self) -> impl Iterator<Item = &Row> {
        self.heading
            .iter()
            .chain(self.blocks.iter().flat_map(|b| &b.rows))
            .chain(&self.other)
    }

    fn new<'a>(
        hosts: &[Host<'_>],
        sources: impl Iterator<Item = (&'a str, &'a Snapshot)>,
        map: &WorkerMap,
        cx: &App,
    ) -> Self {
        let mut result = Self {
            heading: Some(Row::plain(tr(cx, "fleet-running"))),
            blocks: hosts.iter().map(|_| HostRows::default()).collect(),
            other: vec![],
        };
        let positions: HashMap<_, _> = hosts.iter().enumerate().map(|(i, h)| (h.id, i)).collect();
        for (source, s) in sources {
            let mut counts = HashMap::new();
            for a in s.running.iter().take(LIMIT) {
                *counts.entry((&a.worker, &a.attempt)).or_insert(0usize) += 1;
            }
            for a in s.running.iter().take(LIMIT) {
                let host = map.host(source, &a.worker);
                let duplicate = counts[&(&a.worker, &a.attempt)] > 1;
                let key = if duplicate {
                    "fleet-duplicate"
                } else if host.is_none() {
                    "fleet-unmapped"
                } else {
                    "fleet-unmatched"
                };
                let fallback = Row::plain(format!(
                    "{source} · {} · {} · {} · {}",
                    a.worker,
                    a.name,
                    a.attempt,
                    tr(cx, key)
                ));
                if let Some(&i) = host.and_then(|id| positions.get(id)) {
                    // WorkerMap allows only one (source, worker) for each host.
                    let block = &mut result.blocks[i];
                    block.by_id.insert(a.attempt.clone(), block.attempts.len());
                    block.attempts.push(Attempt {
                        name: a.name.clone(),
                        fallback,
                        duplicate,
                        matched: false,
                    });
                } else {
                    result.other.push(fallback);
                }
            }
            more(&mut result.other, s.cut.running, cx);
        }
        for (block, host) in result.blocks.iter_mut().zip(hosts) {
            block.update(host, cx);
        }
        result
    }
}

impl HostRows {
    fn update(&mut self, host: &Host<'_>, cx: &App) -> bool {
        self.total = match host.units {
            UnitCoverage::Known { total, .. } => Some(total),
            UnitCoverage::Unknown => None,
        };
        #[cfg(test)]
        {
            self.updates += 1;
        }
        for attempt in &mut self.attempts {
            attempt.matched = false;
        }
        let mut rows = self.units(host, cx);
        rows.extend(
            self.attempts
                .iter()
                .filter(|a| !a.matched)
                .map(|a| a.fallback.clone()),
        );
        if rows == self.rows {
            return false;
        }
        self.rows = rows;
        true
    }

    fn units(&mut self, host: &Host<'_>, cx: &App) -> Vec<Row> {
        let mut rows = vec![];
        let UnitCoverage::Known { total, active, .. } = host.units else {
            rows.push(Row::plain(format!(
                "{} · {}",
                host.name,
                tr(cx, "fleet-unknown")
            )));
            return rows;
        };
        let count = tr_args(cx, "fleet-unit-count", &[("n", total.into())]);
        rows.push(Row::plain(format!("{} · {count}", host.name)));
        for unit in active.iter().take(MAX_UNITS) {
            let mut label = unit.name.to_string();
            if let Some(id) = unit
                .name
                .strip_prefix("job-")
                .and_then(|v| v.strip_suffix(".service"))
                && let Some(&index) = self.by_id.get(id)
                && let Some(attempt) = self.attempts.get_mut(index)
                && !attempt.duplicate
            {
                label = format!("{} · {label}", attempt.name);
                attempt.matched = true;
            }
            let elapsed = duration(
                host.sample.saturating_sub(unit.active_since_ns) / 1_000_000_000,
                cx,
            );
            rows.push(Row::plain(format!("{label} · {elapsed}")));
        }
        more(
            &mut rows,
            u64::from(total.saturating_sub(active.len().min(MAX_UNITS) as u32)),
            cx,
        );

        rows
    }
}

fn waiting_rows(s: &Snapshot, age: u64, cx: &App) -> Vec<Row> {
    let mut rows = vec![Row::plain(format!(
        "{} · {}",
        tr(cx, "fleet-waiting"),
        s.queue
    ))];
    let since = |at| s.observed_at.saturating_sub(at).saturating_add(age);
    for w in s.waiting.iter().take(LIMIT) {
        let mut text = w.name.clone();
        if let Some(project) = &w.project {
            text.push_str(&format!(" · {project}"));
        }
        let resources = tr_args(
            cx,
            "fleet-request",
            &[
                ("cores", w.cores.to_string().into()),
                ("ram", w.mem_gib.to_string().into()),
            ],
        );
        text.push_str(&format!(" · {resources}"));
        if w.gpu {
            let gpu = w.vram_gib.map_or_else(
                || tr(cx, "shell-fleet-gpu"),
                |n| tr_args(cx, "fleet-request-vram", &[("vram", n.to_string().into())]),
            );
            text.push_str(&format!(" · {gpu}"));
        }
        text.push_str(&format!(" · {}", duration(since(w.submitted), cx)));
        if let Some(at) = w.reason_at {
            text.push_str(&format!(" · {}", aged("fleet-reason-age", since(at), cx)));
        }
        let reason = if w.starting() {
            Some(tr(cx, "fleet-starting"))
        } else if w.reason_short.is_empty() {
            None
        } else {
            Some(w.reason_short.clone().into())
        };
        rows.push(Row {
            text: text.into(),
            reason,
        });
    }
    more(&mut rows, s.cut.waiting, cx);
    rows
}

fn clip(reason: &SharedString) -> SharedString {
    if let Some((end, _)) = reason.char_indices().nth(80) {
        format!("{}…", &reason[..end]).into()
    } else {
        reason.clone()
    }
}

impl Render for Workloads {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let m = metrics(cx);
        let height = px(28. * m.ui_scale);
        let mut view = div()
            .flex()
            .flex_col()
            .text_color(current(cx).text_primary)
            .text_size(m.text.sm)
            .children(self.messages.iter().enumerate().map(|(i, line)| {
                div().child(gpui_kit::text!(id = ("queue-summary", i), line.clone()))
            }));
        if self.part == Part::Line && !self.messages.is_empty() {
            view = view.tl_selector(|| "FleetQueueLine".into());
        }
        if self.part == Part::Panel {
            let running_count = self.running.rows().count();
            let list = uniform_list(
                "fleet-workloads",
                running_count + self.waiting.len(),
                cx.processor(move |view, range: std::ops::Range<usize>, window, cx| {
                    view.running
                        .rows()
                        .chain(&view.waiting)
                        .enumerate()
                        .skip(range.start)
                        .take(range.len())
                        .map(|(i, row)| {
                            let mut el = div().h(height).flex().items_center().gap_2().child(
                                div().min_w_0().truncate().child(gpui_kit::text!(
                                    id = ("workload-row", i),
                                    row.text.clone()
                                )),
                            );
                            if let Some(reason) = &row.reason {
                                let tip = HoverTooltip::state(("fleet-reason", i), window, cx);
                                let reason_el = div()
                                    .tl_selector(|| format!("FleetReason-{}", i - running_count))
                                    .min_w_0()
                                    .truncate()
                                    .child(gpui_kit::text!(
                                        id = ("workload-reason", i),
                                        clip(reason)
                                    ));
                                el = el.child(HoverTooltip::attach(
                                    &tip,
                                    reason_el,
                                    DELAY_CONTROL,
                                    TlTooltip::text(reason.clone()).build(),
                                    window,
                                    cx,
                                ));
                            }
                            el
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .size_full();
            view = view
                .tl_selector(|| "FleetWorkloads".into())
                .flex_1()
                .min_h_0()
                .child(list);
        } else {
            view = view.flex_none();
        }
        view
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{AppContext as _, TestAppContext};
    use tl_model::fleet::FleetUnit;
    use tl_ui_base::i18n::init_strings;
    use tl_ui_base::queue::{QueueState, jobd};

    const FULL: &str =
        include_str!("../../../../tl-queue/tests/fixtures/jobd-snapshot-fixture.json");
    const CUT: &[u8] =
        include_bytes!("../../../../tl-queue/tests/fixtures/jobd-snapshot-fixture-truncated.json");

    #[gpui_kit::test]
    fn panel_and_line_without_provider(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            init_strings(cx, "en-US");
        });
        for active in ["Default Dark", "Default Light"] {
            let hosts = cx.update(|cx| {
                let theme = tl_ui_settings::settings::ThemeSettings {
                    active: active.into(),
                    ..Default::default()
                };
                tl_ui_base::theme::store::init(cx, &theme, &Default::default(), vec![]);
                let queues = cx.new(|cx| {
                    let mut state = QueueState::default();
                    state.sync(&Default::default(), true, cx);
                    state
                });
                cx.new(|_| FleetList {
                    queues,
                    entries: vec![],
                })
            });
            let (_, window) = cx.add_window_view(|_, cx| {
                let line = Workloads::queue_line(hosts.clone(), cx);
                assert!(line.messages().is_empty());
                line
            });
            window.run_until_parked();
            let (_, window) = cx.add_window_view(|_, cx| {
                let panel = Workloads::panel(hosts, cx);
                assert!(panel.messages().is_empty() && panel.waiting.is_empty());
                assert_eq!(panel.running.heading.as_ref().unwrap().text, "Running");
                panel
            });
            window.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn totals_and_ages(cx: &mut TestAppContext) {
        cx.update(|cx| {
            init_strings(cx, "en-US");
            let s = jobd::parse(CUT).unwrap();
            let line = summary(&s, 2, 3, Part::Line, cx);
            assert!(line.contains("207 jobs waiting"));
            assert!(line.contains("23 starting"));
            assert!(line.contains("updated 3 s ago"));
            let rows = waiting_rows(&s, 3, cx);
            assert_eq!(rows.len(), 202);
            assert_eq!(rows.last().unwrap().text, "30 more");
            let mut s = jobd::parse(FULL.as_bytes()).unwrap();
            s.waiting_total = 7;
            s.workers_total = 12;
            s.oldest_waiting_submitted = Some(s.observed_at - 840);
            let line = summary(&s, 6, 3, Part::Line, cx);
            assert!(line.contains("7 jobs waiting, oldest 14 min, updated 3 s ago"));
            assert!(
                summary(&s, 6, 3, Part::Panel, cx)
                    .contains("Build queue (global), 7 waiting. 6 of 12 workers shown here")
            );
            s.waiting_total = 0;
            s.starting_total = 0;
            s.oldest_waiting_submitted = None;
            let line = summary(&s, 0, 3, Part::Line, cx);
            assert!(line.contains("Queue empty") && !line.contains("oldest"));
            assert_eq!(message("office", None, cx), "office · Queue unavailable");
            assert!(
                message("office", Some(Duration::from_secs(123)), cx)
                    .contains("Last updated 2 min ago")
            );
        });
    }

    #[gpui_kit::test]
    fn redacted_rows_and_tooltips(cx: &mut TestAppContext) {
        cx.update(|cx| {
            init_strings(cx, "en-US");
            let path = format!("/home/fixture/private/{}", "sensitive".repeat(20));
            let raw = FULL.replace(
                "memory: needs 8.2 GiB, 6.1 available",
                &format!("{path} {} end", "details ".repeat(20)),
            );
            let s = jobd::parse(raw.as_bytes()).unwrap();
            let rows = waiting_rows(&s, 3, cx);
            assert!(rows[1].text.contains("reason from 8 s ago"));
            assert!(rows[1].text.contains("8.2 GiB RAM"));
            assert!(rows[5].text.contains("10 GiB VRAM"));
            assert_eq!(rows[2].reason.as_deref(), Some("starting"));
            let full = rows[1].reason.as_ref().unwrap();
            let short = clip(full);
            assert!(full.starts_with("<path>") && full.ends_with("end"));
            assert!(short.starts_with("<path>") && short.ends_with('…'));
            for row in rows {
                for text in std::iter::once(row.text).chain(row.reason) {
                    for forbidden in [
                        "FAKE_CREDENTIAL_FOR_TESTS",
                        "/home/fixture/private",
                        "sensitive",
                        "fits:",
                    ] {
                        assert!(!text.contains(forbidden));
                    }
                }
            }
        });
    }

    fn running<'a>(
        hosts: &[Host<'_>],
        sources: impl Iterator<Item = (&'a str, &'a Snapshot)>,
        map: &WorkerMap,
        cx: &App,
    ) -> Vec<Row> {
        Running::new(hosts, sources, map, cx)
            .rows()
            .cloned()
            .collect()
    }

    #[gpui_kit::test]
    fn remote_attempts_and_coverage(cx: &mut TestAppContext) {
        cx.update(|cx| {
            init_strings(cx, "en-US");
            let map: WorkerMap = serde_json::from_str(
                r#"[{"source_id":"office","worker_id":"home","host_id":"local"}]"#,
            )
            .unwrap();
            let mut s = jobd::parse(FULL.as_bytes()).unwrap();
            s.running[0].worker = "home".into();
            s.running[0].unit = None;
            let units: Vec<_> = s.running[..2]
                .iter()
                .map(|a| FleetUnit {
                    name: format!("job-{}.service", a.attempt).into(),
                    slice: "builds.slice".into(),
                    active_since_ns: 1_000_000_000,
                    cpu_time_ns: None,
                })
                .collect();
            let hosts = [Host {
                id: "local",
                name: "desk",
                sample: 6_000_000_000,
                units: UnitCoverage::Known {
                    total: 4,
                    active: &units,
                    more: 2,
                },
            }];
            let rows = running(&hosts, std::iter::empty(), &map, cx);
            assert!(rows[2].text.starts_with("job-") && rows[2].text.ends_with("5 s"));
            assert_eq!(rows[4].text, "2 more");
            let draw = |source: &str, s: &Snapshot| {
                running(&hosts, std::iter::once((source, s)), &map, cx)
            };
            let rows = draw("office", &s);
            assert!(rows[2].text.starts_with(&s.running[0].name));
            assert!(rows[3].text.starts_with(&s.running[1].name));
            assert!(rows[5].text.contains("unmapped worker"));
            assert!(draw("other", &s)[2].text.starts_with("job-"));
            let unknown = [Host {
                id: "local",
                name: "desk",
                sample: 0,
                units: UnitCoverage::Unknown,
            }];
            let rows = running(&unknown, std::iter::once(("office", &s)), &map, cx);
            assert_eq!(rows[1].text, "desk · unknown");
            assert!(rows[2].text.contains("unmatched attempt"));
            s.running[1].attempt = s.running[0].attempt.clone();
            s.cut.running = 9;
            let rows = draw("office", &s);
            assert_eq!(
                rows.iter()
                    .filter(|r| r.text.contains("duplicate attempt"))
                    .count(),
                2
            );
            assert_eq!(rows.last().unwrap().text, "9 more");
        });
    }
    #[gpui_kit::test]
    fn only_the_sampled_host_updates_while_visible(cx: &mut TestAppContext) {
        let fleet = tl_ui_pagehost::fleet::FakeFleet::new(15);
        let hosts = fleet.install(cx);
        let queues = hosts.read_with(cx, |h, _| h.queues.clone());
        let visible = |cx: &mut TestAppContext, on| {
            queues.update(cx, |q, cx| q.sync(&Default::default(), on, cx))
        };
        visible(cx, true);
        let panel = cx.new(|cx| Workloads::panel(hosts, cx));
        cx.run_until_parked();
        let updates = |cx: &TestAppContext| {
            panel.read_with(cx, |p, _| {
                p.running
                    .blocks
                    .iter()
                    .map(|b| b.updates)
                    .collect::<Vec<_>>()
            })
        };
        let mut expected = updates(cx);
        fleet.publish(3, 1_000_000_000, |_| {});
        cx.run_until_parked();
        expected[3] += 1;
        assert_eq!(updates(cx), expected);
        visible(cx, false);
        fleet.publish(4, 2_000_000_000, |_| {});
        cx.run_until_parked();
        assert!(updates(cx).is_empty());
        visible(cx, true);
        cx.run_until_parked();
        assert_eq!(updates(cx), vec![1; 15]);
    }

    #[gpui_kit::test]
    fn provider_panel_and_open_tooltip_exclude_private_text(cx: &mut TestAppContext) {
        use gpui_kit::Modifiers;
        use tl_ui_settings::fleet::{FleetSettings, WorkloadSource};
        cx.executor().allow_parking();
        let hosts = tl_ui_pagehost::fleet::FakeFleet::new(1).install(cx);
        let queues = hosts.read_with(cx, |h, _| h.queues.clone());
        let mut fixture: serde_json::Value = serde_json::from_str(FULL).unwrap();
        fixture["observed_at"] = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs().into();
        let suffix = format!("{} end of reason", "details ".repeat(18));
        fixture["waiting"][0]["reason_short"] =
            format!("/home/fixture/private/{} {suffix}", "sensitive".repeat(20)).into();
        let settings = FleetSettings {
            workload_sources: vec![WorkloadSource {
                id: "office".into(),
                command: vec!["/usr/bin/printf".into(), "%s".into(), fixture.to_string()],
                refresh_seconds: 30,
                timeout_seconds: 2,
            }],
            ..Default::default()
        };
        queues.update(cx, |q, cx| q.sync(&settings, true, cx));
        let line = cx.new(|cx| Workloads::queue_line(hosts.clone(), cx));
        let (panel, window) = cx.add_window_view(|_, cx| Workloads::panel(hosts, cx));
        window.update(|window, _| {
            window.activate_window();
            window.activate_test_accessibility();
        });
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            window.run_until_parked();
            if panel.read_with(window, |p, _| !p.waiting.is_empty()) {
                break;
            }
            assert!(Instant::now() < until, "fixture provider did not respond");
            std::thread::sleep(Duration::from_millis(10));
        }
        let draw = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|window, cx| {
                window.draw(cx).clear(cx);
                let tree = window
                    .debug_a11y_tree_json()
                    .expect("active AccessKit tree");
                for forbidden in [
                    "FAKE_CREDENTIAL_FOR_TESTS",
                    "/home/fixture/private",
                    "sensitive",
                    "fits:",
                ] {
                    assert!(!tree.contains(forbidden));
                }
                tree
            })
        };
        let before = draw(window);
        assert!(before.contains("cargo:<path>") && before.contains("<path> details"));
        assert!(!before.contains("end of reason"));
        let trigger = window
            .debug_bounds("FleetReason-1")
            .expect("first reason drawn");
        window.simulate_mouse_move(trigger.center(), None, Modifiers::none());
        window.executor().advance_clock(DELAY_CONTROL);
        window.run_until_parked();
        let after = draw(window);
        assert!(window.debug_bounds("TlTooltip-text").is_some());
        assert!(after.contains(&format!("<path> {suffix}")));
        for view in [&panel, &line] {
            assert!(view.read_with(window, |v, _| v.timer.is_some()));
        }
        queues.update(window, |q, cx| q.sync(&settings, false, cx));
        window.run_until_parked();
        for view in [&panel, &line] {
            assert!(view.read_with(window, |v, _| v.timer.is_none() && v.messages.is_empty()));
        }
    }
}
