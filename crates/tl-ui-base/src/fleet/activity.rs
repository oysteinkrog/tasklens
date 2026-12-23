use super::*;
use crate::{
    queue::{HostWorkload, Receipt, Worker},
    settings_global::TlSettings,
};
use tl_ui_settings::fleet::LowActivity;

pub(super) fn settings(cx: &App) -> LowActivity {
    cx.try_global::<TlSettings>()
        .map(|_| TlSettings::settings(cx).fleet.low_activity)
        .filter(|low| low.is_valid())
        .unwrap_or_default()
}

pub(super) fn duration(low: LowActivity) -> Duration {
    Duration::from_secs(u64::from(low.for_minutes) * 60)
}

#[derive(Default)]
pub(super) struct Activity {
    strict_since: Option<Instant>,
    wake: Option<Task<()>>,
}

fn qualifies(f: &FleetSnapshot, low: LowActivity, staying: bool) -> bool {
    let Some(h) = &f.health else { return false };
    let below = |value: Option<f32>, limit: u8| {
        value.is_some_and(|v| {
            v >= 0.
                && if staying {
                    v <= f32::from(limit + low.exit_margin_pct)
                } else {
                    v < f32::from(limit)
                }
        })
    };
    h.window_complete
        && f.inventory_complete
        && f.installed_count == Some(f.devices.len() as u32)
        && f.devices.len() == h.gpu_max_pct.len()
        && below(h.cpu_max_pct, low.cpu_below_pct)
        && f.devices
            .iter()
            .zip(h.gpu_max_pct.iter())
            .all(|(g, (key, peak))| g.key == *key && below(*peak, low.gpu_below_pct))
}

// Return the eligibility start and the next change possible without a poll.
fn eligibility(
    worker: &Worker,
    receipt: Receipt,
    now: Instant,
    window: Duration,
) -> Option<(Option<Instant>, Duration)> {
    if !matches!(worker.state.as_str(), "up" | "busy")
        || !worker.routing
        || worker.held
        || worker.frozen
        || worker.away_gated
    {
        return None;
    }
    let status = receipt.age_of(worker.status_at?, now)?;
    let expires = Duration::from_secs(60).checked_sub(status)? + Duration::from_nanos(1);
    let age = receipt.age_of(worker.eligible_since?, now)?;
    if age < window {
        return Some((None, expires.min(window - age)));
    }
    Some((Some(now.checked_sub(age)?), expires))
}

impl FleetHostState {
    /// Borrow the mapped worker and its attempts from the current fresh snapshot.
    pub fn workload<'a>(&self, cx: &'a App) -> Option<HostWorkload<'a>> {
        self.queues
            .read(cx)
            .workload(&self.id, cx.background_executor().now())
    }

    pub(super) fn update_activity(&mut self, now: Instant, cx: &mut Context<Self>) {
        let low = settings(cx);
        let window = duration(low);
        let Some((f, received)) = self
            .sample
            .as_ref()
            .zip(self.received_at)
            .filter(|(_, t)| self.legacy_since.is_none() && now.duration_since(*t) < window)
        else {
            self.activity = Activity::default();
            self.low_since = None;
            return;
        };
        if qualifies(f, low, false) {
            // The first complete maximum already covers the preceding window.
            if self.activity.strict_since.is_none() {
                self.activity.strict_since = received.checked_sub(window);
            }
        } else {
            self.activity.strict_since = None;
            if !qualifies(f, low, true) {
                self.low_since = None;
            }
        }
        let eligible = self
            .queues
            .read(cx)
            .worker(&self.id, now)
            .and_then(|(w, r)| eligibility(w, r, now, window));
        self.activity.wake = eligible.map(|(_, delay)| {
            let timer = cx.background_executor().timer(delay);
            cx.spawn(async move |this, cx| {
                timer.await;
                let _ = this.update(cx, |state, cx| state.queue_changed(cx));
            })
        });
        self.low_since = eligible
            .and_then(|(since, _)| since)
            .zip(self.low_since.or(self.activity.strict_since))
            .map(|(worker, load)| worker.max(load));
    }

    pub(super) fn queue_changed(&mut self, cx: &mut Context<Self>) {
        self.update_activity(cx.background_executor().now(), cx);
        self.sync_display(cx);
        cx.emit(FleetEvent::Freshness);
    }
}

#[cfg(test)]
mod tests;
