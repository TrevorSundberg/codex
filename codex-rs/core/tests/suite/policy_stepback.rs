//! A cybersecurity policy refusal backs the turn up and samples again with guidance.

use anyhow::Result;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::EventMsg;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_response_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_failed;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use wiremock::ResponseTemplate;

const REFUSAL: &str = "This content was flagged for possible cybersecurity risk.";
const GUIDANCE: &str = "<content_filter_guidance>";

fn refused() -> ResponseTemplate {
    sse_response(sse_failed("refused", "cyber_policy", REFUSAL))
}

fn step(n: usize) -> ResponseTemplate {
    let arguments = json!({"plan": [{"step": format!("step {n}"), "status": "in_progress"}]});
    sse_response(sse(vec![
        ev_response_created(&format!("step-{n}")),
        ev_function_call(&format!("call-{n}"), "update_plan", &arguments.to_string()),
        ev_completed(&format!("step-{n}")),
    ]))
}

fn answer(id: &str) -> ResponseTemplate {
    sse_response(sse(vec![
        ev_response_created(id),
        ev_assistant_message(id, "done"),
        ev_completed(id),
    ]))
}

/// Runs one turn and returns its terminal errors and retry notices.
async fn run_turn(
    test: &TestCodex,
    prompt: &str,
) -> Result<(Vec<Option<CodexErrorInfo>>, Vec<String>)> {
    test.start_text_turn(prompt).await?;
    let (mut errors, mut notices) = (Vec::new(), Vec::new());
    wait_for_event(&test.codex, |event| {
        match event {
            EventMsg::Error(error) => errors.push(error.codex_error_info.clone()),
            EventMsg::StreamError(error) if error.message.starts_with("Request flagged") => {
                notices.push(error.message.clone());
            }
            _ => {}
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    Ok((errors, notices))
}

fn guidance(request: &ResponsesRequest) -> Vec<String> {
    let mut texts = request.message_input_texts("developer");
    texts.retain(|text| text.contains(GUIDANCE));
    texts
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusal_before_and_during_output_retries_without_the_partial_output() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let error = json!({"code": "cyber_policy", "message": REFUSAL, "type": "invalid_request"});
    let partial = sse_response(sse(vec![
        ev_response_created("partial"),
        ev_assistant_message("partial", "unfinished thought"),
        json!({"type": "response.failed", "response": {"error": error}}),
    ]));
    let mock = mount_response_sequence(
        &server,
        vec![
            ResponseTemplate::new(400).set_body_json(json!({"error": error})),
            answer("first"),
            partial,
            answer("second"),
        ],
    )
    .await;
    let test = test_codex().build_with_auto_env(&server).await?;

    for prompt in ["one", "two"] {
        let (errors, notices) = run_turn(&test, prompt).await?;
        assert_eq!(errors, []);
        assert_eq!(notices, ["Request flagged; stepping back and retrying 1/5"]);
    }
    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    for pair in requests.chunks(2) {
        let (before, after) = (pair[0].input(), pair[1].input());
        assert_eq!(after[..before.len()], before[..], "the prefix stays cached");
        assert_eq!(after.len(), before.len() + 1);
        assert!(!pair[1].body_contains_text("unfinished thought"));
    }
    assert_eq!(guidance(&requests[1]).len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_refusal_removes_the_last_step_and_survives_resume() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_response_sequence(
        &server,
        vec![
            step(1),
            step(2),
            refused(),
            refused(),
            answer("recovered"),
            answer("resumed"),
        ],
    )
    .await;
    let mut builder = test_codex();
    let test = builder.build(&server).await?;

    let (errors, notices) = run_turn(&test, "work").await?;
    assert_eq!(errors, []);
    assert_eq!(notices.len(), 2);
    let requests = mock.requests();
    let recovered = &requests[4];
    let prefix = requests[1].input();
    assert_eq!(recovered.input()[..prefix.len()], prefix[..]);
    assert_eq!(recovered.input().len(), prefix.len() + 2);
    assert!(recovered.has_function_call("call-1") && !recovered.has_function_call("call-2"));
    let directions = guidance(recovered);
    assert_eq!(directions.len(), 2);
    assert_ne!(directions[0], directions[1]);

    let resumed = builder.restart(&server, &test).await?;
    let (errors, _) = run_turn(&resumed, "continue").await?;
    assert_eq!(errors, []);
    let last = mock.last_request().expect("resumed request");
    assert!(last.has_function_call("call-1") && !last.has_function_call("call-2"));
    assert_eq!(guidance(&last), directions);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusals_go_back_into_earlier_turns() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut responses = vec![step(1), step(2), answer("first")];
    responses.extend([refused(), refused(), refused(), answer("recovered")]);
    let mock = mount_response_sequence(&server, responses).await;
    let test = test_codex().build_with_auto_env(&server).await?;

    run_turn(&test, "one").await?;
    let (errors, notices) = run_turn(&test, "two").await?;
    assert_eq!(errors, []);
    assert_eq!(notices.len(), 3);
    let last = mock.last_request().expect("last retry");
    assert!(last.has_function_call("call-1") && !last.has_function_call("call-2"));
    let prompts = last.message_input_texts("user");
    assert!(
        ["one", "two"]
            .iter()
            .all(|text| prompts.iter().any(|p| p == text))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusals_end_the_turn_at_the_limit_or_the_first_step() -> Result<()> {
    skip_if_no_network!(Ok(()));
    // Six steps leave the limit in charge. With none, only the partial-output retry applies.
    for (steps, retries) in [(6, 5), (0, 1)] {
        let server = start_mock_server().await;
        let mut responses: Vec<_> = (1..=steps).map(step).collect();
        responses.extend((0..=retries).map(|_| refused()));
        responses.push(answer("next"));
        let mock = mount_response_sequence(&server, responses).await;
        let test = test_codex().build_with_auto_env(&server).await?;

        let (errors, notices) = run_turn(&test, "work").await?;
        assert_eq!(errors, [Some(CodexErrorInfo::CyberPolicy)]);
        assert_eq!(notices.len(), retries);
        assert_eq!(mock.requests().len(), steps + 1 + retries);
        if steps > 0 {
            let last = mock.last_request().expect("last retry");
            let kept: Vec<_> = (1..=steps)
                .filter(|n| last.has_function_call(&format!("call-{n}")))
                .collect();
            assert_eq!(kept, [1, 2], "five retries go back four steps");
            let directions: std::collections::BTreeSet<_> = guidance(&last).into_iter().collect();
            assert_eq!(
                directions.len(),
                retries,
                "every retry gives a new direction"
            );
        }

        run_turn(&test, "next").await?;
        let next = mock.last_request().expect("next turn");
        assert!((1..=steps).all(|n| next.has_function_call(&format!("call-{n}"))));
        assert_eq!(guidance(&next), Vec::<String>::new());
    }
    Ok(())
}
