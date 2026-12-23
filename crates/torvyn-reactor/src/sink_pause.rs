//! Sinks that asked to pause, and when each may next receive an element.
//!
//! A sink answers every push with `ready` or `pause`. `pause` means the sink
//! accepted the element but wants no more for now, and the contract gives it
//! no way to say when it is ready again other than answering a later push
//! `ready`. So the flow driver withholds elements from a paused sink for a
//! while — a backoff that doubles with each consecutive `pause` and is reset
//! by `ready` — and then offers it the next one.
//!
//! This module only keeps the time. The flow driver tells the scheduler which
//! sinks to pass over, ends their pauses when they are due, and, when nothing
//! else can run, sleeps until the first of them is.

use std::time::Duration;

use tokio::time::Instant;

use crate::config::SinkPauseConfig;

/// The longest a single pause may last, whatever the configuration says.
///
/// A sink left alone for longer than this is indistinguishable from one that
/// has stalled, and the bound keeps the arithmetic on `Instant` in range.
const LONGEST_PAUSE: Duration = Duration::from_secs(60 * 60);

/// When each paused sink may next receive an element.
///
/// Indexed by stage. Only sinks answer pushes, so only sinks are ever paused.
///
/// # Cost
/// Recording a `ready` answer is a comparison, and a store only when it ends
/// a run of pauses. Asking whether any pause is due is a check of an `Option`
/// while no sink is paused — the steady state of a flow whose sinks keep up.
#[derive(Debug)]
pub(crate) struct SinkPauses {
    /// For each stage, when its pause ends, while it is paused.
    resume_at: Vec<Option<Instant>>,
    /// For each stage, how long its next consecutive pause will last.
    next_wait: Vec<Duration>,
    /// The earliest of `resume_at`, or `None` if no sink is paused.
    earliest: Option<Instant>,
    /// The wait after a `pause` that follows a `ready`.
    initial: Duration,
    /// The longest wait.
    max: Duration,
}

impl SinkPauses {
    /// A flow of `stages` stages, with no sink paused.
    ///
    /// A `max_backoff` shorter than `initial_backoff` is treated as equal to
    /// it, and both are bounded by an hour.
    ///
    /// # COLD PATH — called once per flow.
    pub(crate) fn new(stages: usize, config: SinkPauseConfig) -> Self {
        let initial = config.initial_backoff.min(LONGEST_PAUSE);
        let max = config.max_backoff.clamp(initial, LONGEST_PAUSE);
        Self {
            resume_at: vec![None; stages],
            next_wait: vec![initial; stages],
            earliest: None,
            initial,
            max,
        }
    }

    /// The sink at `stage` answered `ready`, so its next pause starts over.
    ///
    /// # HOT PATH — called once per element a sink accepts.
    #[inline]
    pub(crate) fn ready(&mut self, stage: usize) {
        if self.next_wait[stage] != self.initial {
            self.next_wait[stage] = self.initial;
        }
    }

    /// The sink at `stage` answered `pause` at `now`. Returns how long it is
    /// to go without an element.
    ///
    /// # WARM PATH — called once per pause.
    pub(crate) fn pause(&mut self, stage: usize, now: Instant) -> Duration {
        let wait = self.next_wait[stage];
        self.next_wait[stage] = wait.saturating_mul(2).min(self.max);
        let until = now + wait;
        self.resume_at[stage] = Some(until);
        self.earliest = Some(self.earliest.map_or(until, |earliest| earliest.min(until)));
        wait
    }

    /// When the first paused sink's pause ends, if any sink is paused.
    ///
    /// # HOT PATH
    #[inline]
    pub(crate) fn earliest(&self) -> Option<Instant> {
        self.earliest
    }

    /// Whether the sink at `stage` is paused.
    #[cfg(test)]
    pub(crate) fn is_paused(&self, stage: usize) -> bool {
        self.resume_at[stage].is_some()
    }

    /// End every pause that is over by `now`, calling `resume` with the stage
    /// of each.
    ///
    /// # HOT PATH — a single comparison unless a pause is due.
    #[inline]
    pub(crate) fn resume_due(&mut self, now: Instant, resume: impl FnMut(usize)) {
        match self.earliest {
            Some(earliest) if earliest <= now => self.end_pauses(now, resume),
            _ => {}
        }
    }

