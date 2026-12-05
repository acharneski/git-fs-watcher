use crate::git::ChangeBatch;
use crate::mirror::ChangeKind;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct BatchScheduler {
    debounce: Duration,
    max_wait: Duration,
    min_interval: Duration,
    pending: ChangeBatch,
    first_dirty_at: Option<Instant>,
    last_event_at: Option<Instant>,
    last_commit_at: Option<Instant>,
}

impl BatchScheduler {
    pub fn new(debounce: Duration, max_wait: Duration, min_interval: Duration) -> Self {
        Self {
            debounce,
            max_wait,
            min_interval,
            pending: ChangeBatch::default(),
            first_dirty_at: None,
            last_event_at: None,
            last_commit_at: None,
        }
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn record_change(&mut self, path: PathBuf, kind: ChangeKind, now: Instant) {
        match kind {
            ChangeKind::Added => {
                self.pending.deleted.remove(&path);
                self.pending.added.insert(path);
            }
            ChangeKind::Modified => {
                self.pending.deleted.remove(&path);
                if !self.pending.added.contains(&path) {
                    self.pending.modified.insert(path);
                }
            }
            ChangeKind::Deleted => {
                if self.pending.added.remove(&path) {
                    // Created and deleted within the same un-committed batch.
                } else {
                    self.pending.modified.remove(&path);
                    self.pending.deleted.insert(path);
                }
            }
        }

        if self.has_pending() {
            self.first_dirty_at.get_or_insert(now);
            self.last_event_at = Some(now);
        } else {
            self.first_dirty_at = None;
            self.last_event_at = None;
        }
    }

    pub fn mark_full_reconcile(&mut self, now: Instant) {
        self.pending.full_reconcile = true;
        self.first_dirty_at.get_or_insert(now);
        self.last_event_at = Some(now);
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if !self.has_pending() {
            return None;
        }
        let first = self.first_dirty_at?;
        let last = self.last_event_at?;

        let debounce_at = last + self.debounce;
        let mut deadline = if !self.max_wait.is_zero() {
            debounce_at.min(first + self.max_wait)
        } else {
            debounce_at
        };

        if let Some(prev_commit) = self.last_commit_at {
            let earliest = prev_commit + self.min_interval;
            if deadline < earliest {
                deadline = earliest;
            }
        }

        Some(deadline)
    }

    pub fn time_until_deadline(&self, now: Instant) -> Option<Duration> {
        self.next_deadline()
            .map(|d| d.saturating_duration_since(now))
    }

    pub fn is_due(&self, now: Instant) -> bool {
        self.next_deadline().is_some_and(|d| now >= d)
    }

    pub fn take_batch(&mut self, now: Instant) -> Option<ChangeBatch> {
        if !self.has_pending() {
            return None;
        }
        self.first_dirty_at = None;
        self.last_event_at = None;
        self.last_commit_at = Some(now);
        Some(std::mem::take(&mut self.pending))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debounce_coalesces_burst_and_max_wait_caps_delay() {
        let t0 = Instant::now();
        let mut sched = BatchScheduler::new(
            Duration::from_secs(5),
            Duration::from_secs(12),
            Duration::from_secs(1),
        );

        sched.record_change(PathBuf::from("a.txt"), ChangeKind::Added, t0);
        assert_eq!(sched.next_deadline(), Some(t0 + Duration::from_secs(5)));

        // Another event at t+4s pushes debounce to t+9s.
        sched.record_change(
            PathBuf::from("b.txt"),
            ChangeKind::Modified,
            t0 + Duration::from_secs(4),
        );
        assert_eq!(sched.next_deadline(), Some(t0 + Duration::from_secs(9)));

        // Sustained events at t+8s and t+10s are capped by max_wait = t0 + 12s.
        sched.record_change(
            PathBuf::from("c.txt"),
            ChangeKind::Modified,
            t0 + Duration::from_secs(8),
        );
        assert_eq!(sched.next_deadline(), Some(t0 + Duration::from_secs(12)));
        assert!(!sched.is_due(t0 + Duration::from_secs(11)));
        assert!(sched.is_due(t0 + Duration::from_secs(12)));

        let batch = sched.take_batch(t0 + Duration::from_secs(12)).unwrap();
        assert_eq!(batch.total_paths(), 3);
        assert!(!sched.has_pending());
    }

    #[test]
    fn create_then_delete_cancels_out() {
        let t0 = Instant::now();
        let mut sched = BatchScheduler::new(
            Duration::from_secs(2),
            Duration::from_secs(10),
            Duration::ZERO,
        );
        sched.record_change(PathBuf::from("tmp.txt"), ChangeKind::Added, t0);
        assert!(sched.has_pending());
        sched.record_change(
            PathBuf::from("tmp.txt"),
            ChangeKind::Deleted,
            t0 + Duration::from_millis(100),
        );
        assert!(!sched.has_pending());
        assert_eq!(sched.next_deadline(), None);
    }
}
