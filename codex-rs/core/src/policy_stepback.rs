//! Backs a turn up and samples again after the provider refuses a request under its
//! cybersecurity policy. The first retry drops only the refused output; each later one also drops
//! the previous completed step. What remains is an unchanged prefix, so the prompt cache still
//! covers it. User messages stay, and a retry never crosses a compaction or the turn's start.
//! `CODEX_POLICY_STEPBACK_MAX` sets the retries per turn, and how many refused turns in a
//! row stop a goal (default 5, at most 10, 0 disables).

use std::collections::BTreeSet;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_history::ResponseItemEnvelope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::ResponseItem;

use crate::context::ContentFilterGuidance;
use crate::context::ContextualUserFragment;
use crate::context_manager::is_model_generated_item;
use crate::session::CompactedHistoryInstallation;
use crate::session::session::Session;
use crate::session::step_context::StepContext;

const GUIDANCE: &str = "The provider flagged the previous attempt for possible cybersecurity risk, so its latest steps were removed from this conversation. Tool calls in them may already have run and sub-agents they started may still be running, so check the current state and list agents before repeating work. Continue the user's authorized task with a different approach and stay within its scope. If the task itself cannot be done within the provider's rules, say so plainly and stop. Do not reword or disguise a request to get past the check.";

#[derive(Default)]
struct Retries(AtomicU64);

pub fn policy_stepback_limit() -> u64 {
    std::env::var("CODEX_POLICY_STEPBACK_MAX")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(5)
        .min(10)
}

/// Returns whether the caller should sample again. `request_sequence` is the last history
/// sequence included in the refused request.
pub(crate) async fn recover(
    err: &CodexErr,
    sess: &Session,
    step: &StepContext,
    request_sequence: u64,
) -> bool {
    let CodexErrorDetails::CyberPolicy { message } = err.details() else {
        return false;
    };
    let turn = &step.turn;
    let limit = policy_stepback_limit();
    let retries = turn.extension_data.get_or_init(Retries::default);
    let retry = retries.0.load(Ordering::Relaxed) + 1;
    if retry > limit {
        return false;
    }
    loop {
        let snapshot = sess.clone_history().await;
        let items = snapshot.annotated_items();
        let turn_start = turn.history_sequence_at_start;
        let Some(kept) = back_up(items, turn_start, request_sequence, retry > 1) else {
            return false;
        };
        // Replacing fails when another writer appended meanwhile. Plan again to keep its item.
        if kept.len() == items.len()
            || sess
                .replace_compacted_history(
                    kept,
                    step.to_turn_context_item(),
                    snapshot.world_state_baseline().cloned().unwrap_or_default(),
                    BTreeSet::new(),
                    CompactedHistoryInstallation::PolicyStepback {
                        snapshot: &snapshot,
                    },
                )
                .await
        {
            break;
        }
    }
    sess.recompute_token_usage(turn).await;
    retries.0.store(retry, Ordering::Relaxed);
    if retry == 1 {
        let guidance = ContentFilterGuidance {
            text: GUIDANCE.to_string(),
        };
        sess.record_conversation_items(
            turn,
            &step.settings.model_info,
            &[ContextualUserFragment::into(guidance)],
        )
        .await;
    }
    sess.notify_stream_error(
        turn,
        format!("Request flagged; stepping back and retrying {retry}/{limit}"),
        CodexErr::new(CodexErrorDetails::CyberPolicy {
            message: message.clone(),
        }),
    )
    .await;
    true
}

/// Returns the history to keep, or `None` when this turn has no earlier step to go back to.
fn back_up(
    items: &[ResponseItemEnvelope],
    turn_start: u64,
    request_sequence: u64,
    previous_step: bool,
) -> Option<Vec<ResponseItemEnvelope>> {
    // Every model item records the last input of the request that produced it.
    let request_of = |entry: &ResponseItemEnvelope| {
        is_model_generated_item(&entry.item)
            .then(|| entry.metadata.as_ref()?.sampled_through_sequence)
            .flatten()
    };
    let target = if previous_step {
        items
            .iter()
            .rev()
            .take_while(|entry| {
                !matches!(
                    entry.item,
                    ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
                )
            })
            .filter_map(request_of)
            .filter(|sequence| (turn_start + 1..request_sequence).contains(sequence))
            .max()?
    } else {
        request_sequence
    };
    let removed = |entry: &ResponseItemEnvelope| {
        let is_output = matches!(
            entry.item,
            ResponseItem::FunctionCallOutput { .. }
                | ResponseItem::CustomToolCallOutput { .. }
                | ResponseItem::ToolSearchOutput { .. }
        );
        let recorded_at = entry.metadata.as_ref().and_then(|m| m.history_sequence);
        request_of(entry).is_some_and(|sequence| sequence >= target)
            || (is_output && recorded_at.is_some_and(|sequence| sequence > target))
    };
    Some(
        items
            .iter()
            .filter(|entry| !removed(entry))
            .cloned()
            .collect(),
    )
}

#[cfg(test)]
#[path = "policy_stepback_tests.rs"]
mod tests;
