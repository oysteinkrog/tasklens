//! Cached host rows and a shared header for All machines.
mod attention;
mod filters;
mod heat;
mod interaction;
mod presets;
use tl_ui_base::settings_global::TlSettings;
use tl_ui_settings::fleet::{FleetColumn as Column, FleetLayout, FleetSort, PresetId};
mod queue_status;
mod values;
pub use queue_status::Workloads;

use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, StyleRefinement, Styled,
    Subscription, Task, Window, accesskit::Role, div, px, relative,
};
use std::{rc::Rc, sync::Arc, time::Duration};
use tl_ui_base::fleet::{FleetEntry, FleetHostState, FleetList};
use tl_ui_base::i18n::{Strings, tr};
use tl_ui_base::selector::TlSelector;
use tl_ui_base::settings_global::animations_on;
use tl_ui_base::text::style::numeric_style;
use tl_ui_base::theme::{UiMetrics, current, metrics};
use tl_ui_kit::components::tooltip::{DELAY_CONTROL, HoverTooltip, TlTooltip};
use tl_ui_table::table::{
    columns::{
        Availability, ColumnAlign, ColumnKind, ColumnLayout, ColumnSpec, TableColumn, TableId,
    },
    header::{self, HeaderCell, HeaderState, TlTreeTableHeader},
    tree_table::{HeaderLines, TableSort},
};
use values::Values;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
struct TableField(Column);

impl TableColumn for TableField {
    fn key(self) -> &'static str {
        match self.0 {
            Column::Host => "shell-fleet-host",
            Column::State => "shell-fleet-state",
            Column::Cpu => "shell-fleet-cpu",
            Column::Ram => "shell-fleet-ram",
            Column::Gpu => "shell-fleet-gpu",
            Column::Vram => "shell-fleet-vram",
            Column::Workload => "shell-fleet-workload",
        }
    }
    fn parse(table: TableId, key: &str) -> Option<Self> {
        Column::ALL
            .into_iter()
            .map(TableField)
            .find(|c| table == TableId::Fleet && c.key() == key)
    }
    fn pinned_first(self) -> bool {
        self.0 == Column::Host
    }
}

fn columns(visible: &[Column], cx: &App) -> ColumnLayout<TableField> {
    let specs: Vec<_> = Column::ALL
        .into_iter()
        .zip([136., 260., 96., 310., 230., 272., 200.])
        .map(|(column, width)| {
            let id = TableField(column);
            let label = tr(cx, id.key());
            ColumnSpec {
                id,
                label: label.clone(),
                full_name: label,
                group: SharedString::default(),
                align: ColumnAlign::Left,
                kind: ColumnKind::Text,
                sortable: true,
                template: None,
                default_width: px(width),
                tooltip: None,
                availability: Availability::Available,
                hideable: !id.pinned_first(),
            }
        })
        .collect();
    let order: Vec<_> = std::iter::once(Column::Host)
        .chain(visible.iter().copied().filter(|c| *c != Column::Host))
        .map(TableField)
        .collect();
    ColumnLayout::defaults(TableId::Fleet, &specs, &order, &order)
}

struct Sort(TableField, bool);
impl TableSort<TableField> for Sort {
    fn column(&self) -> TableField {
        self.0
    }
    fn ascending(&self) -> bool {
        self.1
    }
}

struct HostRow {
    page: gpui_kit::WeakEntity<FleetPage>,
    id: Arc<str>,
    device: Option<Arc<str>>,
    selected: bool,
    expanded: bool,
    disclosure: bool,
    state: Entity<FleetHostState>,
    name: Arc<str>,
    columns: Rc<ColumnLayout<TableField>>,
    values: Values,
    language: u64,
    pulse_low: bool,
    timer: Option<Task<()>>,
    pulse: Option<Task<()>>,
    _subscription: Subscription,
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    drawn: (u64, SharedString),
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    drawn_state: SharedString,
}

