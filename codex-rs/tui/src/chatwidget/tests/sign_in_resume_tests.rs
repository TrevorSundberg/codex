use super::*;
use pretty_assertions::assert_eq;

/// Stops a turn for `error`, signs in, and returns (goals resumed, "continue" messages sent).
async fn stop_and_sign_in(
    error: AppServerCodexErrorInfo,
    goal: Option<(AppThreadGoalStatus, AppThreadGoalStatus)>,
) -> (usize, usize) {
    let (mut chat, mut events, mut ops) = make_chatwidget_manual(Some("test-model-a")).await;
    chat.set_feature_enabled(Feature::Goals, /*enabled*/ true);
    set_chatgpt_auth(&mut chat);
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    let set_goal = |chat: &mut ChatWidget, status| {
        let goal = AppThreadGoal {
            thread_id: thread_id.to_string(),
            objective: "Finish the thing.".to_string(),
            status,
            token_budget: None,
            tokens_used: 0,
            time_used_seconds: 0,
            created_at: 0,
            updated_at: 0,
        };
        chat.on_thread_goal_updated(goal, /*turn_id*/ None);
    };
    if let Some((before, _)) = goal {
        set_goal(&mut chat, before);
    }
    handle_turn_started(&mut chat, "turn");
    chat.handle_server_notification(
        ServerNotification::Error(ErrorNotification {
            error: AppServerTurnError {
                misalignment: None,
                message: "stopped".to_string(),
                codex_error_info: Some(error),
                additional_details: None,
            },
            will_retry: false,
            thread_id: thread_id.to_string(),
            turn_id: "turn".to_string(),
        }),
        /*replay_kind*/ None,
    );
    if let Some((_, after)) = goal {
        set_goal(&mut chat, after);
    }
    for _ in 0..2 {
        chat.update_account_state(
            /*status_account_display*/ None, /*plan_type*/ None,
            /*has_chatgpt_account*/ true, /*has_codex_backend_auth*/ true,
        );
        chat.resume_after_sign_in();
    }
    let active = AppThreadGoalStatus::Active;
    let goals = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|event| matches!(event, AppEvent::SetThreadGoalStatus { status, .. } if *status == active))
        .count();
    let messages = std::iter::from_fn(|| ops.try_recv().ok())
        .filter(|op| matches!(op, Op::UserTurn { .. }))
        .count();
    (goals, messages)
}

#[tokio::test]
async fn a_new_account_continues_what_the_old_one_stopped() {
    use AppServerCodexErrorInfo::*;
    use AppThreadGoalStatus::*;
    for (error, goal, expected) in [
        (UsageLimitExceeded, None, (0, 1)),
        (Unauthorized, None, (0, 1)),
        (CyberPolicy, None, (0, 0)),
        (UsageLimitExceeded, Some((Active, UsageLimited)), (1, 0)),
        (Unauthorized, Some((Active, Blocked)), (1, 0)),
        // The user paused the goal after it stopped.
        (UsageLimitExceeded, Some((Active, Paused)), (0, 0)),
    ] {
        let label = format!("{error:?} {goal:?}");
        assert_eq!(stop_and_sign_in(error, goal).await, expected, "{label}");
    }
}
