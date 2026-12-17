//! Tracks the JIT's compile backlog, so the screens can say why the CPU runs high. A backlog is
//! shown only once it has lasted a moment, so a short burst after a patch change stays quiet, and
//! it stays shown until the queue has been nearly empty for a second, so it does not flicker.
use std::time::{Duration, Instant};

/// Pending jobs at or above which a backlog starts counting toward being shown.
const SHOW_PENDING: u64 = 32;
/// How long pending must stay at or above `SHOW_PENDING` before the backlog shows.
const SHOW_AFTER: Duration = Duration::from_millis(500);
/// Pending jobs below which a shown backlog starts counting toward hiding.
const HIDE_PENDING: u64 = 8;
/// How long pending must stay below `HIDE_PENDING` before the backlog hides.
const HIDE_AFTER: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
pub(crate) struct Backlog {
    /// While hidden: when pending first reached `SHOW_PENDING`, and the compiled count then.
    building: Option<(Instant, u64)>,
    /// While shown.
    shown: Option<Shown>,
}

/// A backlog on screen.
#[derive(Debug)]
struct Shown {
    /// The compiled count when the backlog began: the percentage counts only what came after.
    base: u64,
    /// When pending first dropped below `HIDE_PENDING`, if it is still below.
    quiet_since: Option<Instant>,
    /// The percentage last returned. It never goes down, so the figure does not jump back when
    /// the engine queues more work.
    percent: f32,
}

impl Backlog {
    /// Feed one sample; returns Some(percent 0..=100) while the backlog is shown, else None.
    #[allow(clippy::cast_precision_loss, reason = "job counts stay far below 2^24")]
    pub(crate) fn step(&mut self, pending: u64, compiled: u64, now: Instant) -> Option<f32> {
        if self.shown.is_none() {
            if pending < SHOW_PENDING {
                self.building = None;
                return None;
            }
            let (since, base) = *self.building.get_or_insert((now, compiled));
            if now.saturating_duration_since(since) < SHOW_AFTER {
                return None;
            }
            self.building = None;
            self.shown = Some(Shown {
                base,
                quiet_since: None,
                percent: 0.0,
            });
        }
        let shown = self.shown.as_mut()?;
        let done = compiled.saturating_sub(shown.base);
        let total = done + pending;
        let percent = if total == 0 {
            0.0
        } else {
            100.0 * done as f32 / total as f32
        };
        shown.percent = shown.percent.max(percent);
        if pending < HIDE_PENDING {
            let since = *shown.quiet_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= HIDE_AFTER {
                self.reset();
                return None;
            }
        } else {
            shown.quiet_since = None;
        }
        Some(shown.percent)
    }

    /// Forget everything (engine not ready, or replaced).
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    /// A backlog that has been shown since `t0`, with 1000 blocks compiled when it began.
    fn shown_since(t0: Instant) -> Backlog {
        let mut backlog = Backlog::default();
        assert_eq!(backlog.step(100, 1000, t0), None);
        assert!(backlog.step(100, 1000, at(t0, 500)).is_some());
        backlog
    }

    #[test]
    fn stays_hidden_below_the_threshold() {
        let t0 = Instant::now();
        let mut backlog = Backlog::default();
        for i in 0..=20 {
            assert_eq!(backlog.step(31, 0, at(t0, i * 100)), None);
        }
    }

    #[test]
    fn a_short_burst_never_shows() {
        let t0 = Instant::now();
        let mut backlog = Backlog::default();
        for i in 0..=4 {
            assert_eq!(backlog.step(100, 0, at(t0, i * 100)), None);
        }
        assert_eq!(backlog.step(0, 0, at(t0, 500)), None);
    }

    #[test]
    fn a_sustained_backlog_shows() {
        let t0 = Instant::now();
        let mut backlog = Backlog::default();
        assert_eq!(backlog.step(100, 1000, t0), None);
        assert!(backlog.step(100, 1000, at(t0, 500)).is_some());
    }

    #[test]
    fn percent_counts_compiled_since_the_backlog_began() {
        let t0 = Instant::now();
        let mut backlog = shown_since(t0);
        assert_eq!(backlog.step(100, 1100, at(t0, 600)), Some(50.0));
    }

    #[test]
    fn percent_never_goes_down() {
        let t0 = Instant::now();
        let mut backlog = shown_since(t0);
        assert_eq!(backlog.step(100, 1100, at(t0, 600)), Some(50.0));
        assert_eq!(backlog.step(300, 1100, at(t0, 700)), Some(50.0));
    }

    #[test]
    fn hides_after_a_quiet_second() {
        let t0 = Instant::now();
        let mut backlog = shown_since(t0);
        assert!(backlog.step(2, 1000, at(t0, 1000)).is_some());
        assert!(backlog.step(2, 1000, at(t0, 1500)).is_some());
        assert_eq!(backlog.step(2, 1000, at(t0, 2000)), None);
    }

    #[test]
    fn a_bounce_restarts_the_hide_timer() {
        let t0 = Instant::now();
        let mut backlog = shown_since(t0);
        let t = at(t0, 1000);
        assert!(backlog.step(2, 1000, t).is_some());
        assert!(backlog.step(20, 1000, at(t, 600)).is_some());
        assert!(backlog.step(2, 1000, at(t, 800)).is_some());
        assert!(backlog.step(2, 1000, at(t, 1200)).is_some());
        assert_eq!(backlog.step(2, 1000, at(t, 1800)), None);
    }
}