impl HostRow {
    fn new(
        page: gpui_kit::WeakEntity<FleetPage>,
        id: Arc<str>,
        device: Option<Arc<str>>,
        name: Arc<str>,
        state: Entity<FleetHostState>,
        columns: Rc<ColumnLayout<TableField>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut row = Self {
            values: Values::new(&name, device.as_deref(), state.read(cx), cx),
            disclosure: device.is_none() && !state.read(cx).display().devices.is_empty(),
            page,
            id,
            device,
            selected: false,
            expanded: false,
            language: cx.global::<Strings>().strings_version,
            name,
            columns,
            pulse_low: false,
            timer: None,
            pulse: None,
            _subscription: cx.observe(&state, |row, _, cx| row.refresh(cx)),
            #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
            drawn: (0, SharedString::default()),
            #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
            drawn_state: SharedString::default(),
            state,
        };
        row.schedule(cx);
        row
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let next = Values::new(&self.name, self.device.as_deref(), self.state.read(cx), cx);
        let disclosure = self.device.is_none() && !self.state.read(cx).display().devices.is_empty();
        if next != self.values || disclosure != self.disclosure {
            self.disclosure = disclosure;
            self.values = next;
            cx.notify();
        }
        self.schedule(cx);
    }

    fn schedule(&mut self, cx: &mut Context<Self>) {
        if self.device.is_some() {
            return;
        }
        let state = self.state.read(cx);
        if self.values.connecting && animations_on(cx) {
            self.timer = None;
            if self.pulse.is_none() {
                let timer = cx.background_executor().timer(Duration::from_millis(500));
                self.pulse = Some(cx.spawn(async move |this, cx| {
                    timer.await;
                    let _ = this.update(cx, |row, cx| {
                        row.pulse = None;
                        row.pulse_low = !row.pulse_low;
                        row.schedule(cx);
                        cx.notify();
                    });
                }));
            }
            return;
        }
        self.pulse = None;
        self.pulse_low = false;
        let Some(since) = state
            .failure
            .as_ref()
            .map(|(_, since)| *since)
            .or(state.legacy_since)
            .or(state.low_since)
        else {
            self.timer = None;
            return;
        };
        let age = cx
            .background_executor()
            .now()
            .saturating_duration_since(since);
        let step = if state.low_since.is_some() { 60 } else { 10 };
        let wait = Duration::from_secs((age.as_secs() / step + 1) * step) - age;
        let timer = cx.background_executor().timer(wait);
        self.timer = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |row, cx| {
                row.refresh(cx);
            });
        }));
    }
}

impl Render for HostRow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let language = cx.global::<Strings>().strings_version;
        if self.language != language {
            self.language = language;
            self.values = Values::new(&self.name, self.device.as_deref(), self.state.read(cx), cx);
        }
        #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
        {
            self.drawn = (
                self.drawn.0 + 1,
                self.values.cells[Column::Cpu as usize].text.clone(),
            );
        }
        let m = *metrics(cx);
        let theme = current(cx).clone();
        let heat = self
            .page
            .read_with(cx, |page, _| page.preset.heat)
            .unwrap_or(false);
        let intensity = TlSettings::settings(cx).appearance.heat_intensity_pct;
        let entity = cx.entity_id();
        let page = self.page.clone();
        let id = self.id.clone();
        let mut row = div()
            .id(("FleetRow", entity))
            .tl_selector(|| {
                format!(
                    "FleetRow-{}-{}",
                    self.id,
                    self.device.as_deref().unwrap_or("host")
                )
            })
            .on_click(move |ev, window, cx| {
                let _ = page.update(cx, |page, cx| {
                    page.click(&id, false, ev.click_count(), window, cx)
                });
            })
            .role(Role::Row)
            .aria_label(self.values.label.clone())
            .size_full()
            .flex()
            .items_center()
            .text_color(theme.text_primary);
        if self.selected {
            row = row.bg(theme.row_selected);
        }
        *row.text_style() = numeric_style(&m, m.text.sm);
        for &col in self.columns.visible_columns().iter() {
            let cell = &self.values.cells[col.0 as usize];
            let mut element = div()
                .flex()
                .flex_none()
                .items_center()
                .h_full()
                .w(self.columns.width(col) * m.ui_scale)
                .px(m.sp[4])
                .gap(m.sp[2])
                .overflow_hidden();
            if col.0 == Column::Host && self.device.is_some() {
                element = element.pl(px(24. * m.ui_scale));
            }
            if col.0 == Column::Host && self.disclosure {
                let page = self.page.clone();
                let id = self.id.clone();
                element = element.child(
                    div()
                        .id("disclose")
                        .tl_selector(|| format!("FleetDisclosure-{}", self.id))
                        .role(Role::Button)
                        .aria_expanded(self.expanded)
                        .aria_label(self.values.label.clone())
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(px(20. * m.ui_scale))
                        .h_full()
                        .cursor_pointer()
                        .child(if self.expanded { "▾" } else { "▸" })
                        .on_click(move |ev, window, cx| {
                            cx.stop_propagation();
                            let _ = page.update(cx, |page, cx| {
                                page.click(&id, true, ev.click_count(), window, cx)
                            });
                        }),
                );
            }
            if col.0 == Column::State && self.values.connecting {
                element = element.child(
                    div()
                        .flex_none()
                        .size(m.sp[3])
                        .rounded_full()
                        .bg(theme.status.warning)
                        .opacity(if self.pulse_low { 0.35 } else { 1. }),
                );
            } else if self.values.dim && !matches!(col.0, Column::Host | Column::State) {
                element = element.opacity(0.6);
            }
            if let Some(pct) = cell.percent {
                if heat {
                    let (bg, text) = heat::colors(&theme, self.selected, pct, intensity);
                    element = element.bg(bg).text_color(text);
                } else {
                    element = element.child(
                        div()
                            .id(col.key())
                            .role(Role::Meter)
                            .aria_min_numeric_value(0.)
                            .aria_max_numeric_value(100.)
                            .aria_numeric_value(f64::from(pct))
                            .aria_label(cell.detail.clone())
                            .flex_none()
                            .w(m.sp[8])
                            .h(m.sp[3])
                            .rounded(m.radius_small)
                            .overflow_hidden()
                            .bg(theme.divider)
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(f32::from(pct) / 100.))
                                    .bg(theme.accent),
                            ),
                    );
                }
            }
            let mut label = div().min_w_0().truncate();
            if self.device.is_none()
                && matches!(
                    col.0,
                    Column::Cpu | Column::Ram | Column::Gpu | Column::Vram
                )
            {
                element = element.tl_selector(|| format!("FleetCell-{}-{}", self.id, col.key()));
                label = label
                    .tl_selector(|| format!("FleetValue-{}-{}-{}", self.id, col.key(), cell.text));
            }
            #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
            if col.0 == Column::State {
                self.drawn_state = cell.text.clone();
            }
            element = element.child(label.child(cell.text.clone()));
            let tip = HoverTooltip::state((col.key(), entity), window, cx);
            row = row.child(HoverTooltip::attach(
                &tip,
                element,
                DELAY_CONTROL,
                TlTooltip::text(cell.detail.clone()).build(),
                window,
                cx,
            ));
        }
        row
    }
}

