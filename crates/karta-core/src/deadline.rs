//! One time budget per request, shared by everything that serves it.
//!
//! The engine opens a budget with [`scope`]. A parser with several fallbacks
//! wraps each one in [`stage`], so a source that hangs uses up its own share
//! instead of the whole budget and the next source still gets a turn.

use std::time::Duration;

use tokio::time::Instant;

use crate::error::{ParserError, Result};

tokio::task_local! {
    static DEADLINE: Option<Instant>;
}

/// Longest a stage may take when the request itself has no time limit.
const UNLIMITED_STAGE_TIMEOUT: Duration = Duration::from_secs(20);

/// Run `work` within `limit`; `None` means no limit.
///
/// Expiry is reported as [`ParserError::Timeout`].
pub async fn scope<T>(limit: Option<Duration>, work: impl Future<Output = Result<T>>) -> Result<T> {
    let work = DEADLINE.scope(limit.map(|limit| Instant::now() + limit), work);
    match limit {
        Some(limit) => within(limit, work).await,
        None => work.await,
    }
}

/// Time left for the current request, or `None` when it has no limit.
pub fn remaining() -> Option<Duration> {
    DEADLINE
        .try_with(|deadline| *deadline)
        .ok()
        .flatten()
        .map(|deadline| deadline.saturating_duration_since(Instant::now()))
}

/// Run one of several fallbacks within its share of the time left.
///
/// `stages_left` counts this stage and the ones after it, so with 60 seconds
/// and three sources the calls are `stage(3, ..)`, `stage(2, ..)` and
/// `stage(1, ..)`. Time a stage does not use passes on to the next ones.
/// Stages can be nested: an inner one gets a share of the outer one's time.
pub async fn stage<T>(stages_left: u32, work: impl Future<Output = Result<T>>) -> Result<T> {
    let share = match remaining() {
        Some(remaining) => remaining / stages_left.max(1),
        None => UNLIMITED_STAGE_TIMEOUT,
    };
    scope(Some(share), work).await
}

async fn within<T>(limit: Duration, work: impl Future<Output = Result<T>>) -> Result<T> {
    match tokio::time::timeout(limit, work).await {
        Ok(result) => result,
        Err(_) => Err(ParserError::Timeout {
            seconds: limit.as_secs(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn hang() -> Result<()> {
        std::future::pending().await
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_stages_leave_time_for_the_last_one() {
        let start = Instant::now();
        let answer = scope(Some(Duration::from_secs(60)), async {
            assert!(stage(3, hang()).await.is_err());
            assert_eq!(start.elapsed().as_secs(), 20);
            assert!(stage(2, hang()).await.is_err());
            assert_eq!(start.elapsed().as_secs(), 40);
            stage(1, async { Ok("fallback") }).await
        })
        .await;
        assert_eq!(answer.unwrap(), "fallback");
    }

    #[tokio::test(start_paused = true)]
    async fn nested_stages_share_the_outer_one() {
        let start = Instant::now();
        let answer = scope(Some(Duration::from_secs(60)), async {
            stage(2, async {
                assert!(stage(2, hang()).await.is_err());
                assert_eq!(start.elapsed().as_secs(), 15);
                stage(1, async { Ok("inner fallback") }).await
            })
            .await
        })
        .await;
        assert_eq!(answer.unwrap(), "inner fallback");
    }

    #[tokio::test(start_paused = true)]
    async fn scope_enforces_its_limit_and_none_still_bounds_stages() {
        let error = scope(Some(Duration::from_secs(5)), hang())
            .await
            .unwrap_err();
        assert!(matches!(error, ParserError::Timeout { seconds: 5 }));

        let start = Instant::now();
        let result = scope(None, async {
            assert_eq!(remaining(), None);
            stage(2, hang()).await
        });
        assert!(result.await.is_err());
        assert_eq!(start.elapsed(), UNLIMITED_STAGE_TIMEOUT);
    }
}
