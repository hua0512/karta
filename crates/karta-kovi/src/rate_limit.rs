use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::time::Instant;

const WINDOW: Duration = Duration::from_secs(60);

/// Users tracked before idle ones are dropped.
const PRUNE_AT: usize = 1024;

/// Limits how many links each user can have parsed per minute.
pub(crate) struct UserRateLimit {
    /// 0 = unlimited.
    per_minute: usize,
    recent: Mutex<HashMap<i64, VecDeque<Instant>>>,
}

impl UserRateLimit {
    pub(crate) fn new(per_minute: usize) -> Self {
        Self {
            per_minute,
            recent: Mutex::new(HashMap::new()),
        }
    }

    /// Count one link by `user`; `false` when they are over the limit.
    /// Refused links don't count, so the limit never locks anyone out.
    pub(crate) fn admit(&self, user: i64) -> bool {
        if self.per_minute == 0 {
            return true;
        }
        let now = Instant::now();
        let is_recent = |at: &Instant| now.duration_since(*at) < WINDOW;

        let mut recent = self.recent.lock();
        if recent.len() >= PRUNE_AT {
            recent.retain(|_, times| times.back().is_some_and(is_recent));
        }
        let times = recent.entry(user).or_default();
        while times.front().is_some_and(|at| !is_recent(at)) {
            times.pop_front();
        }
        if times.len() >= self.per_minute {
            return false;
        }
        times.push_back(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn each_user_has_a_sliding_minute() {
        let limit = UserRateLimit::new(2);
        assert!(limit.admit(1));
        tokio::time::advance(Duration::from_secs(40)).await;
        assert!(limit.admit(1));
        assert!(!limit.admit(1));
        assert!(limit.admit(2), "other users are unaffected");

        // The first link has left the window, the second has not.
        tokio::time::advance(Duration::from_secs(20)).await;
        assert!(limit.admit(1));
        assert!(!limit.admit(1));

        let unlimited = UserRateLimit::new(0);
        assert!((0..100).all(|_| unlimited.admit(1)));
    }
}
