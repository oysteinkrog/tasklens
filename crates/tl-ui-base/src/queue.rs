//! One queue entity for all visible consumers. Workers publish only a wakeup.
//! The UI reads the newest response from the current visibility generation.
use gpui_kit::{Context, Task};
use std::time::{Duration, Instant, SystemTime};
pub use tl_queue::jobd::{self, Queue, Receipt, Snapshot, Worker};
use tl_queue::{Runner, Source};
use tl_ui_settings::fleet::{FleetSettings, WorkerMap, WorkloadSource};

#[derive(Default)]
pub struct QueueState {
    sources: Vec<Provider>,
    pub map: WorkerMap,
    visible: bool,
}

struct Provider {
    config: WorkloadSource,
    queue: Queue,
    runner: Option<Runner<Snapshot>>,
    _reader: Option<Task<()>>,
    expiry: Option<Task<()>>,
}

impl QueueState {
    pub fn queues(&self) -> impl Iterator<Item = (&str, &Queue)> {
        self.sources
            .iter()
            .map(|p| (p.config.id.as_str(), &p.queue))
    }

    pub fn worker(&self, host: &str, now: Instant) -> Option<(&Worker, Receipt)> {
        let (source, id) = self.map.worker(host)?;
        let (snapshot, receipt) = self
            .queues()
            .find(|(key, _)| *key == source)?
            .1
            .fresh(now)?;
        Some((snapshot.workers.iter().find(|w| w.id == id)?, receipt))
    }

    pub fn sync(&mut self, settings: &FleetSettings, visible: bool, cx: &mut Context<Self>) {
        let changed = !self
            .sources
            .iter()
            .map(|p| &p.config)
            .eq(&settings.workload_sources);
        if !changed && self.visible == visible && self.map == settings.worker_map {
            return;
        }
        if changed {
            self.sources.clear();
            for (index, config) in settings.workload_sources.iter().enumerate() {
                self.sources.push(Provider::new(index, config, cx));
            }
        }
        self.map.clone_from(&settings.worker_map);
        self.visible = visible;
        for provider in &mut self.sources {
            if let Some(runner) = &provider.runner {
                runner.set_visible(visible);
            }
            if !visible {
                provider.queue.invalidate();
                provider.expiry = None;
            }
        }
        cx.notify();
    }
}

impl Provider {
    fn new(index: usize, config: &WorkloadSource, cx: &mut Context<QueueState>) -> Self {
        let mut provider = Self {
            config: config.clone(),
            queue: Queue::default(),
            runner: None,
            _reader: None,
            expiry: None,
        };
        let (tx, rx) = async_channel::bounded(1);
        let Ok(source) = Source::new(
            config.command.clone(),
            config.refresh_seconds,
            config.timeout_seconds,
        ) else {
            return provider;
        };
        let Ok(runner) = source.start_notifying(jobd::parse, move || {
            let _ = tx.try_send(());
        }) else {
            return provider;
        };
        let subscription = runner.subscribe();
        provider.runner = Some(runner);
        let refresh = Duration::from_secs(config.refresh_seconds.into());
        provider._reader = Some(cx.spawn(async move |this, cx| {
            while rx.recv().await.is_ok() {
                let Some(update) = subscription.latest() else {
                    continue;
                };
                if this
                    .update(cx, |state, cx| {
                        let source = &mut state.sources[index];
                        let now = Instant::now();
                        let deadline =
                            source
                                .queue
                                .install(update, refresh, now, SystemTime::now());
                        source.expiry = deadline.map(|at| {
                            let timer = cx
                                .background_executor()
                                .timer(at.saturating_duration_since(now));
                            cx.spawn(async move |this, cx| {
                                timer.await;
                                let _ = this.update(cx, |state, cx| {
                                    state.sources[index].queue.invalidate();
                                    cx.notify();
                                });
                            })
                        });
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
        provider
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{AppContext, TestAppContext};
    use std::time::UNIX_EPOCH;

    #[gpui_kit::test]
    fn visible_table_shares_one_provider_and_hiding_clears_workers(cx: &mut TestAppContext) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let reply = include_str!("../../tl-queue/tests/fixtures/jobd-snapshot-fixture.json")
            .replace("1797842000", &now.to_string());
        let settings = FleetSettings {
            workload_sources: vec![WorkloadSource {
                id: "office".into(),
                command: vec!["/usr/bin/printf".into(), "%s".into(), reply],
                refresh_seconds: 30,
                timeout_seconds: 2,
            }],
            worker_map: serde_json::from_str(
                r#"[{"source_id":"office","worker_id":"home","host_id":"local"}]"#,
            )
            .unwrap(),
            ..Default::default()
        };
        let entity = cx.new(|_| QueueState::default());
        let visible = |cx: &mut TestAppContext, show| {
            entity.update(cx, |state, cx| state.sync(&settings, show, cx));
        };
        visible(cx, false);
        visible(cx, true);
        visible(cx, true);
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if entity.read_with(cx, |state, _| {
                state.worker("local", Instant::now()).is_some()
            }) {
                break;
            }
            assert!(Instant::now() < end, "no queue response");
            std::thread::sleep(Duration::from_millis(5));
        }
        entity.read_with(cx, |state, _| {
            assert_eq!(state.queues().count(), 1);
            assert_eq!(state.worker("local", Instant::now()).unwrap().0.id, "home");
            assert!(state.worker("home", Instant::now()).is_none());
        });
        visible(cx, false);
        entity.read_with(cx, |state, _| {
            assert!(state.worker("local", Instant::now()).is_none());
            assert!(state.queues().next().unwrap().1.last_good().is_some());
        });
    }
}
