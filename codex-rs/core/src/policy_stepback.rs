//! Backs a turn up and samples again after the provider refuses a request under its
//! cybersecurity policy. The first retry drops only the refused output; each later one also drops
//! the previous completed step, including those of earlier turns, and sends the model in another
//! direction. What remains is an unchanged prefix, so the prompt cache still covers it. User
//! messages stay, and a retry never crosses a compaction. When every retry is refused, the removed
//! steps go back.
//! `CODEX_POLICY_STEPBACK_MAX` sets the retries per turn, and how many refused turns in a
//! row stop a goal (default 5, at most 10, 0 disables).

use std::collections::BTreeSet;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_history::ResponseItemEnvelope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use tokio::sync::Mutex;

use crate::context::ContentFilterGuidance;
use crate::context::ContextualUserFragment;
use crate::context_manager::is_model_generated_item;
use crate::session::CompactedHistoryInstallation;
use crate::session::session::Session;
use crate::session::step_context::StepContext;

/// What each retry tells the model. Later retries move further from the flagged work.
const DIRECTIONS: [&str; 5] = [
    "The provider flagged the previous attempt for possible cybersecurity risk, so its latest steps were removed from this conversation. Tool calls in them may already have run and sub-agents they started may still be running, so check the current state and list agents before repeating work. Continue the user's authorized task with a different approach and stay within its scope. If the task itself cannot be done within the provider's rules, say so plainly and stop. Do not reword or disguise a request to get past the check.",
    "Flagged again, so an earlier step was removed too. Leave that part of the task and work on a different part of it.",
    "Flagged again. Go back to the user's request, list what is still open, and pick an item unrelated to the last attempts.",
    "Flagged again. Take one small step that is clearly unrelated to the flagged work, such as a different source file or test.",
    "Flagged again. Stop the flagged work. Tell the user which part was flagged and what is unfinished, then continue only with unrelated work.",
];

#[derive(Default)]
struct Retries {
    count: AtomicU64,
    /// The history before the current run of refusals, and its last sequence.
    before: Mutex<Option<(Vec<ResponseItemEnvelope>, u64)>>,
}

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
    if limit == 0 {
        return false;
    }
    let retries = turn.extension_data.get_or_init(Retries::default);
    let retry = retries.count.load(Ordering::Relaxed) + 1;
    let mut before = retries.before.lock().await;
    loop {
        let snapshot = sess.clone_history().await;
        let items = snapshot.annotated_items();
        let progressed = before.as_ref().is_none_or(|(_, last)| {
            items.iter().any(|entry| {
                recorded_at(entry) > Some(*last)
                    && request_of(entry).is_some_and(|sequence| sequence < request_sequence)
            })
        });
        let Some(without_refused) = back_up(items, request_sequence, /*previous_step*/ false)
        else {
            return false;
        };
        if progressed {
            *before = Some((without_refused.clone(), snapshot.input_sequence()));
        }
        let kept = match retry {
            1 => Some(without_refused.clone()),
            _ if retry <= limit => back_up(items, request_sequence, /*previous_step*/ true),
            _ => None,
        };
        let give_up = kept.is_none();
        let kept = match (kept, before.as_ref()) {
            (Some(kept), _) => kept,
            (None, Some((original, last))) => restore(original, *last, without_refused),
            (None, None) => return false,
        };
        // Replacing fails when another writer appended meanwhile. Plan again to keep its item.
        if (!give_up && kept.len() == items.len())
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
            if give_up {
                sess.recompute_token_usage(turn).await;
                return false;
            }
            break;
        }
    }
    sess.recompute_token_usage(turn).await;
    retries.count.store(retry, Ordering::Relaxed);
    let guidance = ContentFilterGuidance {
        text: DIRECTIONS[(retry as usize).min(DIRECTIONS.len()) - 1].to_string(),
    };
    sess.record_conversation_items(
        turn,
        &step.settings.model_info,
        &[ContextualUserFragment::into(guidance)],
    )
    .await;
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

/// The last input of the request that produced a model item.
fn request_of(entry: &ResponseItemEnvelope) -> Option<u64> {
    is_model_generated_item(&entry.item)
        .then(|| entry.metadata.as_ref()?.sampled_through_sequence)
        .flatten()
}

fn recorded_at(entry: &ResponseItemEnvelope) -> Option<u64> {
    entry.metadata.as_ref()?.history_sequence
}

/// Undoes every step back, keeping what others added meanwhile but not the retry instructions.
fn restore(
    original: &[ResponseItemEnvelope],
    last: u64,
    without_refused: Vec<ResponseItemEnvelope>,
) -> Vec<ResponseItemEnvelope> {
    let added = without_refused.into_iter().filter(|entry| {
        let is_guidance = matches!(&entry.item, ResponseItem::Message { content, .. } if content
            .iter()
            .any(|part| matches!(part, ContentItem::InputText { text } if ContentFilterGuidance::matches_text(text))));
        recorded_at(entry) > Some(last) && !is_guidance
    });
    original.iter().cloned().chain(added).collect()
}

/// Returns the history to keep, or `None` when there is no earlier step to go back to.
fn back_up(
    items: &[ResponseItemEnvelope],
    request_sequence: u64,
    previous_step: bool,
) -> Option<Vec<ResponseItemEnvelope>> {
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
            .filter(|sequence| *sequence < request_sequence)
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
        request_of(entry).is_some_and(|sequence| sequence >= target)
            || (is_output && recorded_at(entry) > Some(target))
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