    /// The slow half of [`Self::resume_due`]: end the pauses that are over,
    /// and find when the next of the others ends.
    ///
    /// # WARM PATH — called once per pause that ends.
    fn end_pauses(&mut self, now: Instant, mut resume: impl FnMut(usize)) {
        let mut earliest: Option<Instant> = None;
        for (stage, slot) in self.resume_at.iter_mut().enumerate() {
            match *slot {
                Some(until) if until <= now => {
                    *slot = None;
                    resume(stage);
                }
                Some(until) => {
                    earliest = Some(earliest.map_or(until, |e| e.min(until)));
                }
                None => {}
            }
        }
        self.earliest = earliest;
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn pauses(stages: usize, initial: Duration, max: Duration) -> SinkPauses {
        SinkPauses::new(
            stages,
            SinkPauseConfig {
                initial_backoff: initial,
                max_backoff: max,
            },
        )
    }

    /// Resume whatever is due at `now`, and return the stages resumed.
    fn resumed(p: &mut SinkPauses, now: Instant) -> Vec<usize> {
        let mut stages = Vec::new();
        p.resume_due(now, |stage| stages.push(stage));
        stages
    }

    #[test]
    fn nothing_is_paused_at_first() {
        let mut p = pauses(3, MS, 8 * MS);
        assert_eq!(p.earliest(), None);
        assert!((0..3).all(|stage| !p.is_paused(stage)));
        assert!(resumed(&mut p, Instant::now()).is_empty());
    }

    #[test]
    fn a_pause_lasts_the_initial_wait_and_then_ends() {
        let mut p = pauses(2, MS, 8 * MS);
        let now = Instant::now();

        assert_eq!(p.pause(1, now), MS);
        assert!(p.is_paused(1));
        assert_eq!(p.earliest(), Some(now + MS));

        // Not a moment early.
        assert!(resumed(&mut p, now + MS - Duration::from_nanos(1)).is_empty());
        assert!(p.is_paused(1));

        assert_eq!(resumed(&mut p, now + MS), vec![1]);
        assert!(!p.is_paused(1));
        assert_eq!(p.earliest(), None);
    }

    /// A sink that keeps asking to pause waits twice as long each time, up to
    /// the maximum, and starts over once it answers `ready`.
    #[test]
    fn consecutive_pauses_double_up_to_the_maximum_and_ready_resets_them() {
        let mut p = pauses(1, MS, 5 * MS);
        let mut now = Instant::now();
        let mut waits = Vec::new();
        for _ in 0..5 {
            let wait = p.pause(0, now);
            waits.push(wait);
            now += wait;
            assert_eq!(resumed(&mut p, now), vec![0]);
        }
        assert_eq!(waits, [MS, 2 * MS, 4 * MS, 5 * MS, 5 * MS]);

        p.ready(0);
        assert_eq!(p.pause(0, now), MS);
    }

    /// `ready` does not end a pause in progress: it describes the push it
    /// answered, which a paused sink cannot have received.
    #[test]
    fn ready_changes_the_next_wait_not_the_current_one() {
        let mut p = pauses(1, MS, 8 * MS);
        let now = Instant::now();
        p.pause(0, now);
        p.ready(0);
        assert!(p.is_paused(0));
        assert_eq!(p.earliest(), Some(now + MS));
    }

    #[test]
    fn each_sink_backs_off_on_its_own() {
        let mut p = pauses(3, MS, 8 * MS);
        let now = Instant::now();
        p.pause(0, now);
        p.pause(0, now + MS);
        assert_eq!(p.pause(2, now), MS, "another sink's pauses are not its own");
    }

    /// Only the pauses that are over end, and the earliest of the rest is
    /// what the driver sleeps until next.
    #[test]
    fn resuming_ends_only_the_pauses_that_are_over() {
        let mut p = pauses(4, MS, 8 * MS);
        let now = Instant::now();
        p.pause(3, now); // ends at now + 1 ms
        p.pause(1, now);
        p.pause(1, now + MS); // second pause: ends at now + 3 ms
        p.pause(2, now + MS); // ends at now + 2 ms
        assert_eq!(p.earliest(), Some(now + MS));

        assert_eq!(resumed(&mut p, now + MS), vec![3]);
        assert_eq!(p.earliest(), Some(now + 2 * MS));

        assert_eq!(resumed(&mut p, now + 10 * MS), vec![1, 2]);
        assert_eq!(p.earliest(), None);
    }

    #[test]
    fn a_maximum_below_the_initial_wait_is_the_initial_wait() {
        let mut p = pauses(1, 4 * MS, MS);
        let now = Instant::now();
        assert_eq!(p.pause(0, now), 4 * MS);
        assert_eq!(p.pause(0, now), 4 * MS);
    }

    #[test]
    fn no_pause_lasts_longer_than_an_hour() {
        let mut p = pauses(1, Duration::MAX, Duration::MAX);
        let now = Instant::now();
        assert_eq!(p.pause(0, now), LONGEST_PAUSE);
        assert_eq!(p.earliest(), Some(now + LONGEST_PAUSE));
    }
}
