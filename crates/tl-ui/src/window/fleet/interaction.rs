use super::*;
use gpui_kit::{KeyDownEvent, Modifiers};
use std::cmp::{Ordering, Reverse};
use tl_ui_kit::actions::SelectHost;
use tl_ui_table::table::header::{HeaderEvent, HeaderListener};

type StateKey = (
    tl_ui_base::fleet::Tone,
    Reverse<Duration>,
    Option<(u8, Option<Arc<str>>)>,
);

pub(super) fn state_key(s: &FleetHostState, now: std::time::Instant) -> StateKey {
    let (tone, age) = s.tone_and_age(now);
    (
        tone,
        Reverse(age),
        s.display().reason.as_ref().map(|(src, k)| {
            use tl_model::fleet::RuleSource::*;
            let rank = match src {
                MemPressure | GpuTemp => 1,
                SwapIn | CpuThrottle => 2,
                GpuThrottle => 3,
                _ => 0,
            };
            (rank, k.clone())
        }),
    )
}

pub(super) struct Anchor {
    order: Vec<Arc<str>>,
    top: Option<Arc<str>>,
    header: bool,
    device: Option<Arc<str>>,
    offset: gpui_kit::Pixels,
}

impl VisibleList {
    fn index(&self, id: &str) -> Option<usize> {
        self.order
            .iter()
            .find(|(key, _)| key.as_ref() == id)
            .map(|(_, index)| *index)
    }

    pub(super) fn anchor(&self, cx: &App) -> Anchor {
        // All rows have the same height. At an exact boundary the next row is visible.
        let height = TlTreeTableHeader::<TableField>::height(HeaderLines::One, metrics(cx));
        let y = self.scroll.offset().y;
        let index = (-f32::from(y) / f32::from(height)).floor() as usize;
        let (top, device, header) = match self.items.get(index) {
            Some(ListItem::Header { id, .. }) => (Some(id.clone()), None, true),
            Some(ListItem::Row(view)) => {
                let row = view.read(cx);
                (Some(row.id.clone()), row.device.clone(), false)
            }
            Some(ListItem::Fold { .. }) | None => (None, None, false),
        };
        Anchor {
            order: self.order.iter().map(|(id, _)| id.clone()).collect(),
            top,
            header,
            device,
            offset: y + height * index as f32,
        }
    }

    pub(super) fn restore(&mut self, anchor: Anchor, cx: &mut App) {
        self.rebuild();
        let resolve = |id: &Arc<str>| {
            let at = anchor.order.iter().position(|k| k == id)?;
            anchor.order[at..]
                .iter()
                .chain(anchor.order[..at].iter().rev())
                .find(|key| self.index(key).is_some())
                .cloned()
        };
        let selected = self
            .selected
            .as_ref()
            .and_then(resolve)
            .or_else(|| self.order.first().map(|(id, _)| id.clone()));
        if let Some(top) = &anchor.top
            && let Some(id) = resolve(top)
            && let Some(parent) = self.index(&id)
        {
            let child = anchor
                .device
                .as_ref()
                .filter(|_| &id == top)
                .and_then(|key| {
                    self.blocks
                        .iter()
                        .find(|b| b.id == id)?
                        .children
                        .iter()
                        .position(|v| v.read(cx).device.as_ref() == Some(key))
                });
            let index = if anchor.header
                && parent > 0
                && matches!(self.items.get(parent - 1), Some(ListItem::Header { .. }))
            {
                parent - 1
            } else {
                child.map_or(parent, |i| parent + 1 + i)
            };
            let h = TlTreeTableHeader::<TableField>::height(HeaderLines::One, metrics(cx));
            let mut offset = self.scroll.offset();
            offset.y = anchor.offset - h * index as f32;
            self.scroll.set_offset(offset);
        }
        self.select(selected, cx);
    }

    fn select(&mut self, id: Option<Arc<str>>, cx: &mut App) {
        self.selected = id;
        for b in &self.blocks {
            let selected = Some(&b.id) == self.selected.as_ref();
            if b.view.read(cx).selected != selected {
                b.view.update(cx, |row, cx| {
                    row.selected = selected;
                    cx.notify();
                });
            }
        }
    }
}

#[cfg(test)]
#[gpui_kit::test]
fn last_visible_host_removed(cx: &mut gpui_kit::TestAppContext) {
    let id: Arc<str> = "local".into();
    let mut list = VisibleList {
        selected: Some(id.clone()),
        ..Default::default()
    };
    let anchor = Anchor {
        order: vec![id.clone()],
        top: Some(id),
        header: false,
        device: None,
        offset: px(0.),
    };
    cx.update(|cx| list.restore(anchor, cx));
    assert!(list.selected.is_none());
}

