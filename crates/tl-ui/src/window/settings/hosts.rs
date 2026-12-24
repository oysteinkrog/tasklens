//! Settings window, Machines page (UI-SHL-008, ADR-018 "Remote transport", tasklens-q4x76.28).
//!
//! The first row is this PC: name and group fields. Its name goes to `[local] name`, and an empty
//! field shows the kernel's host name as its placeholder and uses it. Then one row per
//! `[[hosts]]` entry: On switch, name, ssh destination, "Test connection", Move up,
//! Move down and Remove. Under the rows, a form adds a host. Enter or leaving a field applies a
//! change to the row's name or destination; a value that is not valid shows its reason under
//! the row and writes nothing. Every write goes through [`tl_ui_base::hosts_edit`], and the main
//! window adds, removes and renames the host tabs from the settings change, with no restart.
//!
//! The page keeps its state in one entity that lives in a Global, because the Settings window
//! builds its pages again on every render.

use std::sync::Arc;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{
    App, AppContext as _, AsyncApp, Context, Entity, Global, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, Subscription, WeakEntity, Window, WindowId, div, px,
};
use tl_ui_settings::settings::HostEntry;

use super::{PageBuilder, PageId};
use tl_ui_base::app_env::AppEnv;
use tl_ui_base::host::{HostContext, HostRegistry};
use tl_ui_base::hosts_edit;
use tl_ui_base::i18n::{tr, tr_args};
use tl_ui_base::selector::TlSelector;
use tl_ui_base::settings_global::TlSettings;
use tl_ui_base::text::style::t_sm;
use tl_ui_base::theme::{current, metrics};
use tl_ui_kit::components::button::{TlButton, TlButtonKind, TlButtonSize};
use tl_ui_kit::components::input::{TlInputSize, TlTextInput};
use tl_ui_kit::components::switch::TlSwitch;

const NAME_W: f32 = 140.0;
const TARGET_W: f32 = 220.0;
/// The first column: the On switch of a remote row, "This PC" in the local row. One width, so
/// the name fields line up.
const LEAD_W: f32 = 64.0;

pub fn page(host: &HostContext, cx: &mut App) -> PageBuilder {
    let mut page = PageBuilder::new(host, PageId::Hosts);
    page.page_description(tr(cx, "settings-hosts-description"));
    page.block(
        tr(cx, "settings-hosts-group"),
        tr(cx, "settings-hosts-group"),
        |window, cx| editor(window, cx).into_any_element(),
    );
    page
}

/// The editor of the open Settings window, made on first use.
fn editor(window: &mut Window, cx: &mut App) -> Entity<HostsEditor> {
    let id = window.window_handle().window_id();
    if let Some(slot) = cx.try_global::<EditorSlot>()
        && slot.0 == id
    {
        return slot.1.clone();
    }
    // A closed Settings window leaves its editor behind: its inputs and subscriptions belong to
    // that window, so a new window gets a new editor.
    let editor = cx.new(|cx| HostsEditor::new(window, cx));
    cx.set_global(EditorSlot(id, editor.clone()));
    editor
}

/// The editor entity, kept for the page's renders.
struct EditorSlot(WindowId, Entity<HostsEditor>);

impl Global for EditorSlot {}

/// The editor of the open Settings window, for tests.
#[cfg(any(test, debug_assertions, feature = "test-hooks"))]
pub fn open_editor(cx: &App) -> Option<Entity<HostsEditor>> {
    cx.try_global::<EditorSlot>().map(|s| s.1.clone())
}

/// What a row's "Test connection" shows.
#[derive(Clone, Debug, PartialEq)]
pub enum TestLine {
    None,
    Running,
    Done(Result<(), String>),
}

struct Row {
    on: bool,
    name: Entity<InputState>,
    target: Entity<InputState>,
    group: Entity<InputState>,
    /// The entry the row last showed or wrote.
    synced: HostEntry,
    /// Why the last change was not applied.
    error: Option<SharedString>,
    test: TestLine,
    /// Counts tests, so a late answer of an older test is ignored.
    test_gen: u64,
    _subs: Vec<Subscription>,
}