/// Keep membership separate from entity lifetime. A change to a reading never sorts the list.
struct HostBlock {
    id: Arc<str>,
    view: Entity<HostRow>,
    _inventory: Subscription,
    group: Option<Arc<str>>,
    group_rank: usize,
    name: Arc<str>,
    member: bool,
    calm: bool,
    membership: filters::Membership,
    _filters: Subscription,
    revealed: bool,
    children: Vec<Entity<HostRow>>,
}

impl HostBlock {
    fn matches_filters(&self) -> bool {
        self.revealed || self.member
    }

    fn group_key(&self, grouped: bool) -> Option<Arc<str>> {
        if grouped { self.group.clone() } else { None }
    }
}

#[derive(Default)]
struct VisibleList {
    selected: Option<Arc<str>>,
    scroll: gpui_kit::ScrollHandle,
    expand_all: bool,
    sort: Option<Sort>,
    grouped: bool,
    folding: bool,
    expanded_groups: std::collections::HashSet<Option<Arc<str>>>,
    blocks: Vec<HostBlock>,
    // Host IDs and their row positions skip headers and device rows for navigation.
    order: Vec<(Arc<str>, usize)>,
    items: Vec<ListItem>,
}

enum ListItem {
    Fold {
        group: Option<Arc<str>>,
        count: usize,
    },
    Header {
        id: Arc<str>,
        group: Option<Arc<str>>,
    },
    Row(Entity<HostRow>),
}