impl FleetPage {
    pub fn selected_host(&self) -> Option<&str> {
        self.list.selected.as_deref()
    }

    pub(super) fn open(&self, window: &mut Window, cx: &mut App) {
        if let Some(i) = self
            .rows(cx)
            .iter()
            .position(|e| Some(&e.id) == self.list.selected.as_ref())
        {
            window.dispatch_action(Box::new(SelectHost(i)), cx);
        }
    }

    pub(super) fn select_row(
        &mut self,
        id: &Arc<str>,
        reveal: bool,
        scroll: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.list.blocks.iter().any(|b| b.id == *id) {
            return;
        }
        let mut changed = false;
        for block in &mut self.list.blocks {
            let pinned = block.id == *id && (reveal || block.revealed);
            changed |= block.revealed != pinned;
            block.revealed = pinned;
        }
        if changed {
            let anchor = self.list.anchor(cx);
            self.restore_list(anchor, cx);
            cx.notify();
        }
        self.list.select(Some(id.clone()), cx);
        if scroll && let Some(index) = self.list.index(id) {
            self.list.scroll.scroll_to_item(index);
        }
    }

    pub(super) fn click(
        &mut self,
        id: &Arc<str>,
        disclosure: bool,
        count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus.focus(window, cx);
        self.select_row(id, false, false, cx);
        if disclosure {
            let expanded = self
                .list
                .blocks
                .iter()
                .any(|b| b.id == *id && b.view.read(cx).expanded);
            self.expand(id, !expanded, cx);
        } else if count == 2 {
            self.open(window, cx);
        }
    }