/// The rows of Settings > Machines and the add form.
pub struct HostsEditor {
    /// This PC's name field.
    local: Entity<InputState>,
    /// The `[local] name` the field last showed or wrote.
    local_synced: Option<String>,
    local_group: Entity<InputState>,
    group_synced: Option<String>,
    /// Why the last change of this PC's name was not applied.
    local_error: Option<SharedString>,
    /// The kernel's host name, shown in the empty name field.
    local_placeholder: SharedString,
    rows: Vec<Row>,
    add_name: Entity<InputState>,
    add_target: Entity<InputState>,
    add_group: Entity<InputState>,
    add_error: Option<SharedString>,
    /// The add form is emptied on the next render.
    clear_add: bool,
    _subs: Vec<Subscription>,
}

fn group_value(input: &Entity<InputState>, cx: &App) -> Option<String> {
    let value = input.read(cx).value();
    let group = value.trim();
    (!group.is_empty()).then(|| group.to_owned())
}

fn group_input(id: String, input: &Entity<InputState>, scale: f32, cx: &App) -> TlTextInput {
    TlTextInput::new(SharedString::from(id), input)
        .size(TlInputSize::Sm)
        .width(px(NAME_W * scale))
        .placeholder(tr(cx, "settings-hosts-role"))
        .aria_label(tr(cx, "settings-hosts-role"))
}