impl VisibleList {
    fn rebuild(&mut self) {
        let mut blocks: Vec<_> = self.blocks.iter().filter(|b| b.matches_filters()).collect();
        if self.grouped {
            // Stable sorting preserves the active sort within each configured role.
            blocks.sort_by_key(|b| b.group_rank);
        }
        self.order.clear();
        self.items.clear();
        let mut previous = None;
        let mut fold = None;
        for b in blocks {
            if self.grouped && previous != Some(b.group_rank) {
                self.items.push(ListItem::Header {
                    id: b.id.clone(),
                    group: b.group.clone(),
                });
                previous = Some(b.group_rank);
                fold = None;
            }
            if self.folding && b.calm && !b.revealed {
                let group = b.group_key(self.grouped);
                if !self.expanded_groups.contains(&group) {
                    let index = *fold.get_or_insert_with(|| {
                        let index = self.items.len();
                        self.items.push(ListItem::Fold { group, count: 0 });
                        index
                    });
                    if let ListItem::Fold { count, .. } = &mut self.items[index] {
                        *count += 1;
                    }
                    continue;
                }
            }
            self.order.push((b.id.clone(), self.items.len()));
            self.items.push(ListItem::Row(b.view.clone()));
            self.items
                .extend(b.children.iter().cloned().map(ListItem::Row));
        }
    }

    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    fn rows(&self) -> impl Iterator<Item = &Entity<HostRow>> {
        self.items.iter().filter_map(|item| match item {
            ListItem::Row(row) => Some(row),
            ListItem::Header { .. } | ListItem::Fold { .. } => None,
        })
    }
}

/// Table settings resolved by the preset menu on selection or reset.
#[derive(Clone, PartialEq, Debug, gpui_kit::Action)]
#[action(namespace = tasklens, no_json)]
pub struct ApplyFleetTablePreset {
    pub sort: Option<(String, bool)>,
    pub low_first: bool,
    pub expand_all: bool,
}

pub struct FleetPage {
    preset: FleetLayout,
    header_listener: header::HeaderListener,
    attention: Entity<attention::Strip>,
    visible: bool,
    queue_status: Option<Entity<Workloads>>,
    panel: Option<Entity<Workloads>>,
    pub queues: Entity<tl_ui_base::queue::QueueState>,
    pub focus: FocusHandle,
    hosts: Entity<FleetList>,
    columns: Rc<ColumnLayout<TableField>>,
    list: VisibleList,
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub draws: u64,
}

impl FleetPage {
    #[cfg(feature = "bench")]
    pub fn bench_scroll(&self) -> gpui_kit::ScrollHandle {
        self.list.scroll.clone()
    }

    #[cfg(feature = "bench")]
    pub fn bench_low_cpu(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.edit_filters(|filters| filters.low_cpu = enabled, cx);
    }

    fn sync_parts(&mut self, cx: &mut App) {
        let parts = self.preset.parts;
        if parts.workloads {
            self.panel
                .get_or_insert_with(|| cx.new(|cx| Workloads::panel(self.hosts.clone(), cx)));
        } else {
            self.panel = None;
        }
        // The panel already reports failures in Capacity.
        self.queue_status = if parts.queue_line {
            Some(cx.new(|cx| Workloads::queue_line(self.hosts.clone(), cx)))
        } else if self.panel.is_none() {
            Some(cx.new(|cx| Workloads::failures(self.hosts.clone(), cx)))
        } else {
            None
        };
    }

    fn restore_list(&mut self, anchor: interaction::Anchor, cx: &mut App) {
        self.list.restore(anchor, cx);
        for view in self.queue_status.iter().chain(&self.panel) {
            // Folded hosts still match. Device rows never add workers.
            let ids = self
                .list
                .blocks
                .iter()
                .filter(|b| b.matches_filters())
                .map(|b| b.id.clone())
                .collect();
            view.update(cx, |view, cx| view.set_visible_hosts(Some(ids), cx));
        }
    }

