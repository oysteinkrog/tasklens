//! Host tabs (UI-SHL-008 and UI-FLT-020). Each tab observes its own fleet state.
use gpui_kit::{AppContext as _, Entity, StyleRefinement, Subscription, WeakEntity};
use gpui_kit::{Bounds, Pixels, canvas};
use std::{cell::Cell, rc::Rc, sync::Arc};
use tl_model::fleet::{MemoryKind, RuleSource};
use tl_ui_base::{
    fleet::{FleetDisplay, FleetHostState, Tone},
    host::HostRegistry,
    settings_global::animations_on,
};
use tl_ui_kit::components::{
    button::{TlButton, TlButtonKind, TlButtonSize},
    icons::TlIcon,
};

use gpui_kit::accesskit::Role;
use gpui_kit::{
    App, Context, FocusHandle, InteractiveElement, IntoElement, MouseButton, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px,
};

use tl_ui_base::hosts_api::HostLinkStatus;
use tl_ui_base::i18n::{tr, tr_args};
use tl_ui_base::selector::TlSelector;

use tl_ui_base::theme::{current, metrics};
use tl_ui_kit::actions::{
    DisconnectHost, EditHost, ReconnectHost, RemoveHost, SelectAllHosts, SelectHost,
};
use tl_ui_kit::components::menu::{TlMenu, open_context_menu_at};
use tl_ui_kit::components::tooltip::{DELAY_CONTROL, HoverTooltip, TlTooltip};

/// Tab height, × ui_scale.
const TAB_H: f32 = 24.0;
/// Tab padding left and right, × ui_scale.
const TAB_PAD: f32 = 8.0;
/// Gap between two tabs, × ui_scale.
const TAB_GAP: f32 = 2.0;
/// Status dot side, × ui_scale.
const DOT: f32 = 6.0;
/// Gap between the dot and the name, × ui_scale.
const DOT_GAP: f32 = 3.0;
/// Opacity of a connecting dot in the off half of its pulse.
const PULSE_LOW: f32 = 0.35;

/// The main window has one selection across all host pages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowSelection {
    All,
    Host(Arc<str>),
}

impl Default for WindowSelection {
    fn default() -> Self {
        Self::Host("local".into())
    }
}

impl gpui_kit::Global for WindowSelection {}

pub fn showing_all(cx: &App) -> bool {
    matches!(
        cx.try_global::<WindowSelection>(),
        Some(WindowSelection::All)
    )
}

/// What one tab shows.
#[derive(Clone, Debug, PartialEq)]
pub struct HostTabInfo {
    pub id: Arc<str>,
    pub name: Arc<str>,
}

/// One tab as last drawn, for tests.
#[cfg(any(test, debug_assertions, feature = "test-hooks"))]
#[derive(Clone, Debug, PartialEq)]
pub struct DrawnHostTab {
    pub label: SharedString,
    pub selected: bool,
    pub status: HostLinkStatus,
    pub tooltip: Option<SharedString>,
    pub bars: Vec<Option<u8>>,
    pub glyph: Option<&'static str>,
    pub draws: u64,
    pub pulse_low: bool,
}

struct TabSlot {
    view: Entity<HostTabView>,
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}

/// The host tab row. The main window sets its content.
#[derive(Default)]
pub struct HostTabs {
    tabs: Vec<HostTabInfo>,
    selected: WindowSelection,
    focus: Option<FocusHandle>,
    views: Vec<Entity<HostTabView>>,
    slots: Vec<TabSlot>,
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub draws: u64,
    available: Option<gpui_kit::Pixels>,
    hidden: Vec<usize>,
    window_hidden: bool,
}

