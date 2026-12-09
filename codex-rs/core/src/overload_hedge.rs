//! Adaptive parallel requests while the provider is rejecting requests as overloaded.
//!
//! Overload rejections are independent per request, so sending a few copies and keeping the
//! first one that starts producing output hides most of them. Nothing here runs until a
//! rejection is seen: each one adds a parallel copy, up to `CODEX_OVERLOAD_HEDGE_MAX` requests
//! (default 2, 1 disables), and every `CODEX_OVERLOAD_HEDGE_COOLDOWN` admitted requests
//! (default 20) removes one again. A losing copy is cancelled, but may still be billed.

use std::future::Future;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_protocol::error::Result;
use futures::StreamExt;
use futures::stream::FuturesUnordered;

use crate::client::OpenedModelResponse;

static EXTRA_COPIES: AtomicU64 = AtomicU64::new(0);
static ADMITTED_SINCE_REJECTION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// How many copies of the next request to send.
pub(crate) fn copies() -> u64 {
    let max = env_u64("CODEX_OVERLOAD_HEDGE_MAX", 2).max(1);
    (EXTRA_COPIES.load(Ordering::Relaxed) + 1).min(max)
}

pub(crate) fn on_rejected() {
    ADMITTED_SINCE_REJECTION.store(0, Ordering::Relaxed);
    EXTRA_COPIES.fetch_add(1, Ordering::Relaxed);
    // Never climb past the limit, so the cooldown starts from what is actually sent.
    EXTRA_COPIES.fetch_min(copies() - 1, Ordering::Relaxed);
}

fn on_admitted() {
    let cooldown = env_u64("CODEX_OVERLOAD_HEDGE_COOLDOWN", 20).max(1);
    if ADMITTED_SINCE_REJECTION.fetch_add(1, Ordering::Relaxed) + 1 >= cooldown {
        ADMITTED_SINCE_REJECTION.store(0, Ordering::Relaxed);
        let _ = EXTRA_COPIES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |extra| {
            extra.checked_sub(1)
        });
    }
}

/// Sends `copies` requests and returns the first that starts producing output, cancelling the
/// rest. When none does, returns the last failure for the ordinary retry handling.
pub(crate) async fn race<F, Fut>(copies: u64, open: F) -> Result<OpenedModelResponse>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<OpenedModelResponse>>,
{
    let mut pending: FuturesUnordered<_> = (0..copies)
        .map(|_| async { Ok(open().await?.settle().await) })
        .collect();
    let mut last = None;
    while let Some(outcome) = pending.next().await {
        match outcome {
            Ok((response, true)) => {
                on_admitted();
                return Ok(response);
            }
            Ok((response, false)) => last = Some(Ok(response)),
            Err(err) => last = Some(Err(err)),
        }
    }
    last.unwrap_or(Err(codex_protocol::error::CodexErr::TurnAborted))
}