    pub fn new(hosts: Entity<FleetList>, window: &Window, cx: &mut Context<Self>) -> Self {
        let queues = hosts.read(cx).queues.clone();
        let preset = TlSettings::settings(cx).fleet.presets.current();
        let target = cx.weak_entity();
        let mut page = Self {
            attention: cx.new(|_| attention::Strip::new(hosts.clone(), target, window)),
            visible: false,
            header_listener: Self::header_listener(cx),
            queue_status: None,
            panel: None,
            queues,
            focus: cx.focus_handle(),
            hosts,
            columns: Rc::new(columns(&preset.columns, cx)),
            preset,
            list: VisibleList::default(),
            #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
            draws: 0,
        };
        page.sync_rows(cx);
        page.sync_parts(cx);
        page.apply_order(cx);
        page
    }

    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub fn queue_messages<'a>(&self, cx: &'a App) -> &'a [SharedString] {
        self.queue_status
            .as_ref()
            .or(self.panel.as_ref())
            .map_or(&[], |view| view.read(cx).messages())
    }

    pub fn rows<'a>(&self, cx: &'a App) -> &'a [FleetEntry] {
        &self.hosts.read(cx).entries
    }

    pub(super) fn sync_rows(&mut self, cx: &mut Context<Self>) {
        let anchor = self.list.anchor(cx);
        self.list.blocks.retain(|b| {
            self.hosts
                .read(cx)
                .entries
                .iter()
                .any(|e| e.id == b.id && e.state == b.view.read(cx).state)
        });
        // Fleet entries follow tab order, including hosts hidden by filters or folds.
        let mut ranks = std::collections::HashMap::new();
        for i in 0..self.rows(cx).len() {
            let entry = &self.rows(cx)[i];
            let id = entry.id.clone();
            let state = entry.state.clone();
            let settings = TlSettings::settings(cx);
            let role = if id.as_ref() == "local" {
                settings.local.group.as_deref()
            } else {
                settings
                    .hosts
                    .iter()
                    .find(|host| host.id == id.as_ref())
                    .and_then(|host| host.group.as_deref())
            };
            let group = role
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(Arc::<str>::from);
            let group_rank = group
                .as_ref()
                .map_or(usize::MAX, |role| *ranks.entry(role.clone()).or_insert(i));
            let host_name = entry.name.clone();
            let name = match &group {
                Some(role) => Arc::from(format!("{host_name} ({role})")),
                None => host_name.clone(),
            };
            if let Some(block) = self.list.blocks.iter_mut().find(|b| b.id == id) {
                block.group = group;
                block.group_rank = group_rank;
                block.name = host_name;
                if block.view.read(cx).name != name {
                    block.view.update(cx, |row, cx| {
                        row.name = name;
                        row.refresh(cx);
                    });
                }
            } else {
                let page = cx.weak_entity();
                let host_id = id.clone();
                let filters = Self::watch_filters(&state, id.clone(), cx);
                let inventory =
                    cx.observe(&state, move |page, _, cx| page.sync_devices(&host_id, cx));
                let view = cx.new(|cx| {
                    HostRow::new(
                        page,
                        id.clone(),
                        None,
                        name,
                        state,
                        self.columns.clone(),
                        cx,
                    )
                });
                let mut block = HostBlock {
                    id: id.clone(),
                    view,
                    _inventory: inventory,
                    group,
                    group_rank,
                    name: host_name,
                    member: true,
                    calm: false,
                    membership: Default::default(),
                    _filters: filters,
                    revealed: false,
                    children: Vec::new(),
                };
                block.evaluate(self.preset.filters, true, cx);
                self.list.blocks.push(block);
                if self.list.expand_all {
                    self.set_expanded(&id, true, cx);
                }
            }
        }
        self.restore_list(anchor, cx);
        cx.notify();
    }

    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub fn row_ids(&self) -> Vec<gpui_kit::EntityId> {
        self.list
            .blocks
            .iter()
            .map(|b| b.view.entity_id())
            .collect()
    }

    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub fn drawn_rows(&self, cx: &App) -> Vec<(u64, SharedString)> {
        self.list
            .rows()
            .map(|view| view.read(cx).drawn.clone())
            .collect()
    }

    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub fn drawn_states(&self, cx: &App) -> Vec<SharedString> {
        self.list
            .rows()
            .map(|view| view.read(cx).drawn_state.clone())
            .collect()
    }

    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub fn row_labels(&self, cx: &App) -> Vec<SharedString> {
        self.list
            .rows()
            .map(|view| view.read(cx).values.label.clone())
            .collect()
    }

    /// Sibling caches keep a row notification out of the header and other rows.
    pub(super) fn layout(page: &Entity<Self>, cx: &App) -> impl IntoElement + use<> {
        let m = metrics(cx);
        let height = TlTreeTableHeader::<TableField>::height(HeaderLines::One, m);
        let style = StyleRefinement::default().w_full().h(height).flex_none();
        let this = page.read(cx);
        let rows = this
            .list
            .items
            .iter()
            .map(|item| match item {
                ListItem::Row(v) => v.clone().cached(style.clone()).into_any_element(),
                ListItem::Fold { group, count } => {
                    let label = tl_ui_base::i18n::tr_args(
                        cx,
                        "fleet-fold-count",
                        &[("n", (*count as u64).into())],
                    );
                    let key = group.clone();
                    let weak = page.downgrade();
                    let id = format!("FleetFold-{}", group.as_deref().unwrap_or_default());
                    div()
                        .id(SharedString::from(id.clone()))
                        .tl_selector(|| id)
                        .role(Role::Button)
                        .aria_label(label.clone())
                        .cursor_pointer()
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(height)
                        .px(m.sp[4])
                        .child(label)
                        .on_click(move |_, window, cx| {
                            let _ = weak.update(cx, |page, cx| {
                                page.focus.focus(window, cx);
                                let anchor = page.list.anchor(cx);
                                page.list.expanded_groups.insert(key.clone());
                                page.restore_list(anchor, cx);
                                cx.notify();
                            });
                        })
                        .into_any_element()
                }
                ListItem::Header { id, group } => {
                    let label = group.as_deref().map_or_else(
                        || tr(cx, "fleet-ungrouped"),
                        |role| SharedString::from(role.to_owned()),
                    );
                    let mut header = div()
                        .h(height)
                        .flex_none()
                        .flex()
                        .items_center()
                        .px(m.sp[4])
                        .bg(current(cx).header)
                        .overflow_hidden()
                        .tl_selector(|| format!("FleetGroup-{id}"))
                        .child(label);
                    *header.text_style() = tl_ui_base::text::style::t_sm(m);
                    header.into_any_element()
                }
            })
            .collect::<Vec<_>>();
        let weak = page.downgrade();
        let preset_target = weak.clone();
        div()
            .id("FleetTable")
            .on_action(move |preset: &ApplyFleetTablePreset, _, cx| {
                let _ = preset_target.update(cx, |page, cx| {
                    page.apply_table_preset(
                        preset.sort.as_ref().and_then(|(key, asc)| {
                            TableField::parse(TableId::Fleet, key).map(|col| (col, *asc))
                        }),
                        preset.low_first,
                        preset.expand_all,
                        cx,
                    );
                });
            })
            .on_key_down(move |ev, window, cx| {
                let _ = weak.update(cx, |page, cx| page.key(ev, window, cx));
            })
            .tl_selector(|| "FleetPage".into())
            .track_focus(&this.focus)
            .size_full()
            .flex()
            .flex_col()
            .child(presets::PresetMenu(page.downgrade()))
            .child(presets::FilterBar(page.downgrade()))
            .children(
                this.preset
                    .parts
                    .strip
                    .then(|| this.attention.clone().cached(style.clone())),
            )
            .children(
                this.empty_message()
                    .filter(|key| !this.preset.parts.strip || *key != "fleet-no-trouble")
                    .map(|key| div().tl_selector(|| key.into()).child(tr(cx, key))),
            )
            .children(this.queue_status.clone())
            .children(this.preset.parts.table.then(|| {
                div()
                    .id("FleetScroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_x_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .h_full()
                            .w(this.columns.total_width() * m.ui_scale)
                            .child(page.clone().cached(style))
                            .child(
                                div()
                                    .id("FleetRows")
                                    .tl_selector(|| "FleetRows".into())
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .track_scroll(&this.list.scroll)
                                    .children(rows),
                            ),
                    )
            }))
            .children(this.panel.clone())
    }
}