impl HostsEditor {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let local_group = cx.new(|cx| InputState::new(window, cx));
        let add_group = cx.new(|cx| InputState::new(window, cx));
        let add_name = cx.new(|cx| InputState::new(window, cx));
        let add_target = cx.new(|cx| InputState::new(window, cx));
        let local = cx.new(|cx| InputState::new(window, cx));
        let mut subs = vec![cx.observe_global::<TlSettings>(|_, cx| cx.notify())];
        for input in [&local, &local_group] {
            subs.push(
                cx.subscribe_in(input, window, |this, _, ev: &InputEvent, _, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                        this.commit_local(cx);
                    }
                }),
            );
        }
        // Enter in the add form adds the host.
        for input in [&add_name, &add_target, &add_group] {
            subs.push(
                cx.subscribe_in(input, window, |this, _, ev: &InputEvent, _, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. }) {
                        this.add(cx);
                    }
                }),
            );
        }
        Self {
            local,
            local_synced: None,
            local_group,
            group_synced: None,
            add_group,
            local_error: None,
            local_placeholder: SharedString::default(),
            rows: Vec::new(),
            add_name,
            add_target,
            add_error: None,
            clear_add: false,
            _subs: subs,
        }
    }

    /// Makes the rows match `[[hosts]]`. A row whose entry changed from outside takes the new
    /// text; a row whose entry is the same keeps what is typed in it.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let group = TlSettings::settings(cx).local.group.clone();
        if self.group_synced != group {
            self.group_synced = group.clone();
            self.local_group.update(cx, |s, cx| {
                s.set_value(group.unwrap_or_default(), window, cx)
            });
        }
        let local = hosts_edit::local_setting(cx);
        if self.local_synced.as_ref() != Some(&local) {
            self.local_placeholder = HostRegistry::kernel_name(cx).to_string().into();
            let text = local.clone();
            self.local.update(cx, |s, cx| s.set_value(text, window, cx));
            self.local_synced = Some(local);
            self.local_error = None;
        }
        let list = hosts_edit::hosts(cx);
        self.rows.truncate(list.len());
        for (i, entry) in list.iter().enumerate() {
            match self.rows.get_mut(i) {
                Some(row) => {
                    if row.synced != *entry {
                        if row.synced.target != entry.target {
                            row.test = TestLine::None;
                            row.test_gen += 1;
                        }
                        let (name, target) = (entry.name.clone(), entry.target.clone());
                        row.name.update(cx, |s, cx| s.set_value(name, window, cx));
                        row.target
                            .update(cx, |s, cx| s.set_value(target, window, cx));
                        row.group.update(cx, |s, cx| {
                            s.set_value(entry.group.clone().unwrap_or_default(), window, cx)
                        });
                        row.synced = entry.clone();
                        row.error = None;
                    }
                    row.on = entry.enabled;
                }
                None => {
                    let row = self.new_row(i, entry, window, cx);
                    self.rows.push(row);
                }
            }
        }
    }

    fn new_row(
        &mut self,
        index: usize,
        entry: &HostEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Row {
        let name = cx.new(|cx| InputState::new(window, cx));
        let target = cx.new(|cx| InputState::new(window, cx));
        let group = cx.new(|cx| InputState::new(window, cx));
        group.update(cx, |s, cx| {
            s.set_value(entry.group.clone().unwrap_or_default(), window, cx)
        });
        let (n, t) = (entry.name.clone(), entry.target.clone());
        name.update(cx, |s, cx| s.set_value(n, window, cx));
        target.update(cx, |s, cx| s.set_value(t, window, cx));
        // Enter or leaving the field applies the text.
        let mut subs = Vec::new();
        for input in [&name, &target, &group] {
            subs.push(
                cx.subscribe_in(input, window, move |this, _, ev: &InputEvent, _, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                        this.commit(index, cx);
                    }
                }),
            );
        }
        Row {
            on: entry.enabled,
            name,
            target,
            group,
            synced: entry.clone(),
            error: None,
            test: TestLine::None,
            test_gen: 0,
            _subs: subs,
        }
    }

    /// Applies the name typed for this PC.
    pub fn commit_local(&mut self, cx: &mut Context<Self>) {
        let name = self.local.read(cx).value().to_string();
        let group = group_value(&self.local_group, cx);
        if Some(name.trim()) == self.local_synced.as_deref() && group == self.group_synced {
            self.local_error = None;
            return;
        }
        self.local_error = hosts_edit::edit_local(&name, group, cx)
            .err()
            .map(|why| SharedString::from(why.to_string()));
        cx.notify();
    }

    /// Applies the name and destination typed in row `index`.
    pub fn commit(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get_mut(index) else {
            return;
        };
        let name = row.name.read(cx).value().to_string();
        let target = row.target.read(cx).value().to_string();
        let group = group_value(&row.group, cx);
        if name.trim() == row.synced.name
            && target.trim() == row.synced.target
            && group == row.synced.group
        {
            row.error = None;
            return;
        }
        row.error = hosts_edit::edit(index, &name, &target, group, cx)
            .err()
            .map(|why| SharedString::from(why.to_string()));
        cx.notify();
    }

    /// Adds the host typed in the add form. A valid host clears the form.
    pub fn add(&mut self, cx: &mut Context<Self>) {
        let name = self.add_name.read(cx).value().to_string();
        let target = self.add_target.read(cx).value().to_string();
        match hosts_edit::add(&name, &target, group_value(&self.add_group, cx), cx) {
            Ok(()) => {
                self.add_error = None;
                self.clear_add = true;
            }
            Err(why) => self.add_error = Some(why.to_string().into()),
        }
        cx.notify();
    }

    /// Opens one connection to the typed destination of row `index` and shows the result.
    pub fn test(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get_mut(index) else {
            return;
        };
        let target = row.target.read(cx).value().trim().to_owned();
        let Some(test) = cx
            .try_global::<AppEnv>()
            .and_then(|env| env.hosts.as_ref())
            .map(|h| Arc::clone(&h.test))
        else {
            row.test = TestLine::Done(Err(tr(cx, "settings-hosts-test-unavailable").to_string()));
            cx.notify();
            return;
        };
        row.test_gen += 1;
        let generation = row.test_gen;
        row.test = TestLine::Running;
        let rx = test(&target);
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = rx
                .recv()
                .await
                .unwrap_or_else(|_| Err("the test ended without an answer".to_owned()));
            this.update(cx, |this, cx| {
                if let Some(row) = this.rows.get_mut(index)
                    && row.test_gen == generation
                {
                    row.test = TestLine::Done(result);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn test_text(&self, row: &Row, cx: &App) -> Option<(SharedString, bool)> {
        match &row.test {
            TestLine::None => None,
            TestLine::Running => Some((tr(cx, "settings-hosts-testing"), false)),
            TestLine::Done(Ok(())) => Some((tr(cx, "settings-hosts-test-ok"), false)),
            TestLine::Done(Err(why)) => Some((
                tr_args(
                    cx,
                    "settings-hosts-test-failed",
                    &[("reason", why.clone().into())],
                ),
                true,
            )),
        }
    }
}

/// Test hooks: the same calls the buttons and fields make.
#[cfg(any(test, debug_assertions, feature = "test-hooks"))]
impl HostsEditor {
    /// Types `text` in row `index`'s name field.
    pub fn type_name(
        &mut self,
        index: usize,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.rows[index].name.clone();
        input.update(cx, |s, cx| s.set_value(text.to_owned(), window, cx));
    }

    /// Types `text` in row `index`'s destination field.
    pub fn type_target(
        &mut self,
        index: usize,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.rows[index].target.clone();
        input.update(cx, |s, cx| s.set_value(text.to_owned(), window, cx));
    }

    /// Presses Enter in row `index`'s name field.
    pub fn press_enter_in_name(&mut self, index: usize, cx: &mut Context<Self>) {
        let input = self.rows[index].name.clone();
        input.update(cx, |_, cx| {
            cx.emit(InputEvent::PressEnter {
                secondary: false,
                shift: false,
            })
        });
    }

    /// Types in the add form.
    pub fn type_add(
        &mut self,
        name: &str,
        target: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (n, t) = (self.add_name.clone(), self.add_target.clone());
        n.update(cx, |s, cx| s.set_value(name.to_owned(), window, cx));
        t.update(cx, |s, cx| s.set_value(target.to_owned(), window, cx));
    }

    pub fn press_remove(&mut self, index: usize, cx: &mut Context<Self>) {
        hosts_edit::remove(index, cx);
    }

    pub fn press_move(&mut self, index: usize, up: bool, cx: &mut Context<Self>) {
        hosts_edit::move_entry(index, up, cx);
    }

    pub fn press_enabled(&mut self, index: usize, on: bool, cx: &mut Context<Self>) {
        hosts_edit::set_enabled(index, on, cx);
    }

    /// Types `text` in this PC's name field.
    pub fn type_local(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.local.clone();
        input.update(cx, |s, cx| s.set_value(text.to_owned(), window, cx));
    }

    /// The text of this PC's name field.
    pub fn local_text(&self, cx: &App) -> String {
        self.local.read(cx).value().to_string()
    }

    pub fn local_error(&self) -> Option<SharedString> {
        self.local_error.clone()
    }

    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// The text of row `index`'s name and destination fields.
    pub fn row_text(&self, index: usize, cx: &App) -> (String, String) {
        let row = &self.rows[index];
        (
            row.name.read(cx).value().to_string(),
            row.target.read(cx).value().to_string(),
        )
    }

    pub fn row_error(&self, index: usize) -> Option<SharedString> {
        self.rows[index].error.clone()
    }

    pub fn add_error(&self) -> Option<SharedString> {
        self.add_error.clone()
    }

    pub fn test_line(&self, index: usize) -> TestLine {
        self.rows[index].test.clone()
    }

    /// The text of the add form.
    pub fn add_text(&self, cx: &App) -> (String, String) {
        (
            self.add_name.read(cx).value().to_string(),
            self.add_target.read(cx).value().to_string(),
        )
    }
}

impl HostsEditor {
    /// This PC's row: "This PC" where a remote row has its switch, then the name field. It has
    /// no ssh destination and cannot be turned off, moved or removed.
    fn local_row(
        &self,
        theme: &tl_ui_base::theme::TlTheme,
        m: &tl_ui_base::theme::UiMetrics,
        cx: &App,
    ) -> gpui_kit::Div {
        let s = m.ui_scale;
        let mut label = div()
            .w(px(LEAD_W * s))
            .flex_none()
            .text_color(theme.text_secondary)
            .child(tr(cx, "settings-hosts-local"));
        *label.text_style() = t_sm(m);
        let mut row = div().flex().flex_col().gap(px(4. * s)).child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8. * s))
                .child(label)
                .child(
                    TlTextInput::new(SharedString::from("HostLocalName"), &self.local)
                        .size(TlInputSize::Sm)
                        .width(px(NAME_W * s))
                        .placeholder(self.local_placeholder.clone())
                        .invalid(self.local_error.is_some())
                        .aria_label(tr(cx, "settings-hosts-name")),
                )
                .child(group_input(
                    "HostLocalGroup".into(),
                    &self.local_group,
                    s,
                    cx,
                )),
        );
        if let Some(why) = &self.local_error {
            let mut el = div().text_color(theme.status.danger).child(why.clone());
            *el.text_style() = t_sm(m);
            row = row.child(el);
        }
        row
    }
}

