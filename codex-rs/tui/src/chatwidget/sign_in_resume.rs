//! Continues a turn that stopped for its account once another account signs in.

use super::*;

#[derive(Debug, Default)]
pub(super) struct SignInResume {
    pub(super) turn_had_active_goal: bool,
    pub(super) stopped_thread: Option<ThreadId>,
}

impl ChatWidget {
    pub(super) fn wait_for_sign_in_after(&mut self, error: Option<&AppServerCodexErrorInfo>) {
        if matches!(
            error,
            Some(
                AppServerCodexErrorInfo::UsageLimitExceeded | AppServerCodexErrorInfo::Unauthorized
            )
        ) {
            self.sign_in_resume.stopped_thread = self.thread_id;
        }
    }

    pub(crate) fn resume_after_sign_in(&mut self) {
        let Some(thread_id) = self.sign_in_resume.stopped_thread.take() else {
            return;
        };
        if self.thread_id != Some(thread_id) {
            return;
        }
        if self.sign_in_resume.turn_had_active_goal {
            // Any other status means that the user changed the goal in the meantime.
            if matches!(
                self.current_goal_status_indicator,
                Some(GoalStatusIndicator::UsageLimited | GoalStatusIndicator::Blocked)
            ) {
                self.app_event_tx.send(AppEvent::SetThreadGoalStatus {
                    thread_id,
                    status: AppThreadGoalStatus::Active,
                });
            }
        } else if self.input_queue.has_queued_follow_up_messages() {
            self.maybe_send_next_queued_input();
        } else {
            self.submit_user_message("continue".into());
        }
    }
}