impl HostTabs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the tabs and the window selection. Notifies only on a change.
    pub fn set(
        &mut self,
        tabs: Vec<HostTabInfo>,
        selected: WindowSelection,
        cx: &mut Context<Self>,
    ) {
        if self.selected == selected && self.tabs == tabs {
            return;
        }
        let fleet = HostRegistry::fleet(cx);
        // Removing the shown host first selects a survivor in the old window list.
        // Wait for sync_hosts to install the new list before binding its states.
        if !tabs.is_empty()
            && !fleet
                .read(cx)
                .entries
                .iter()
                .map(|e| &e.id)
                .eq(tabs.iter().map(|t| &t.id))
        {
            return;
        }
        let mut old = std::mem::take(&mut self.views);
        self.views = tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| {
                let state = fleet.read(cx).entries[i].state.clone();
                let active = matches!(&selected, WindowSelection::Host(id) if id == &tab.id);
                let menu = i > 0 && selected != WindowSelection::All;
                if let Some(pos) = old.iter().position(|v| v.read(cx).state == state) {
                    let view = old.swap_remove(pos);
                    view.update(cx, |v, cx| {
                        if v.index != i
                            || v.name != tab.name
                            || v.selected != active
                            || v.menu != menu
                        {
                            v.index = i;
                            v.name = tab.name.clone();
                            v.selected = active;
                            v.menu = menu;
                            cx.notify();
                        }
                    });
                    view
                } else {
                    let strip = cx.weak_entity();
                    cx.new(|cx| HostTabView {
                        index: i,
                        name: tab.name.clone(),
                        selected: active,
                        menu,
                        strip,
                        values: TabValues::new(state.read(cx).display()),
                        _watch: cx.observe(&state, |v: &mut HostTabView, _, cx| v.refresh(cx)),
                        window_hidden: self.window_hidden,
                        state,
                        low: false,
                        #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
                        drawn: None,
                    })
                }
            })
            .collect();
        self.slots.clear();
        self.tabs = tabs;
        self.selected = selected;
        cx.notify();
    }

    // A parked host can reconnect even when the window has withdrawn demand.
    pub(super) fn set_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        if self.window_hidden == hidden {
            return;
        }
        self.window_hidden = hidden;
        for view in &self.views {
            view.update(cx, |v, cx| {
                v.window_hidden = hidden;
                if !hidden {
                    v.refresh(cx);
                }
            });
        }
    }

    pub fn flip_pulse(&mut self, cx: &mut Context<Self>) {
        if self.window_hidden {
            return;
        }
        let animate = animations_on(cx);
        for view in &self.views {
            let tab = view.read(cx);
            if tab.values.link == HostLinkStatus::Connecting && (animate || tab.low) {
                view.update(cx, |v, cx| {
                    v.low = animate && !v.low;
                    cx.notify();
                });
            }
        }
    }

    /// Paint the tabs as siblings of the cached title bar. A notification from
    /// one tab then leaves the title bar and the other tab caches intact.
    pub(super) fn live_tabs(strip: Entity<Self>) -> impl IntoElement {
        canvas(
            move |_, window, cx| {
                let slots = &strip.read(cx).slots;
                let mut tabs = Vec::with_capacity(slots.len());
                for slot in slots {
                    let Some(bounds) = slot.bounds.get() else {
                        continue;
                    };
                    let style = StyleRefinement::default().size_full();
                    tabs.push((bounds, slot.view.clone().cached(style).into_any_element()));
                }
                for (bounds, tab) in &mut tabs {
                    tab.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                }
                tabs
            },
            |_, tabs, window, cx| {
                for (_, mut tab) in tabs {
                    tab.paint(window, cx);
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    pub fn tabs(&self) -> &[HostTabInfo] {
        &self.tabs
    }

    pub fn selected(&self) -> &WindowSelection {
        &self.selected
    }

    /// The tabs as last drawn.
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    pub fn drawn(&self, cx: &App) -> Vec<DrawnHostTab> {
        self.views
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.hidden.contains(i))
            .filter_map(|(_, v)| v.read(cx).drawn.clone())
            .collect()
    }

    /// Opens the context menu of the remote host `name` at `at`: Reconnect, Disconnect, Edit and
    /// Remove (UI-SHL-008). Each item acts on the host by name.
    pub fn open_menu(
        &mut self,
        name: &Arc<str>,
        at: gpui_kit::Point<gpui_kit::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected == WindowSelection::All {
            return;
        }
        let focus = self.focus.get_or_insert_with(|| cx.focus_handle()).clone();
        let name = name.to_string();
        let menu = TlMenu::build(window, cx, focus, move |menu, _, cx| {
            menu.item(
                tr(cx, "shell-host-menu-reconnect"),
                Box::new(ReconnectHost(name.clone())),
            )
            .item(
                tr(cx, "shell-host-menu-disconnect"),
                Box::new(DisconnectHost(name.clone())),
            )
            .item(
                tr(cx, "shell-host-menu-edit"),
                Box::new(EditHost(name.clone())),
            )
            .separator()
            .item(
                tr(cx, "shell-host-menu-remove"),
                Box::new(RemoveHost(name.clone())),
            )
        });
        open_context_menu_at(at, window, cx, menu);
    }
}

#[derive(PartialEq)]
struct TabValues {
    link: HostLinkStatus,
    failure: Option<HostLinkStatus>,
    tone: Tone,
    reason: Option<(RuleSource, Option<Arc<str>>)>,
    bars: Vec<Option<u8>>,
    labels: [Option<Arc<str>>; 2],
}

impl TabValues {
    fn new(d: &FleetDisplay) -> Self {
        let winner = |key: &Option<Arc<str>>| {
            d.devices
                .iter()
                .find(|g| Some(&g.device.key) == key.as_ref())
        };
        let only = d
            .devices
            .first()
            .filter(|_| d.complete && d.installed == Some(1));
        let busy = winner(&d.busiest).or(only);
        let full =
            winner(&d.fullest).or(only.filter(|g| g.device.memory_kind == MemoryKind::Dedicated));
        let mut bars = vec![d.cpu, d.ram_pct];
        if d.installed != Some(0) || !d.complete {
            bars.push(busy.and_then(|g| g.load));
            if !d.complete
                || d.devices.is_empty()
                || d.devices
                    .iter()
                    .any(|g| g.device.memory_kind != MemoryKind::Shared)
            {
                bars.push(full.and_then(|g| g.vram_pct));
            }
        }
        if d.tone == Tone::Incompatible {
            bars.clear();
        }
        let label = |g: &tl_ui_base::fleet::DisplayGpu| g.device.label.clone();
        Self {
            link: d.link.clone(),
            failure: d.failure.clone(),
            tone: d.tone,
            reason: d
                .reason
                .as_ref()
                .map(|(source, key)| (*source, winner(key).map(label))),
            bars,
            labels: [busy.map(label), full.map(label)],
        }
    }

    fn glyph(&self) -> Option<&'static str> {
        match self.tone {
            Tone::Offline => Some("×"),
            Tone::Incompatible => Some("≠"),
            tone if tone.trouble() => Some("!"),
            _ => None,
        }
    }

    fn description(&self, name: &str, cx: &App) -> SharedString {
        let mut parts = vec![name.to_owned()];
        if self.link == HostLinkStatus::Connecting && self.failure.is_some() {
            parts.push(tr(cx, "fleet-connecting").to_string());
        }
        parts.push(
            tr(
                cx,
                match self.tone {
                    Tone::Connecting => "fleet-connecting",
                    Tone::Offline => "fleet-offline",
                    Tone::Incompatible => "fleet-incompatible-link",
                    Tone::Legacy => "fleet-legacy",
                    Tone::Memory => "fleet-memory",
                    Tone::Hot => "fleet-hot",
                    Tone::Working => "fleet-working",
                    Tone::Calm => "fleet-calm",
                },
            )
            .to_string(),
        );
        match &self.failure {
            Some(HostLinkStatus::Failed(why)) => parts.push(
                tr_args(
                    cx,
                    "shell-host-tab-failed",
                    &[("reason", why.to_string().into())],
                )
                .to_string(),
            ),
            Some(HostLinkStatus::Incompatible { engine, needs }) => parts.push(
                tr_args(
                    cx,
                    "shell-host-tab-incompatible",
                    &[
                        ("version", engine.app_version.to_string().into()),
                        ("engine", engine.proto.to_string().into()),
                        ("needs", needs.to_string().into()),
                    ],
                )
                .to_string(),
            ),
            _ => (),
        }
        if let Some((source, device)) = &self.reason {
            use RuleSource::*;
            let key = match source {
                Cpu => "shell-fleet-cpu",
                Gpu => "shell-fleet-gpu",
                Net => "fleet-network",
                Disk => "fleet-disk",
                MemPressure => "fleet-pressure",
                MemStall => "fleet-stall",
                SwapIn => "fleet-swap",
                CpuTemp => "fleet-cpu-temp",
                GpuTemp => "fleet-gpu-temp",
                CpuThrottle => "fleet-cpu-throttle",
                GpuThrottle => "fleet-gpu-throttle",
            };
            let mut reason = tr(cx, key).to_string();
            if let Some(label) = device {
                reason.push_str(&format!(" {label}"));
            }
            parts.push(reason);
        }
        for (i, pct) in self.bars.iter().enumerate() {
            let key = [
                "shell-fleet-cpu",
                "shell-fleet-ram",
                "shell-fleet-gpu",
                "shell-fleet-vram",
            ][i];
            let mut value = tr(cx, key).to_string();
            if i >= 2
                && let Some(label) = &self.labels[i - 2]
            {
                value.push_str(&format!(" {label}"));
            }
            let pct = pct.map_or_else(|| tr(cx, "fleet-unknown").to_string(), |p| format!("{p}%"));
            parts.push(format!("{value} {pct}"));
        }
        parts.join(" · ").into()
    }
}

struct HostTabView {
    index: usize,
    name: Arc<str>,
    selected: bool,
    menu: bool,
    strip: WeakEntity<HostTabs>,
    state: Entity<FleetHostState>,
    _watch: Subscription,
    values: TabValues,
    low: bool,
    window_hidden: bool,
    #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
    drawn: Option<DrawnHostTab>,
}

impl HostTabView {
    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.window_hidden {
            return;
        }
        let next = TabValues::new(self.state.read(cx).display());
        if next != self.values {
            self.values = next;
            if self.values.link != HostLinkStatus::Connecting {
                self.low = false;
            }
            cx.notify();
        }
    }
}

