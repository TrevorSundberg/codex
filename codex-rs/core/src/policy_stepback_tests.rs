use super::*;
use codex_history::CodexHarnessMetadata;
use pretty_assertions::assert_eq;
use serde_json::json;

fn entry(value: serde_json::Value, sequence: u64, sampled: u64) -> ResponseItemEnvelope {
    ResponseItemEnvelope {
        item: serde_json::from_value(value).expect("valid response item"),
        metadata: Some(CodexHarnessMetadata {
            history_sequence: Some(sequence),
            sampled_through_sequence: Some(sampled),
            ..Default::default()
        }),
    }
}

#[test]
fn keeps_user_messages_and_never_crosses_a_compaction() {
    let user = |sequence| {
        entry(
            json!({"type": "message", "role": "user", "content": []}),
            sequence,
            0,
        )
    };
    let call = |id: &str, sequence, sampled| {
        let call = json!({"type": "function_call", "name": "f", "arguments": "", "call_id": id});
        entry(call, sequence, sampled)
    };
    let output = |id: &str, sequence| {
        let output = json!({"type": "function_call_output", "call_id": id, "output": ""});
        entry(output, sequence, 0)
    };
    // An earlier turn ends at sequence 3. This one's steps end at 6 and, with a steer, at 9.
    let mut items = vec![user(1), call("old", 2, 1), output("old", 3), user(4)];
    items.extend([call("a", 5, 4), output("a", 6)]);
    items.extend([call("b", 7, 6), user(8), output("b", 9)]);
    let sequences = |kept: Option<Vec<ResponseItemEnvelope>>| {
        kept.map(|kept| {
            let sequence = |entry: &ResponseItemEnvelope| entry.metadata.as_ref()?.history_sequence;
            kept.iter().filter_map(sequence).collect::<Vec<_>>()
        })
    };

    assert_eq!(back_up(&items, 9, false), Some(items.clone()));
    let once = back_up(&items, 9, true).unwrap();
    assert_eq!(
        sequences(Some(once.clone())),
        Some(vec![1, 2, 3, 4, 5, 6, 8])
    );
    let twice = back_up(&once, 9, true).unwrap();
    assert_eq!(sequences(Some(twice.clone())), Some(vec![1, 2, 3, 4, 8]));
    let earlier_turn = back_up(&twice, 9, true).unwrap();
    assert_eq!(sequences(Some(earlier_turn.clone())), Some(vec![1, 4, 8]));
    assert_eq!(back_up(&earlier_turn, 9, true), None);

    items.push(entry(
        json!({"type": "compaction", "encrypted_content": ""}),
        10,
        9,
    ));
    assert_eq!(back_up(&items, 10, true), None);
}
