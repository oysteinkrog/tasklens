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