impl Render for HostTabs {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
        {
            self.draws += 1;
        }
        let m = *metrics(cx);
        let s = m.ui_scale;
        let theme = current(cx).clone();
        let view = cx.weak_entity();
        let focus = self.focus.get_or_insert_with(|| cx.focus_handle()).clone();
        let mut row = div()
            .tl_selector(|| "HostTabs".into())
            .track_focus(&focus)
            .flex()
            .w_full()
            .items_center()
            .gap(px(TAB_GAP * s))
            .h_full();
        let all = self.selected == WindowSelection::All;
        if self.tabs.len() >= 2 {
            let name = tr(cx, "shell-host-tab-all");
            let hover = theme.tab_hover;
            row = row.child(
                div()
                    .id("HostTabAll")
                    .tl_selector(|| "HostTabAll".into())
                    .role(Role::Tab)
                    .aria_label(name.clone())
                    .flex()
                    .flex_none()
                    .items_center()
                    .h(px(TAB_H * s))
                    .px(px(TAB_PAD * s))
                    .rounded(m.radius_small)
                    .text_size(m.text.sm)
                    .text_color(theme.text_primary)
                    .when(all, |el| el.border_1().border_color(theme.accent))
                    .hover(move |st| st.bg(hover))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, window, cx| {
                        cx.stop_propagation();
                        window.dispatch_action(Box::new(SelectAllHosts), cx);
                    })
                    .child(name),
            );
        }
        // Reserve the widest glyph and four bars so samples never move a tab.
        let slot = px(118. * s);
        let fixed = px(48. * s);
        let desired = fixed + slot * self.views.len() as f32;
        let width = self.available.unwrap_or(desired);
        let count = if width >= desired {
            self.views.len()
        } else {
            (f32::from(width - fixed - px(super::tabstrip::OVERFLOW_SLOT * s)) / f32::from(slot))
                .floor()
                .max(1.) as usize
        }
        .min(self.views.len());
        let mut visible: Vec<_> = (0..count).collect();
        self.hidden = (count..self.views.len()).collect();
        if let Some(pos) = self
            .hidden
            .iter()
            .position(|&i| self.views[i].read(cx).selected)
        {
            let active = self.hidden.remove(pos);
            if let Some(replaced) = visible.pop() {
                self.hidden.insert(0, replaced);
            }
            visible.push(active);
        }
        // The title bar owns layout. Its cached frames keep these rectangles
        // until a resize, selection or host list change lays them out again.
        self.slots.clear();
        for i in visible {
            let bounds = Rc::new(Cell::new(None));
            self.slots.push(TabSlot {
                view: self.views[i].clone(),
                bounds: bounds.clone(),
            });
            row = row.child(
                canvas(
                    move |rect, window, _| {
                        // Before overflow settles after a resize, keep off-strip tabs
                        // from covering the menu or intercepting its clicks.
                        let clip = window.content_mask().bounds;
                        bounds.set(
                            (rect.left() >= clip.left() && rect.right() <= clip.right())
                                .then_some(rect),
                        );
                    },
                    |_, _, _, _| {},
                )
                .flex_none()
                .w(slot - px(TAB_GAP * s))
                .h(px(TAB_H * s)),
            );
        }
        if !self.hidden.is_empty() {
            let strip = view.clone();
            row = row.child(
                div()
                    .tl_selector(|| "HostTabOverflow".into())
                    .flex_none()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        TlButton::new("HostTabMore", TlButtonKind::Icon)
                            .size(TlButtonSize::Sm)
                            .icon(TlIcon::ChevronsRight)
                            .tooltip(tr(cx, "shell-tab-more"))
                            .tab_stop(false)
                            .on_click(move |event, window, cx| {
                                let Some(strip) = strip.upgrade() else { return };
                                let context = window.focused(cx).unwrap_or_else(|| focus.clone());
                                let menu =
                                    TlMenu::build(window, cx, context, move |menu, _, cx| {
                                        let strip = strip.read(cx);
                                        strip.hidden.iter().fold(menu, |menu, &i| {
                                            menu.item(
                                                SharedString::from(strip.tabs[i].name.to_string()),
                                                Box::new(SelectHost(i)),
                                            )
                                        })
                                    });
                                open_context_menu_at(event.position(), window, cx, menu);
                            }),
                    ),
            );
        }
        div()
            .w(desired)
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .child(row.justify_end())
            .on_children_prepainted(move |bounds, _, cx| {
                if let Some(b) = bounds.first()
                    && b.size.width != width
                {
                    let available = b.size.width;
                    let view = view.clone();
                    cx.defer(move |cx| {
                        let _ = view.update(cx, |strip, cx| {
                            strip.available = Some(available);
                            cx.notify();
                        });
                    });
                }
            })
    }
}

