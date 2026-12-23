//! Adaptive parallel requests while the provider is rejecting requests as overloaded.
//!
//! Overload rejections are independent per request, so sending a few copies and keeping the
//! first one that starts producing output hides most of them. Nothing here runs until a
//! rejection is seen. The first one raises the next requests to `CODEX_OVERLOAD_HEDGE_MIN` copies
//! (default 2), and each further round in which every copy is rejected adds one, up to
//! `CODEX_OVERLOAD_HEDGE_MAX` (default 5, 1 disables). Every `CODEX_OVERLOAD_HEDGE_COOLDOWN`
//! admitted requests in a row (default 20) undo one of those steps, the last of them back to a
//! single request. A losing copy is cancelled, but may still be billed.

use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use futures::StreamExt;
use futures::stream::FuturesUnordered;

/// 0 while the provider is healthy. Each rejected round adds one and each cooldown removes one.
#[derive(Default)]
struct Pressure {
    level: u64,
    admitted: u64,
}

static PRESSURE: Mutex<Pressure> = Mutex::new(Pressure {
    level: 0,
    admitted: 0,
});

impl Pressure {
    fn copies(&self, (min, max): (u64, u64)) -> u64 {
        match self.level {
            0 => 1,
            level => min.saturating_add(level - 1).min(max),
        }
    }

    fn rejected(&mut self, (min, max): (u64, u64)) {
        self.admitted = 0;
        self.level = self.level.saturating_add(1).min(max - min + 1);
    }

    fn accepted(&mut self, cooldown: u64) {
        self.admitted += 1;
        if self.admitted >= cooldown {
            self.admitted = 0;
            self.level = self.level.saturating_sub(1);
        }
    }
}

fn pressure() -> std::sync::MutexGuard<'static, Pressure> {
    PRESSURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// Track overload retries separately from network and transport failures.
/// Zero restores upstream behavior. By default the user can interrupt at any time.
pub(crate) fn next_retry(attempts: &mut u64) -> Option<(u64, Duration)> {
    let limit = env_u64("CODEX_OVERLOAD_RETRIES", u64::MAX);
    if *attempts >= limit {
        return None;
    }
    *attempts += 1;
    let delay = Duration::from_millis(env_u64("CODEX_OVERLOAD_RETRY_DELAY_MS", 500));
    Some((limit, delay))
}

fn limits() -> (u64, u64) {
    let max = env_u64("CODEX_OVERLOAD_HEDGE_MAX", 5).max(1);
    (env_u64("CODEX_OVERLOAD_HEDGE_MIN", 2).clamp(1, max), max)
}

/// How many copies of the next request to send.
pub(crate) fn copies() -> u64 {
    pressure().copies(limits())
}

pub(crate) fn on_rejected() {
    pressure().rejected(limits());
}

fn on_admitted() {
    let cooldown = env_u64("CODEX_OVERLOAD_HEDGE_COOLDOWN", 20).max(1);
    pressure().accepted(cooldown);
}

/// Sends `copies` requests and returns the first that starts producing output, cancelling the
/// rest. When none does, returns the last failure for the ordinary retry handling.
pub(crate) async fn race<F, Fut, T>(copies: u64, open: F) -> Option<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = (T, bool)>,
{
    let mut pending: FuturesUnordered<_> = (0..copies).map(|_| open()).collect();
    let mut last = None;
    while let Some((response, admitted)) = pending.next().await {
        if admitted {
            on_admitted();
            return Some(response);
        }
        last = Some(response);
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use tokio::sync::Barrier;

    #[test]
    fn capacity_escalates_once_per_round_and_steps_down_after_each_cooldown() {
        let mut pressure = Pressure::default();
        let limits = (2, 5);
        assert_eq!(pressure.copies(limits), 1);
        for expected in [2, 3, 4, 5, 5] {
            pressure.rejected(limits);
            assert_eq!(pressure.copies(limits), expected);
            pressure.accepted(20);
        }
        pressure.rejected(limits);
        for expected in [4, 3, 2, 1] {
            for _ in 0..19 {
                pressure.accepted(20);
            }
            assert_eq!(pressure.copies(limits), expected + 1);
            pressure.accepted(20);
            assert_eq!(pressure.copies(limits), expected);
        }
        pressure.rejected((1, 1));
        assert_eq!(pressure.copies((1, 1)), 1);
    }

    #[tokio::test]
    async fn parallel_round_ignores_early_failure_and_keeps_only_the_winners_state() {
        let started = Cell::new(0);
        let barrier = Barrier::new(3);
        let open = || async {
            let i = started.get();
            started.set(i + 1);
            barrier.wait().await;
            match i {
                0 => (("failed", "discard"), false),
                1 => {
                    tokio::task::yield_now().await;
                    (("output", "keep"), true)
                }
                _ => std::future::pending().await,
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(3), race(3, open)).await;
        assert_eq!(
            result.expect("concurrent requests"),
            Some(("output", "keep"))
        );
        assert_eq!(started.get(), 3);
        assert_eq!(race(2, || async { ("retry", false) }).await, Some("retry"));
    }
}