    pub(super) fn key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.modifiers != Modifiers::none() || !self.focus.is_focused(window) {
            return;
        }
        let Some(id) = self.list.selected.clone() else {
            return;
        };
        match ev.keystroke.key.as_str() {
            "enter" => self.open(window, cx),
            "left" | "right" => self.expand(&id, ev.keystroke.key == "right", cx),
            "up" | "down" => {
                let Some(i) = self.list.order.iter().position(|(key, _)| *key == id) else {
                    return;
                };
                let next = if ev.keystroke.key == "up" {
                    i.saturating_sub(1)
                } else {
                    i + 1
                };
                if let Some((target, _)) = self.list.order.get(next).cloned() {
                    self.select_row(&target, false, true, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    pub(super) fn expand(&mut self, id: &Arc<str>, expand: bool, cx: &mut Context<Self>) {
        let anchor = self.list.anchor(cx);
        if self.set_expanded(id, expand, cx) {
            self.restore_list(anchor, cx);
            cx.notify();
        }
    }

    pub(super) fn set_expanded(
        &mut self,
        id: &Arc<str>,
        expand: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(block) = self.list.blocks.iter().find(|b| b.id == *id) else {
            return false;
        };
        let row = block.view.read(cx);
        if row.expanded == expand || (expand && !row.disclosure && !self.list.expand_all) {
            return false;
        }
        block.view.update(cx, |row, cx| {
            row.expanded = expand;
            cx.notify();
        });
        self.update_children(id, cx)
    }

    pub(super) fn sync_devices(&mut self, id: &Arc<str>, cx: &mut Context<Self>) {
        if self.update_children(id, cx) {
            let anchor = self.list.anchor(cx);
            self.restore_list(anchor, cx);
            cx.notify();
        }
    }

    fn update_children(&mut self, id: &Arc<str>, cx: &mut Context<Self>) -> bool {
        let Some(i) = self.list.blocks.iter().position(|b| b.id == *id) else {
            return false;
        };
        let b = &self.list.blocks[i];
        let row = b.view.read(cx);
        if !row.expanded && b.children.is_empty() {
            return false;
        }
        let state = row.state.clone();
        let devices = if row.expanded {
            &state.read(cx).display().devices[..]
        } else {
            &[]
        };
        if devices
            .iter()
            .map(|g| &g.device.key)
            .eq(b.children.iter().filter_map(|v| v.read(cx).device.as_ref()))
        {
            return false;
        }
        let keys: Vec<_> = devices.iter().map(|g| g.device.key.clone()).collect();
        let page = cx.weak_entity();
        let b = &mut self.list.blocks[i];
        b.children = keys
            .into_iter()
            .map(|key| {
                b.children
                    .iter()
                    .find(|v| v.read(cx).device.as_ref() == Some(&key))
                    .cloned()
                    .unwrap_or_else(|| {
                        cx.new(|cx| {
                            HostRow::new(
                                page.clone(),
                                id.clone(),
                                Some(key),
                                id.clone(),
                                state.clone(),
                                self.columns.clone(),
                                cx,
                            )
                        })
                    })
            })
            .collect();
        true
    }

    pub(super) fn header_listener(cx: &Context<Self>) -> HeaderListener {
        let page = cx.weak_entity();
        let pressed = std::cell::Cell::new(None);
        Rc::new(move |event, window, cx| match event {
            HeaderEvent::Down { pos, .. } => pressed.set(Some(pos)),
            HeaderEvent::Up { hovered, .. } => {
                if let Some(pos) = pressed.take()
                    && hovered == Some(pos)
                {
                    let _ = page.update(cx, |page, cx| {
                        page.focus.focus(window, cx);
                        let col = page.columns.visible_columns()[pos];
                        let asc = page
                            .list
                            .sort
                            .as_ref()
                            .filter(|s| s.0 == col)
                            .map_or(matches!(col.0, Column::Host | Column::State), |s| !s.1);
                        page.preset.sort = FleetSort::Column {
                            column: col.0,
                            ascending: asc,
                        };
                        TlSettings::update(cx, |d| {
                            d.settings.fleet.presets.edit().sort = page.preset.sort
                        });
                        page.sort_by(Sort(col, asc), cx);
                    });
                }
            }
            _ => {}
        })
    }

    fn sort_by(&mut self, sort: Sort, cx: &mut Context<Self>) {
        let anchor = self.list.anchor(cx);
        self.sort_blocks(sort, cx);
        self.restore_list(anchor, cx);
        cx.notify();
    }

    fn sort_blocks(&mut self, sort: Sort, cx: &App) {
        let now = cx.background_executor().now();
        self.list.blocks.sort_by(|a, b| {
            let left = a.view.read(cx);
            let right = b.view.read(cx);
            let x = left.state.read(cx);
            let y = right.state.read(cx);
            let metric = |s: &FleetHostState| match sort.0.0 {
                Column::Cpu => s.cpu_pct.map(f64::from),
                Column::Ram => s.ram_pct(),
                Column::Gpu => s.gpu.as_ref()?.busiest.as_ref().map(|(_, n)| f64::from(*n)),
                Column::Vram => s.gpu.as_ref()?.fullest.as_ref().map(|(_, v)| v.percent()),
                Column::Workload => s.unit_count.map(f64::from),
                _ => None,
            };
            let order = match sort.0.0 {
                Column::Host => a.name.cmp(&b.name),
                Column::State => state_key(x, now)
                    .cmp(&state_key(y, now))
                    .then_with(|| a.id.cmp(&b.id)),
                _ => match (metric(x), metric(y)) {
                    (Some(a), Some(b)) => a.total_cmp(&b),
                    (Some(_), None) => return Ordering::Less,
                    (None, Some(_)) => return Ordering::Greater,
                    _ => Ordering::Equal,
                },
            };
            if sort.1 { order } else { order.reverse() }
        });
        self.list.sort = Some(sort);
    }

    /// Apply a preset once. The registry order remains the order of the host tabs.
    pub(super) fn apply_table_preset(
        &mut self,
        sort: Option<(TableField, bool)>,
        low_first: bool,
        expand_all: bool,
        cx: &mut Context<Self>,
    ) {
        let anchor = self.list.anchor(cx);
        self.list.grouped = self.preset.group_by_role;
        self.list.folding = self.preset.fold_calm;
        self.list.expanded_groups.clear();
        self.reset_filters(cx);
        let entries = &self.hosts.read(cx).entries;
        self.list.blocks.sort_by_key(|b| {
            (
                low_first && b.view.read(cx).state.read(cx).low_since.is_none(),
                entries.iter().position(|e| e.id == b.id),
            )
        });
        self.list.sort = None;
        self.list.expand_all = expand_all;
        for id in self
            .list
            .blocks
            .iter()
            .map(|b| b.id.clone())
            .collect::<Vec<_>>()
        {
            self.set_expanded(&id, expand_all, cx);
        }
        if let Some((col, asc)) = sort {
            self.sort_blocks(Sort(col, asc), cx);
        }
        self.restore_list(anchor, cx);
        cx.notify();
    }
}
