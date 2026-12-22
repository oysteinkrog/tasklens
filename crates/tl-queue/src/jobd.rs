//! Schema 1. Only the fields below survive deserialization. In particular serde
//! skips reason_text without constructing a JSON value or exposing parse errors.
use crate::{Failure, Update};
use serde::Deserialize;
use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Deserialize, PartialEq)]
pub struct Snapshot {
    schema_version: u32,
    jobd_up: bool,
    pub observed_at: u64,
    pub queue: String,
    pub scope: String,
    pub workers_total: u64,
    pub waiting_total: u64,
    pub starting_total: u64,
    pub oldest_waiting_submitted: Option<u64>,
    pub cut: Cut,
    pub waiting: Vec<Waiting>,
    pub running: Vec<Attempt>,
    pub workers: Vec<Worker>,
}

#[derive(Deserialize, PartialEq)]
pub struct Cut {
    pub waiting: u64,
    pub running: u64,
}

#[derive(Deserialize, PartialEq)]
pub struct Waiting {
    pub id: String,
    pub name: String,
    pub project: Option<String>,
    pub prio: String,
    pub submitted: u64,
    pub mem_gib: f64,
    pub cores: f64,
    pub gpu: bool,
    pub vram_gib: Option<f64>,
    pub reason_code: String,
    pub reason_short: String,
    pub reason_at: Option<u64>,
}

impl Waiting {
    pub fn starting(&self) -> bool {
        self.reason_code == "fits"
    }
}

#[derive(Deserialize, PartialEq)]
pub struct Attempt {
    pub attempt: String,
    pub request: String,
    pub name: String,
    pub worker: String,
    pub unit: Option<String>,
    pub start: Option<u64>,
}

#[derive(Deserialize, PartialEq)]
pub struct Worker {
    pub id: String,
    pub state: String,
    pub routing: bool,
    pub held: bool,
    pub away_gated: bool,
    pub frozen: bool,
    pub eligible_since: Option<u64>,
    pub reason: String,
    pub status_at: Option<u64>,
}

pub fn parse(bytes: &[u8]) -> Result<Snapshot, Failure> {
    let mut snapshot: Snapshot =
        serde_json::from_slice(bytes).map_err(|_| Failure::InvalidOutput)?;
    let mut ids = HashSet::new();
    if snapshot.schema_version != 1
        || !snapshot.jobd_up
        || snapshot.workers.iter().any(|w| !ids.insert(&w.id))
    {
        return Err(Failure::InvalidOutput);
    }
    for job in &mut snapshot.waiting {
        // Also cover a provider that missed a path in a lock key like cargo:/home/...
        if job.reason_short.contains('/') {
            job.reason_short = job
                .reason_short
                .split_inclusive(char::is_whitespace)
                .map(|part| {
                    if part.contains('/') {
                        let prefix = part
                            .split_once(":/")
                            .map_or("", |(key, _)| &part[..=key.len()]);
                        format!("{prefix}<path>{}", &part[part.trim_end().len()..])
                    } else {
                        part.to_owned()
                    }
                })
                .collect();
        }
    }
    Ok(snapshot)
}

/// Translate jobd timestamps once. A wall clock adjustment cannot extend
/// the local deadline or change the length of a worker's eligibility period.
#[derive(Clone, Copy)]
pub struct Receipt {
    pub received: Instant,
    pub observed_at: u64,
    age_at_receipt: Duration,
}

impl Receipt {
    pub fn age(&self, now: Instant) -> Duration {
        self.age_at_receipt
            .saturating_add(now.saturating_duration_since(self.received))
    }

    /// Age of a submission, reason, worker status or eligibility at client time.
    pub fn age_of(&self, timestamp: u64, now: Instant) -> Option<Duration> {
        Some(self.age(now).saturating_add(Duration::from_secs(
            self.observed_at.checked_sub(timestamp)?,
        )))
    }
}

#[derive(Default)]
pub struct Queue {
    last_good: Option<Receipt>,
    current: Option<Arc<Update<Snapshot>>>,
    expires: Option<Instant>,
}

impl Queue {
    pub fn last_good(&self) -> Option<Receipt> {
        self.last_good
    }

    pub fn fresh(&self, now: Instant) -> Option<(&Snapshot, Receipt)> {
        if now >= self.expires? {
            return None;
        }
        Some((
            self.current.as_ref()?.result.as_ref().ok()?,
            self.last_good?,
        ))
    }

    pub fn invalidate(&mut self) {
        self.current = None;
        self.expires = None;
    }

    /// Returns the deadline for notifying subscribers even if polling stops.
    pub fn install(
        &mut self,
        update: Arc<Update<Snapshot>>,
        refresh: Duration,
        now: Instant,
        wall: SystemTime,
    ) -> Option<Instant> {
        self.invalidate();
        let snapshot = update.result.as_ref().ok()?;
        let observed_at = snapshot.observed_at;
        let elapsed = now.saturating_duration_since(update.received);
        let observed_age = wall
            .duration_since(UNIX_EPOCH)
            .ok()?
            .saturating_sub(Duration::from_secs(observed_at));
        let receipt = Receipt {
            received: update.received,
            observed_at,
            age_at_receipt: observed_age.saturating_sub(elapsed),
        };
        self.last_good = Some(receipt);
        let remaining = (refresh * 2).checked_sub(receipt.age(now))?;
        if remaining.is_zero() {
            return None;
        }
        self.expires = now.checked_add(remaining);
        self.current = Some(update);
        self.expires
    }
}

#[cfg(test)]
mod tests;
