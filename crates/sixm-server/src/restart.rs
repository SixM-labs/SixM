//! Monotonic scheduling for graceful server restarts.

use std::time::{Duration, Instant};

const ANNOUNCEMENTS: [u64; 9] = [300, 60, 30, 10, 5, 4, 3, 2, 1];

/// A one-shot deadline. Recurring behavior is re-established from the
/// configured convar when the next server session starts.
#[derive(Debug, Default)]
pub(crate) struct RestartScheduler {
    deadline: Option<Instant>,
    previous_seconds: u64,
    override_schedule: bool,
}

impl RestartScheduler {
    pub(crate) fn set_interval(&mut self, interval: Duration, now: Instant) {
        self.override_schedule = false;
        self.schedule(interval, now);
    }

    pub(crate) fn schedule_override(&mut self, seconds: u64, now: Instant) {
        self.override_schedule = true;
        self.schedule(Duration::from_secs(seconds), now);
    }

    pub(crate) fn cancel(&mut self) {
        self.deadline = None;
        self.previous_seconds = 0;
        self.override_schedule = false;
    }

    fn schedule(&mut self, duration: Duration, now: Instant) {
        self.deadline = (duration > Duration::ZERO).then(|| now + duration);
        self.previous_seconds = duration.as_secs().saturating_add(1);
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub(crate) fn is_override(&self) -> bool {
        self.override_schedule
    }

    /// Returns one announcement when a threshold was crossed. On a delayed
    /// tick it emits the actual rounded-up remaining time once.
    pub(crate) fn tick(&mut self, now: Instant) -> Tick {
        let Some(deadline) = self.deadline else {
            return Tick::None;
        };
        if now >= deadline {
            self.cancel();
            return Tick::Restart;
        }
        let remaining = deadline.duration_since(now);
        let remaining_secs = remaining
            .as_secs()
            .saturating_add(u64::from(remaining.subsec_nanos() > 0));
        let previous_secs = std::mem::replace(&mut self.previous_seconds, remaining_secs);
        if ANNOUNCEMENTS
            .iter()
            .any(|threshold| remaining_secs <= *threshold && previous_secs > *threshold)
        {
            Tick::Announce(remaining_secs)
        } else {
            Tick::None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tick {
    None,
    Announce(u64),
    Restart,
}

#[cfg(test)]
mod tests {
    use super::{RestartScheduler, Tick};
    use std::time::{Duration, Instant};

    #[test]
    fn override_and_countdown_skip_intermediate_messages() {
        let start = Instant::now();
        let mut scheduler = RestartScheduler::default();
        scheduler.set_interval(Duration::from_secs(600), start);
        scheduler.schedule_override(70, start);
        assert!(scheduler.is_override());
        assert_eq!(scheduler.deadline(), Some(start + Duration::from_secs(70)));
        assert_eq!(
            scheduler.tick(start + Duration::from_secs(45)),
            Tick::Announce(25)
        );
        assert_eq!(
            scheduler.tick(start + Duration::from_secs(70)),
            Tick::Restart
        );
        assert_eq!(scheduler.deadline(), None);
    }

    #[test]
    fn cancel_and_config_interval_schedule() {
        let start = Instant::now();
        let mut scheduler = RestartScheduler::default();
        scheduler.set_interval(Duration::from_secs(120), start);
        assert_eq!(scheduler.deadline(), Some(start + Duration::from_secs(120)));
        scheduler.cancel();
        assert_eq!(scheduler.deadline(), None);
        assert_eq!(scheduler.tick(start + Duration::from_secs(121)), Tick::None);
    }

    #[test]
    fn threshold_is_announced_on_first_tick_even_when_exact() {
        let start = Instant::now();
        let mut scheduler = RestartScheduler::default();
        scheduler.set_interval(Duration::from_secs(60), start);
        assert_eq!(scheduler.tick(start), Tick::Announce(60));
    }
}