impl Render for HostsEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        if self.clear_add {
            self.clear_add = false;
            for input in [
                self.add_name.clone(),
                self.add_target.clone(),
                self.add_group.clone(),
            ] {
                input.update(cx, |s, cx| s.set_value(String::new(), window, cx));
            }
        }
        let m = *metrics(cx);
        let s = m.ui_scale;
        let theme = current(cx).clone();
        let mut list = div()
            .tl_selector(|| "HostsEditor".into())
            .flex()
            .flex_col()
            .gap(px(8. * s))
            .w_full();
        list = list.child(self.local_row(&theme, &m, cx));
        if self.rows.is_empty() {
            let mut empty = div()
                .text_color(theme.text_secondary)
                .child(tr(cx, "settings-hosts-empty"));
            *empty.text_style() = t_sm(&m);
            list = list.child(empty);
        }
        let last = self.rows.len().saturating_sub(1);
        for (i, row) in self.rows.iter().enumerate() {
            let editor = cx.weak_entity();
            let button = |id: &'static str, label: SharedString, disabled: bool| {
                TlButton::new(
                    SharedString::from(format!("Host{id}{i}")),
                    TlButtonKind::Secondary,
                )
                .size(TlButtonSize::Sm)
                .label(label)
                .disabled(disabled)
            };
            let line = |text: SharedString, bad: bool| {
                let mut el = div()
                    .text_color(if bad {
                        theme.status.danger
                    } else {
                        theme.text_secondary
                    })
                    .child(text);
                *el.text_style() = t_sm(&m);
                el
            };
            let mut block = div().flex().flex_col().gap(px(4. * s)).child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8. * s))
                    .child(
                        div().w(px(LEAD_W * s)).flex_none().child(
                            TlSwitch::new(SharedString::from(format!("HostOn{i}")))
                                .checked(row.on)
                                .label(tr(cx, "settings-hosts-enabled"))
                                .on_change(move |on, _, cx| hosts_edit::set_enabled(i, on, cx)),
                        ),
                    )
                    .child(
                        TlTextInput::new(SharedString::from(format!("HostName{i}")), &row.name)
                            .size(TlInputSize::Sm)
                            .width(px(NAME_W * s))
                            .invalid(row.error.is_some())
                            .aria_label(tr(cx, "settings-hosts-name")),
                    )
                    .child(
                        TlTextInput::new(SharedString::from(format!("HostTarget{i}")), &row.target)
                            .size(TlInputSize::Sm)
                            .width(px(TARGET_W * s))
                            .placeholder(tr(cx, "settings-hosts-target-placeholder"))
                            .invalid(row.error.is_some())
                            .aria_label(tr(cx, "settings-hosts-target")),
                    )
                    .child(group_input(format!("HostGroup{i}"), &row.group, s, cx))
                    .child(
                        button("Test", tr(cx, "settings-hosts-test"), false).on_click(
                            move |_, _, cx| {
                                editor.update(cx, |e, cx| e.test(i, cx)).ok();
                            },
                        ),
                    )
                    .child(
                        button("Up", tr(cx, "settings-hosts-up"), i == 0)
                            .on_click(move |_, _, cx| hosts_edit::move_entry(i, true, cx)),
                    )
                    .child(
                        button("Down", tr(cx, "settings-hosts-down"), i == last)
                            .on_click(move |_, _, cx| hosts_edit::move_entry(i, false, cx)),
                    )
                    .child(
                        button("Remove", tr(cx, "settings-hosts-remove"), false)
                            .on_click(move |_, _, cx| hosts_edit::remove(i, cx)),
                    ),
            );
            if let Some(why) = &row.error {
                block = block.child(line(why.clone(), true));
            }
            if let Some((text, bad)) = self.test_text(row, cx) {
                block = block.child(line(text, bad));
            }
            list = list.child(block);
        }
        let editor = cx.weak_entity();
        let mut form = div().flex().flex_col().gap(px(4. * s)).child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8. * s))
                .child(div().w(px(LEAD_W * s)).flex_none())
                .child(
                    TlTextInput::new(SharedString::from("HostAddName"), &self.add_name)
                        .size(TlInputSize::Sm)
                        .width(px(NAME_W * s))
                        .placeholder(tr(cx, "settings-hosts-name"))
                        .aria_label(tr(cx, "settings-hosts-name")),
                )
                .child(
                    TlTextInput::new(SharedString::from("HostAddTarget"), &self.add_target)
                        .size(TlInputSize::Sm)
                        .width(px(TARGET_W * s))
                        .placeholder(tr(cx, "settings-hosts-target-placeholder"))
                        .aria_label(tr(cx, "settings-hosts-target")),
                )
                .child(group_input("HostAddGroup".into(), &self.add_group, s, cx))
                .child(
                    TlButton::new(SharedString::from("HostAdd"), TlButtonKind::Primary)
                        .size(TlButtonSize::Sm)
                        .label(tr(cx, "settings-hosts-add"))
                        .on_click(move |_, _, cx| {
                            editor.update(cx, |e, cx| e.add(cx)).ok();
                        }),
                ),
        );
        if let Some(why) = &self.add_error {
            let mut el = div().text_color(theme.status.danger).child(why.clone());
            *el.text_style() = t_sm(&m);
            form = form.child(el);
        }
        list.child(form)
    }
}
