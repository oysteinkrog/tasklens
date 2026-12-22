//! One shared background poller per local queue source (ADR-022 section 12).
mod command;
pub mod jobd;

use std::{
    path::Path,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    InvalidSource,
    Spawn,
    Io,
    Timeout,
    Overflow,
    Exit,
    Cancelled,
    InvalidOutput,
}

pub struct Source {
    argv: Vec<String>,
    refresh: Duration,
    timeout: Duration,
}

impl Source {
    pub fn new(
        argv: Vec<String>,
        refresh_seconds: u32,
        timeout_seconds: u32,
    ) -> Result<Self, Failure> {
        if !argv.first().is_some_and(|s| Path::new(s).is_absolute())
            || argv.iter().any(|s| s.contains('\0'))
            || refresh_seconds == 0
            || !(1..=2).contains(&timeout_seconds)
        {
            return Err(Failure::InvalidSource);
        }
        Ok(Self {
            argv,
            refresh: Duration::from_secs(refresh_seconds.into()),
            timeout: Duration::from_secs(timeout_seconds.into()),
        })
    }

    /// The adapter runs on the worker. A rejected response counts as a failure.
    /// The owner starts hidden and shares this runner across its consumers.
    pub fn start<T: Send + Sync + 'static>(
        self,
        parse: impl Fn(&[u8]) -> Result<T, Failure> + Send + 'static,
    ) -> std::io::Result<Runner<T>> {
        self.start_notifying(parse, || {})
    }

    /// Wake the owner after publishing a result. The wakeup must not block.
    pub fn start_notifying<T: Send + Sync + 'static>(
        self,
        parse: impl Fn(&[u8]) -> Result<T, Failure> + Send + 'static,
        wake: impl Fn() + Send + 'static,
    ) -> std::io::Result<Runner<T>> {
        let shared = Arc::new(Shared {
            changed: Condvar::new(),
            state: Mutex::new(State {
                visible: false,
                stopped: false,
                count: 0,
                generation: 0,
                latest: None,
            }),
        });
        let worker = shared.clone();
        thread::Builder::new()
            .name("queue-provider".into())
            .spawn(move || {
                worker.poll(self, parse, wake);
            })?;
        Ok(Runner(shared))
    }
}

pub struct Runner<T>(Arc<Shared<T>>);

#[must_use]
pub struct Subscription<T>(Arc<Shared<T>>);

pub struct Update<T> {
    pub received: Instant,
    pub result: Result<T, Failure>,
}

struct Shared<T> {
    changed: Condvar,
    state: Mutex<State<T>>,
}

struct State<T> {
    visible: bool,
    stopped: bool,
    count: usize,
    generation: u64,
    latest: Option<Arc<Update<T>>>,
}

impl<T> State<T> {
    fn active(&self) -> bool {
        self.visible && self.count > 0 && !self.stopped
    }
}

impl<T> Runner<T> {
    pub fn set_visible(&self, visible: bool) {
        self.0.change(|s| s.visible = visible);
    }

    pub fn subscribe(&self) -> Subscription<T> {
        self.0.change(|s| s.count += 1);
        Subscription(self.0.clone())
    }
}

impl<T> Drop for Runner<T> {
    fn drop(&mut self) {
        self.0.change(|s| s.stopped = true);
    }
}

impl<T> Subscription<T> {
    /// Returns only the newest response from the current visible interval.
    pub fn latest(&self) -> Option<Arc<Update<T>>> {
        self.0.state.lock().expect("queue state").latest.clone()
    }
}

impl<T> Drop for Subscription<T> {
    fn drop(&mut self) {
        self.0.change(|s| s.count -= 1);
    }
}

const BACKOFF_AFTER: u8 = 3;

fn delay(refresh: Duration, failures: &mut u8, success: bool) -> Duration {
    *failures = if success {
        0
    } else {
        failures.saturating_add(1)
    };
    if *failures >= BACKOFF_AFTER {
        refresh.max(Duration::from_secs(30))
    } else {
        refresh
    }
}

impl<T> Shared<T> {
    fn change(&self, update: impl FnOnce(&mut State<T>)) {
        let mut state = self.state.lock().expect("queue state");
        let active = state.active();
        update(&mut state);
        if active && !state.active() {
            state.generation = state.generation.wrapping_add(1);
            state.latest = None;
        }
        self.changed.notify_one();
    }

    fn poll(&self, source: Source, parse: impl Fn(&[u8]) -> Result<T, Failure>, wake: impl Fn()) {
        let mut failures = 0;
        let mut state = self.state.lock().expect("queue state");
        loop {
            state = self
                .changed
                .wait_while(state, |s| !s.active() && !s.stopped)
                .expect("queue state");
            if state.stopped {
                return;
            }
            let generation = state.generation;
            drop(state);
            let cancelled = || self.state.lock().expect("queue state").generation != generation;
            let response = command::run(&source, cancelled);
            let received = Instant::now();
            let result = response.and_then(|bytes| parse(&bytes));
            state = self.state.lock().expect("queue state");
            if state.generation != generation {
                continue;
            }
            let interval = delay(source.refresh, &mut failures, result.is_ok());
            state.latest = Some(Arc::new(Update { received, result }));
            drop(state);
            wake();
            state = self.state.lock().expect("queue state");
            // Keep the original retry deadline across visibility and subscription
            // changes. The next loop still requires an active subscriber.
            let backing_off = failures >= BACKOFF_AFTER;
            (state, _) = self
                .changed
                .wait_timeout_while(state, interval, |s| {
                    !s.stopped && (backing_off || s.generation == generation)
                })
                .expect("queue state");
        }
    }
}

#[cfg(test)]
mod tests;
