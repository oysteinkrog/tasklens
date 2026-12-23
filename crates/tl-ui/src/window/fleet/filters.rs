use super::*;
use std::time::Instant;
use tl_ui_base::{
    fleet::{FleetEvent, Tone},
    hosts_api::HostLinkStatus,
};
use tl_ui_settings::fleet::{FleetFilters, LowActivity};

const HOLD: Duration = Duration::from_secs(10);

fn effective(mut filters: FleetFilters) -> FleetFilters {
    if !filters.free_ram {
        filters.min_ram_gib = 0;
    }
    if !filters.free_vram {
        filters.min_vram_gib = 0;
    }
    filters
}

fn matches(f: FleetFilters, low: LowActivity, s: &FleetHostState) -> bool {
    if s.link != HostLinkStatus::Connected {
        return !(f.low_cpu
            || f.low_gpu
            || f.low_activity
            || f.free_ram
            || f.free_vram
            || f.no_running_workload);
    }
    let bytes = |gib: u32| u64::from(gib) << 30;
    (!f.low_cpu
        || s.cpu_pct
            .is_some_and(|p| p >= 0. && p < f32::from(low.cpu_below_pct)))
        && (!f.low_gpu
            || s.gpu.as_ref().is_some_and(|g| {
                g.inventory_complete
                    && !g.rows.is_empty()
                    && g.rows.iter().all(|r| {
                        r.utilization_pct
                            .is_some_and(|p| p < f32::from(low.gpu_below_pct))
                    })
            }))
        && (!f.low_activity || s.low_since.is_some())
        && (!f.free_ram
            || s.sample
                .as_ref()
                .and_then(|v| v.ram_available_bytes)
                .is_some_and(|n| n >= bytes(f.min_ram_gib)))
        && (!f.free_vram
            || s.gpu.as_ref().is_some_and(|g| {
                g.rows.iter().any(|r| {
                    r.vram
                        .is_some_and(|v| v.free_bytes() >= bytes(f.min_vram_gib))
                })
            }))
        && (!f.no_running_workload || s.unit_count == Some(0))
}

#[derive(Default)]
pub(super) struct Membership {
    ordinary: bool,
    trouble: bool,
    pending: Option<(Instant, Task<()>)>,
}

impl HostBlock {
    pub(super) fn evaluate(
        &mut self,
        filters: FleetFilters,
        reset: bool,
        cx: &mut Context<FleetPage>,
    ) -> bool {
        let s = self.view.read(cx).state.read(cx);
        let tone = s.display().tone;
        let matched = matches(filters, TlSettings::settings(cx).fleet.low_activity, s);
        let now = cx.background_executor().now();
        let m = &mut self.membership;
        if reset || matched == m.ordinary || m.pending.as_ref().is_some_and(|(due, _)| now >= *due)
        {
            m.ordinary = matched;
            m.pending = None;
        } else if m.pending.is_none() {
            let id = self.id.clone();
            let timer = cx.background_executor().timer(HOLD);
            let task = cx.spawn(async move |this, cx| {
                timer.await;
                let _ = this.update(cx, |page, cx| page.update_membership(&id, cx));
            });
            m.pending = Some((now + HOLD, task));
        }
        let previous = (self.member, self.calm);
        m.trouble = tone.trouble();
        self.member = m.ordinary && (!filters.trouble_only || m.trouble);
        self.calm = tone == Tone::Calm;
        previous != (self.member, self.calm)
    }
}

impl FleetPage {
    pub(super) fn empty_message(&self) -> Option<&'static str> {
        if !self.preset.filters.trouble_only || !self.list.items.is_empty() {
            return None;
        }
        Some(if self.list.blocks.iter().any(|b| b.membership.trouble) {
            "fleet-no-filter-match"
        } else {
            "fleet-no-trouble"
        })
    }

    pub(super) fn watch_filters(
        state: &Entity<FleetHostState>,
        id: Arc<str>,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(state, move |page, _, _: &FleetEvent, cx| {
            page.update_membership(&id, cx)
        })
    }

    fn update_membership(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(block) = self.list.blocks.iter_mut().find(|b| b.id.as_ref() == id) else {
            return;
        };
        let member = block.member;
        let trouble = block.membership.trouble;
        if block.evaluate(self.preset.filters, false, cx)
            && !block.revealed
            && (member != block.member
                || (member
                    && self.list.folding
                    && !self
                        .list
                        .expanded_groups
                        .contains(&block.group_key(self.list.grouped))))
        {
            let anchor = self.list.anchor(cx);
            self.list.restore(anchor, cx);
            cx.notify();
        } else if trouble != block.membership.trouble
            && self.preset.filters.trouble_only
            && self.list.items.is_empty()
            && !self
                .list
                .blocks
                .iter()
                .any(|b| b.id.as_ref() != id && b.membership.trouble)
        {
            // The first or last troubled host changed while another filter hid it.
            cx.notify();
        }
    }

    pub(super) fn reset_filters(&mut self, cx: &mut Context<Self>) {
        for b in &mut self.list.blocks {
            b.evaluate(self.preset.filters, true, cx);
        }
    }

    pub(super) fn edit_filters(
        &mut self,
        edit: impl FnOnce(&mut FleetFilters),
        cx: &mut Context<Self>,
    ) {
        let previous = effective(self.preset.filters);
        edit(&mut self.preset.filters);
        TlSettings::update(cx, |d| {
            d.settings.fleet.presets.edit().filters = self.preset.filters
        });
        if previous != effective(self.preset.filters) {
            let anchor = self.list.anchor(cx);
            self.reset_filters(cx);
            self.list.restore(anchor, cx);
        }
        cx.notify();
    }
}