impl Render for FleetPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
        {
            self.draws += 1;
        }
        let m = *metrics(cx);
        let theme = current(cx).clone();
        let mut layout = (*self.columns).clone();
        layout.rebuild(m.ui_scale);
        let mut state = HeaderState::default();
        for (&id, &x) in layout.visible_columns().iter().zip(layout.offsets().iter()) {
            let sort = self
                .list
                .sort
                .as_ref()
                .filter(|s| s.column() == id)
                .map(TableSort::ascending);
            let label = tr(cx, id.key());
            if let Some(ascending) = sort {
                let width = state.label_width(id, &label, m.style_version, &m, window);
                let left = header::sort_arrow_x(ColumnAlign::Left, layout.width(id), width, &m);
                let (top, height) = header::line1(HeaderLines::One, &m);
                let side = px(header::SORT_ARROW * m.ui_scale);
                let origin = gpui_kit::point(x + left, top + (height - side) / 2.);
                state.arrow = Some((
                    id,
                    ascending,
                    gpui_kit::Bounds::new(origin, gpui_kit::size(side, side)),
                ));
            }
            state.cells.push(HeaderCell {
                id,
                label,
                align: ColumnAlign::Left,
                x,
                w: layout.width(id),
                sort,
                total: None,
                fill: None,
            });
        }
        TlTreeTableHeader {
            layout: &layout,
            lines: HeaderLines::One,
            x_offset: px(0.),
            m: &m,
            theme: &theme,
            hairline: UiMetrics::hairline(window),
            state: &state,
            listener: self.header_listener.clone(),
        }
        .render(None, window, cx)
    }
}