impl Render for HostTabView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let m = *metrics(cx);
        let s = m.ui_scale;
        let theme = current(cx).clone();
        let i = self.index;
        let name = SharedString::from(self.name.to_string());
        let tooltip = self.values.description(&name, cx);
        let glyph = self.values.glyph();
        let low = self.low && animations_on(cx);
        #[cfg(any(test, debug_assertions, feature = "test-hooks"))]
        {
            self.drawn = Some(DrawnHostTab {
                label: name.clone(),
                selected: self.selected,
                status: self.values.link.clone(),
                tooltip: Some(tooltip.clone()),
                bars: self.values.bars.clone(),
                glyph,
                draws: self.drawn.as_ref().map_or(1, |d| d.draws + 1),
                pulse_low: low,
            });
        }
        let dot = match self.values.link {
            HostLinkStatus::Connecting => theme.status.warning,
            HostLinkStatus::Failed(_) | HostLinkStatus::Incompatible { .. } => theme.status.danger,
            HostLinkStatus::Connected => match self.values.tone {
                Tone::Calm => theme.status.success,
                Tone::Working => theme.accent,
                Tone::Legacy => theme.status.warning,
                _ => theme.status.danger,
            },
        };
        let hover = theme.tab_hover;
        let bars = div()
            .flex()
            .flex_none()
            .items_end()
            .gap(px(s))
            .opacity(if self.values.link == HostLinkStatus::Connected {
                1.
            } else {
                0.6
            })
            .children(self.values.bars.iter().map(|pct| {
                let height = (14. * s).round();
                let track = div()
                    .flex()
                    .flex_col()
                    .justify_end()
                    .w(px(3. * s))
                    .h(px(height));
                match pct {
                    None => track
                        .justify_center()
                        .child(div().h(px(1.)).bg(theme.text_secondary)),
                    Some(p) => track.bg(theme.divider).child(
                        div()
                            .h(px((height * f32::from(*p) / 100.).round()))
                            .bg(theme.accent),
                    ),
                }
            }));
        let tab = div()
            .id(("HostTab", i))
            .tl_selector(move || format!("HostTab{i}"))
            .role(Role::Tab)
            .aria_label(tooltip.clone())
            .flex()
            .w_full()
            .items_center()
            .gap(px(DOT_GAP * s))
            .h(px(TAB_H * s))
            .px(px(TAB_PAD * s))
            .rounded(m.radius_small)
            .text_size(m.text.sm)
            .text_color(theme.text_primary)
            .whitespace_nowrap()
            .when(self.selected, |el| el.border_1().border_color(theme.accent))
            .hover(move |st| st.bg(hover))
            // A click on a tab never starts a window drag.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                window.dispatch_action(Box::new(SelectHost(i)), cx);
            })
            .when(self.menu, |el| {
                let host = self.name.clone();
                let view = self.strip.clone();
                el.on_mouse_down(MouseButton::Right, move |ev, window, cx| {
                    cx.stop_propagation();
                    view.update(cx, |tabs, cx| {
                        tabs.open_menu(&host, ev.position, window, cx);
                    })
                    .ok();
                })
            })
            .child(
                div()
                    .flex_none()
                    .size(px(DOT * s))
                    .rounded_full()
                    .bg(dot)
                    .opacity(if low { PULSE_LOW } else { 1. }),
            )
            .children(glyph.map(|g| div().flex_none().text_color(dot).child(g)))
            .child(div().flex_1().min_w_0().truncate().child(name))
            .child(bars);
        let tip = HoverTooltip::state(("HostTabTip", i), window, cx);
        HoverTooltip::attach(
            &tip,
            tab,
            DELAY_CONTROL,
            TlTooltip::text(tooltip).build(),
            window,
            cx,
        )
    }
}
