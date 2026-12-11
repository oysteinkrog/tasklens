//! When a real GPU fails and the renderer falls back to a software adapter (llvmpipe).
//!
//! On 2026-12-11 the NVIDIA device failed once at start ("Parent device is lost"), gpui took
//! llvmpipe, and the idle Overview cost about 7 CPU cores for 3 hours. Two rules follow:
//! at start the real GPU is tried a few times before software is used, and a renderer
//! that still ended up on software keeps trying the GPU on the schedule below. No wgpu
//! types here, so the rules have CPU tests.

use std::time::{Duration, Instant};

/// Rounds over the hardware adapters at start before a software adapter is used.
pub(crate) const STARTUP_ROUNDS: u32 = 3;

/// Pause between two start rounds.
pub(crate) const STARTUP_ROUND_DELAY: Duration = Duration::from_millis(400);

/// Wait before upgrade attempt `attempt` (0 is the first): 5 s, 15 s, 60 s, then every 5 min.
pub(crate) fn upgrade_delay(attempt: u32) -> Duration {
    match attempt {
        0 => Duration::from_secs(5),
        1 => Duration::from_secs(15),
        2 => Duration::from_secs(60),
        _ => Duration::from_secs(300),
    }
}

/// True when a software adapter was chosen only because a real GPU failed. A software
/// adapter the user asked for (`forced_software`, or no hardware adapter at all) is kept.
pub(crate) fn is_involuntary(
    chosen_is_software: bool,
    hardware_failed: bool,
    forced_software: bool,
) -> bool {
    chosen_is_software && hardware_failed && !forced_software
}

/// When the next attempt to move from software to the real GPU is due.
#[derive(Debug)]
pub(crate) struct UpgradeSchedule {
    next_try: Instant,
    attempts: u32,
}

impl UpgradeSchedule {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            next_try: now + upgrade_delay(0),
            attempts: 0,
        }
    }

    pub(crate) fn due(&self, now: Instant) -> bool {
        now >= self.next_try
    }

    /// Records a failed attempt and moves the next one out.
    pub(crate) fn failed(&mut self, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        self.next_try = now + upgrade_delay(self.attempts);
    }

    pub(crate) fn attempts(&self) -> u32 {
        self.attempts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_back_off_to_five_minutes() {
        let delays: Vec<u64> = (0..6).map(|a| upgrade_delay(a).as_secs()).collect();
        assert_eq!(delays, [5, 15, 60, 300, 300, 300]);
    }

    #[test]
    fn only_a_failed_gpu_counts_as_involuntary() {
        assert!(is_involuntary(true, true, false));
        // The user forced software rendering.
        assert!(!is_involuntary(true, true, true));
        // No real GPU failed: a machine with only llvmpipe.
        assert!(!is_involuntary(true, false, false));
        // A real GPU was chosen.
        assert!(!is_involuntary(false, true, false));
    }

    #[test]
    fn schedule_is_due_after_the_delay_and_backs_off() {
        let start = Instant::now();
        let mut s = UpgradeSchedule::new(start);
        assert!(!s.due(start));
        assert!(!s.due(start + Duration::from_secs(4)));
        let t1 = start + Duration::from_secs(5);
        assert!(s.due(t1));
        s.failed(t1);
        assert_eq!(s.attempts(), 1);
        assert!(!s.due(t1 + Duration::from_secs(14)));
        let t2 = t1 + Duration::from_secs(15);
        assert!(s.due(t2));
        s.failed(t2);
        s.failed(t2);
        s.failed(t2);
        assert!(!s.due(t2 + Duration::from_secs(299)));
        assert!(s.due(t2 + Duration::from_secs(300)));
    }
}
