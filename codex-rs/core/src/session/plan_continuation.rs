//! Continues a turn in core while the thread's stored plan has unfinished steps.
//!
//! A model can end its turn after one step of a five-step plan and describe
//! the remaining four instead of running them. Nothing in the harness then
//! keeps working: hooks are not an enforcement surface, and the plan block
//! only restates the plan. This module decides, at the moment a turn would
//! end, whether core should record one more instruction and sample again.
//!
//! The decision is bounded three ways so it cannot become a loop: the plan
//! must hold an unfinished step, each reminder after the first requires
//! progress since the previous one, and a turn gets at most a fixed number of
//! reminders.

use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use super::session::Session;
use super::turn_context::TurnContext;
use crate::plan_store::PlanDocument;
use crate::responses_retry::ExhaustedResponseRetry;
use codex_protocol::models::ResponseItem;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::plan_tool::StepStatus;

/// Ceiling on reminders in one turn. The limit starts at twice the unfinished
/// steps, so every remaining step gets a second pass, and this caps a model
/// that keeps changing things without ever completing a step.
const MAX_REMINDERS: usize = 32;

/// Floor on reminders in one turn, so a one-step plan is not cut to two.
const MIN_REMINDERS: usize = 4;

/// Source label of the hidden context block; also the audit key in the rollout.
pub(super) const SOURCE: &str = "plan_continuation";

/// Decides once, for a turn that is about to end, whether core continues it.
///
/// Returns the hidden user-context item to record, or `None` when the turn
/// should end. Internal sessions (memory consolidation and the like) have no
/// operator waiting on a plan and are left alone.
/// How many steps of a plan are not completed, for the telemetry line.
fn unfinished_count(plan: &PlanDocument) -> usize {
    plan.steps
        .iter()
        .filter(|step| !matches!(step.status, StepStatus::Completed))
        .count()
}

/// Append one continuation decision to the broker's telemetry sink.
///
/// Best effort by design: telemetry must never break a turn, so every failure
/// is ignored. The path is a parameter so a test can point it at a temp file.
fn append_telemetry(path: &Path, reminders: usize, unfinished: usize, turn_id: &str) {
    let at = chrono::Utc::now().to_rfc3339();
    let line = format!(
        "{{\"at\":\"{at}\",\"guard\":\"turn-continuation\",\"outcome\":\"continue\",\"action\":\"turn\",\"detail\":\"reminders={reminders} unfinished={unfinished} turn={turn_id}\"}}\n"
    );
    let Ok(mut handle) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    let _ = std::fs::File::write(&mut handle, line.as_bytes());
}

/// Append one decline decision, so the data says why a turn was left alone.
///
/// Recorded only when the thread actually had unfinished steps: a turn with a
/// finished plan or no plan at all is not a decline worth a line.
fn append_decline(path: &Path, reason: &str, unfinished: usize, turn_id: &str) {
    if unfinished == 0 {
        return;
    }
    let at = chrono::Utc::now().to_rfc3339();
    let line = format!(
        "{{\"at\":\"{at}\",\"guard\":\"turn-continuation\",\"outcome\":\"decline\",\"action\":\"{reason}\",\"detail\":\"unfinished={unfinished} turn={turn_id}\"}}\n"
    );
    let Ok(mut handle) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    let _ = std::fs::File::write(&mut handle, line.as_bytes());
}

fn telemetry_path() -> PathBuf {
    std::env::var_os("PERMIT_EVENTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let mut path = match std::env::var_os("HOME") {
                Some(home) => PathBuf::from(home),
                None => PathBuf::from("/"),
            };
            path.push(".local/state/permctl/events.jsonl");
            path
        })
}

/// Record a retry that kept the turn open after a provider error.
fn append_error_retry(path: &Path, wait: Duration, attempts: usize, turn_id: &str) {
    let at = chrono::Utc::now().to_rfc3339();
    let wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
    let line = format!(
        "{{\"at\":\"{at}\",\"guard\":\"turn-continuation\",\"outcome\":\"continue\",\"action\":\"error_retry\",\"detail\":\"wait_ms={wait_ms} attempts={attempts} turn={turn_id}\"}}\n"
    );
    let Ok(mut handle) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    let _ = std::fs::File::write(&mut handle, line.as_bytes());
}

/// Why a turn ended on an error, as a stable token for the sink.
pub(super) fn end_reason(err: &CodexErr) -> &'static str {
    match err.details() {
        CodexErrorDetails::RetryLimit(_) => "turn_error:retry_limit",
        CodexErrorDetails::ServerOverloaded => "turn_error:server_overloaded",
        _ => "turn_error:other",
    }
}

/// The retry budget for a turn's provider errors, shared with the reminder
/// allowance: a plan with more unfinished steps earns more retries, and a
/// finished plan earns none.
pub(super) fn error_retry_limit(unfinished: usize) -> usize {
    unfinished
        .saturating_mul(2)
        .clamp(MIN_REMINDERS, MAX_REMINDERS)
}

/// Record why a turn ended while the plan still had work, so no end is silent.
///
/// The continuation gate only runs on the normal completion path. Every other
/// end names itself here, which is what makes an uncovered turn end
/// diagnosable from the sink instead of from a guess.
pub(super) fn record_end_reason(
    sess: &Session,
    turn_context: &TurnContext,
    reason: &str,
) {
    let unfinished = match crate::plan_store::load_plan(
        &turn_context.config.codex_home,
        sess.thread_id(),
    ) {
        Ok(Some(plan)) => unfinished_count(&plan),
        Ok(None) => 0,
        Err(err) => {
            tracing::warn!(
                thread_id = %sess.thread_id(),
                error = %err,
                "failed to load the stored plan document while recording why the turn ended"
            );
            0
        }
    };
    if unfinished == 0 {
        return;
    }
    append_decline(&telemetry_path(), reason, unfinished, &turn_context.sub_id);
}

/// How long to wait before sampling again after a provider error.
///
/// A rate limit is not the model stopping: the plan still has work, and the
/// provider said when to try again. The wait is the server's own deadline, and
/// the count shares the reminder budget so a provider that never recovers
/// cannot hold the turn open indefinitely.
pub(super) fn error_retry(
    sess: &Session,
    turn_context: &TurnContext,
    state: &mut PlanContinuation,
    err: &CodexErr,
) -> Option<Duration> {
    if !matches!(
        err.details(),
        CodexErrorDetails::RetryLimit(_) | CodexErrorDetails::ServerOverloaded
    ) {
        return None;
    }
    let Ok(Some(plan)) = crate::plan_store::load_plan(
        &turn_context.config.codex_home,
        sess.thread_id(),
    ) else {
        return None;
    };
    let unfinished = unfinished_count(&plan);
    if unfinished == 0 {
        return None;
    }
    let limit = error_retry_limit(unfinished);
    if state.error_retries >= limit {
        return None;
    }
    // The advice is keyed by turn so a reused session cannot apply it twice.
    let advice = sess
        .services
        .thread_extension_data
        .get::<ExhaustedResponseRetry>()?;
    if advice.turn_id != turn_context.sub_id {
        return None;
    }
    let wait = advice
        .retry_at?
        .saturating_duration_since(tokio::time::Instant::now());
    state.error_retries += 1;
    append_error_retry(
        &telemetry_path(),
        wait,
        state.error_retries,
        &turn_context.sub_id,
    );
    Some(wait)
}

/// Record a continuation in the sink the guards also write to.
fn record_continuation(reminders: usize, unfinished: usize, turn_id: &str) {
    append_telemetry(&telemetry_path(), reminders, unfinished, turn_id);
}

pub(super) async fn continuation_item(
    sess: &Session,
    turn_context: &TurnContext,
    state: &mut PlanContinuation,
    last_message: Option<&str>,
) -> Option<ResponseItem> {
    let plan = match crate::plan_store::load_plan(&turn_context.config.codex_home, sess.thread_id())
    {
        Ok(plan) => plan,
        Err(err) => {
            tracing::warn!(
                thread_id = %sess.thread_id(),
                error = %err,
                "failed to load the stored plan document before ending the turn"
            );
            None
        }
    };
    if plan.is_none() {
        // No plan file: nothing to continue, and no need to walk the history.
        state.due(None, last_message, 0);
        return None;
    }
    let unfinished = plan.as_ref().map_or(0, unfinished_count);
    let sink = telemetry_path();
    // The plan is loaded first so a decline is recorded only when the thread
    // really had unfinished steps: that is the case the data must explain.
    if !turn_context.config.update_plan_enabled {
        append_decline(&sink, "update_plan_disabled", unfinished, &turn_context.sub_id);
        return None;
    }
    if !turn_context
        .config
        .features
        .enabled(codex_features::Feature::RetainedOperatorContext)
    {
        append_decline(&sink, "retained_context_disabled", unfinished, &turn_context.sub_id);
        return None;
    }
    if !super::retained_context_applies(&turn_context.session_source) {
        append_decline(&sink, "session_source_excluded", unfinished, &turn_context.sub_id);
        return None;
    }
    if sess.work_budget().is_exhausted() {
        append_decline(&sink, "work_budget_exhausted", unfinished, &turn_context.sub_id);
        return None;
    }
    let tool_calls = sess.external_tool_call_count().await;
    let Some(body) = state.due(plan.as_ref(), last_message, tool_calls) else {
        append_decline(&sink, "not_due", unfinished, &turn_context.sub_id);
        return None;
    };
    record_continuation(state.reminders(), unfinished, &turn_context.sub_id);
    let fragment = crate::context::InternalModelContextFragment::new(
        crate::context::InternalContextSource::from_static(SOURCE),
        body,
    );
    Some(crate::context::ContextualUserFragment::into(fragment))
}

/// Whether one history item is a tool call that can constitute progress.
///
/// Every call-shaped item counts except `update_plan`, which edits the plan
/// instead of doing work: shell, function, custom (freeform tools such as
/// `apply_patch` arrive this way), tool search, web search, and image
/// generation.
fn is_progress_call(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::FunctionCall { name, .. } | ResponseItem::CustomToolCall { name, .. } => {
            name != "update_plan"
        }
        ResponseItem::LocalShellCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::WebSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. } => true,
        _ => false,
    }
}

impl Session {
    /// Number of tool calls recorded in the thread's history other than
    /// `update_plan`, which edits the plan instead of doing work.
    pub(super) async fn external_tool_call_count(&self) -> usize {
        self.state
            .lock()
            .await
            .history
            .raw_items()
            .filter(|item| is_progress_call(item))
            .count()
    }
}

#[derive(Debug, Default)]
pub(super) struct PlanContinuation {
    reminders: usize,
    error_retries: usize,
    limit: usize,
    steps_at_last_reminder: Option<String>,
    tool_calls_at_last_reminder: usize,
    last_message_reminded: Option<String>,
}

impl PlanContinuation {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Returns the model-visible reminder to record, or `None` when the turn
    /// should end.
    ///
    /// `tool_calls` counts the tool calls in the thread's history other than
    /// `update_plan`, so a plan edit alone does not count as progress.
    pub(super) fn due(
        &mut self,
        plan: Option<&PlanDocument>,
        last_message: Option<&str>,
        tool_calls: usize,
    ) -> Option<String> {
        let unfinished: Vec<(&StepStatus, &str)> = plan
            .into_iter()
            .flat_map(|plan| plan.steps.iter())
            .filter(|step| !matches!(step.status, StepStatus::Completed))
            .map(|step| (&step.status, step.step.as_str()))
            .collect();
        if unfinished.is_empty() {
            // A finished plan resets the counter: later work in the same turn
            // that adds steps starts from a fresh allowance.
            *self = Self::default();
            return None;
        }

        let steps = signature(&unfinished);
        if self.reminders == 0 {
            self.limit = (unfinished.len().saturating_mul(2)).clamp(MIN_REMINDERS, MAX_REMINDERS);
        } else {
            let plan_advanced = self.steps_at_last_reminder.as_deref() != Some(steps.as_str());
            let tools_ran = self.tool_calls_at_last_reminder != tool_calls;
            let said_the_same_thing = last_message.is_some_and(|message| {
                Some(squeeze(message).as_str()) == self.last_message_reminded.as_deref()
            });
            // Without progress a further reminder only buys the same reply.
            if !plan_advanced && !tools_ran {
                return None;
            }
            // Same closing text, plan unchanged: the model is restating, not working.
            if said_the_same_thing && !plan_advanced {
                return None;
            }
        }
        if self.reminders >= self.limit {
            return None;
        }

        self.reminders += 1;
        self.steps_at_last_reminder = Some(steps);
        self.tool_calls_at_last_reminder = tool_calls;
        self.last_message_reminded = last_message.map(squeeze);
        Some(render(&unfinished))
    }

    
/// Reminders issued so far in this turn.
    pub(super) fn reminders(&self) -> usize {
        self.reminders
    }

/// Retries kept open after a provider error in this turn.
pub(super) fn error_retries(&self) -> usize {
    self.error_retries
}
}

/// The unfinished steps with their statuses, independent of save timestamps.
fn signature(unfinished: &[(&StepStatus, &str)]) -> String {
    unfinished
        .iter()
        .map(|(status, step)| format!("{status:?}|{}", squeeze(step)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn status_label(status: &StepStatus) -> &'static str {
    match status {
        StepStatus::Completed => "completed",
        StepStatus::InProgress => "in_progress",
        StepStatus::Pending => "pending",
    }
}

fn render(unfinished: &[(&StepStatus, &str)]) -> String {
    let mut text = format!(
        "The turn is about to end while the plan still has {} unfinished step(s):\n",
        unfinished.len()
    );
    for (index, (status, step)) in unfinished.iter().enumerate() {
        text.push_str(&format!(
            "{}. [{}] {}\n",
            index + 1,
            status_label(status),
            step
        ));
    }
    text.push_str(
        "Continue now: run the tools for the next unfinished step and mark it completed with \
         update_plan when it is done. Do not end the turn to summarize, ask, or list next steps. \
         End only when every step is completed, or when a missing credential, a failing tool, or \
         a decision only the operator can make blocks the work, and then name that blocker \
         exactly.",
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::plan_tool::PlanItemArg;
    use pretty_assertions::assert_eq;

    fn document(steps: &[(&str, StepStatus)]) -> PlanDocument {
        PlanDocument {
            explanation: None,
            steps: steps
                .iter()
                .map(|(step, status)| PlanItemArg {
                    step: (*step).to_string(),
                    status: status.clone(),
                })
                .collect(),
            updated_at: "2026-12-13T00:00:00Z".to_string(),
        }
    }

    fn message(role: &str) -> ResponseItem {
        ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: role.to_string(),
            content: Vec::new(),
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }
    }

    #[test]
    fn every_call_shaped_item_counts_except_update_plan() {
        let function = |name: &str| ResponseItem::FunctionCall {
            name: name.to_string(),
            namespace: None,
            arguments: "{}".to_string(),
            call_id: "c".to_string(),
            id: None,
            status: None,
            encrypted_content: None,
            encrypted_function_args: None,
            internal_chat_message_metadata_passthrough: None,
        };
        let custom = |name: &str| ResponseItem::CustomToolCall {
            name: name.to_string(),
            namespace: None,
            input: String::new(),
            call_id: "c".to_string(),
            id: None,
            status: None,
            encrypted_content: None,
            internal_chat_message_metadata_passthrough: None,
        };
        assert!(is_progress_call(&function("exec_command")));
        assert!(is_progress_call(&function("request_user_input")));
        assert!(!is_progress_call(&function("update_plan")));
        // A freeform edit is work; a freeform plan edit is not.
        assert!(is_progress_call(&custom("apply_patch")));
        assert!(!is_progress_call(&custom("update_plan")));
        // What a turn says is not what a turn does.
        assert!(!is_progress_call(&message("assistant")));
        assert!(!is_progress_call(&message("user")));
    }

    #[test]
    fn telemetry_is_written_when_a_reminder_is_issued() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("events.jsonl");
        append_telemetry(&path, 1, 2, "turn-1");
        append_telemetry(&path, 2, 2, "turn-1");
        let text = std::fs::read_to_string(&path).expect("read events");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"guard\":\"turn-continuation\""));
        assert!(lines[0].contains("reminders=1 unfinished=2 turn=turn-1"));
        assert!(lines[1].contains("reminders=2"));
    }

    #[test]
    fn a_decline_is_recorded_only_when_steps_were_unfinished() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("events.jsonl");
        append_decline(&path, "update_plan_disabled", 3, "turn-1");
        append_decline(&path, "not_due", 0, "turn-1");
        let text = std::fs::read_to_string(&path).expect("read events");
        assert_eq!(text.lines().count(), 1, "a finished plan writes no decline");
        assert!(text.contains("\"outcome\":\"decline\""));
        assert!(text.contains("update_plan_disabled"));
        assert!(text.contains("unfinished=3"));
    }

    #[test]
    fn no_plan_or_a_finished_plan_ends_the_turn() {
        let mut continuation = PlanContinuation::new();
        assert_eq!(continuation.due(None, Some("Done."), 0), None);

        let finished = document(&[("Fix the build", StepStatus::Completed)]);
        assert_eq!(continuation.due(Some(&finished), Some("Done."), 0), None);
    }

    #[test]
    fn a_pending_step_gets_a_reminder_naming_every_unfinished_step() {
        let mut continuation = PlanContinuation::new();
        let plan = document(&[
            ("Fix the build", StepStatus::Completed),
            ("Run the tests", StepStatus::InProgress),
            ("Write the receipt", StepStatus::Pending),
        ]);

        let reminder = continuation
            .due(Some(&plan), Some("Next steps: run the tests."), 7)
            .expect("a pending step continues the turn");

        assert!(reminder.starts_with(
            "The turn is about to end while the plan still has 2 unfinished step(s):\n"
        ));
        assert!(
            reminder.contains("1. [in_progress] Run the tests\n"),
            "{reminder}"
        );
        assert!(
            reminder.contains("2. [pending] Write the receipt\n"),
            "{reminder}"
        );
        assert!(!reminder.contains("Fix the build"), "{reminder}");
        assert!(reminder.contains("update_plan"), "{reminder}");
        assert_eq!(continuation.reminders(), 1);
    }

    #[test]
    fn the_limit_is_twice_the_unfinished_steps_and_never_below_four() {
        let mut one_step = PlanContinuation::new();
        let plan = document(&[("Only step", StepStatus::Pending)]);
        assert!(one_step.due(Some(&plan), None, 0).is_some());
        // Three reminders without progress would be refused by the guard, so
        // advance the tool count each time to reach the limit itself.
        assert!(one_step.due(Some(&plan), None, 1).is_some());
        assert!(one_step.due(Some(&plan), None, 2).is_some());
        assert!(one_step.due(Some(&plan), None, 3).is_some());
        assert_eq!(one_step.due(Some(&plan), None, 4), None);

        let names: Vec<String> = (0..20).map(|index| format!("Step {index}")).collect();
        let steps: Vec<(&str, StepStatus)> = names
            .iter()
            .map(|name| (name.as_str(), StepStatus::Pending))
            .collect();
        let mut many = PlanContinuation::new();
        let plan = document(&steps);
        for tool_calls in 0..MAX_REMINDERS {
            assert!(
                many.due(Some(&plan), None, tool_calls).is_some(),
                "reminder {tool_calls} should be issued"
            );
        }
        assert_eq!(many.due(Some(&plan), None, MAX_REMINDERS), None);
    }

    #[test]
    fn a_second_reminder_needs_progress() {
        let plan = document(&[
            ("First", StepStatus::Completed),
            ("Second", StepStatus::Pending),
        ]);

        // No new tool call and an unchanged plan: the same reply would come back.
        let mut stuck = PlanContinuation::new();
        assert!(
            stuck
                .due(Some(&plan), Some("I will now finish step two."), 5)
                .is_some()
        );
        assert_eq!(
            stuck.due(Some(&plan), Some("I will now finish step two."), 5),
            None
        );
        assert_eq!(
            stuck.due(Some(&plan), Some("Still working on it."), 5),
            None
        );

        // A tool call since the reminder is progress even when the plan is not
        // updated yet, as long as the model is not repeating its closing text.
        let mut worked = PlanContinuation::new();
        assert!(
            worked
                .due(Some(&plan), Some("Running the tests now."), 5)
                .is_some()
        );
        assert!(
            worked
                .due(
                    Some(&plan),
                    Some("Tests pass. Writing the receipt next."),
                    6
                )
                .is_some()
        );

        // One tool call and the identical closing message is the loop to stop.
        let mut trivial = PlanContinuation::new();
        assert!(
            trivial
                .due(Some(&plan), Some("Running the tests now."), 5)
                .is_some()
        );
        assert_eq!(
            trivial.due(Some(&plan), Some("Running the tests now."), 6),
            None
        );

        // A completed step is progress even with no new tool call.
        let advanced = document(&[
            ("First", StepStatus::Completed),
            ("Second", StepStatus::Completed),
            ("Third", StepStatus::Pending),
        ]);
        let mut stepping = PlanContinuation::new();
        assert!(
            stepping
                .due(Some(&plan), Some("Step two is done."), 9)
                .is_some()
        );
        assert!(
            stepping
                .due(Some(&advanced), Some("Step two is done."), 9)
                .is_some()
        );
    }

    #[test]
    fn repeating_the_same_closing_text_over_a_unchanged_plan_ends_the_turn() {
        let plan = document(&[("Second", StepStatus::Pending)]);
        let mut continuation = PlanContinuation::new();
        assert!(
            continuation
                .due(Some(&plan), Some("All\n done."), 1)
                .is_some()
        );
        // The tool count moved but the model repeated its closing message word for word.
        assert_eq!(continuation.due(Some(&plan), Some("All   done."), 2), None);
    }

    #[test]
    fn a_finished_plan_resets_the_allowance() {
        let mut continuation = PlanContinuation::new();
        let pending = document(&[("First", StepStatus::Pending)]);
        let finished = document(&[("First", StepStatus::Completed)]);
        let more = document(&[
            ("First", StepStatus::Completed),
            ("Second", StepStatus::Pending),
        ]);

        assert!(continuation.due(Some(&pending), None, 0).is_some());
        assert!(continuation.due(Some(&pending), None, 1).is_some());
        assert!(continuation.due(Some(&pending), None, 2).is_some());
        assert!(continuation.due(Some(&pending), None, 3).is_some());
        assert_eq!(continuation.due(Some(&pending), None, 4), None);

        assert_eq!(
            continuation.due(Some(&finished), Some("First is done."), 4),
            None
        );
        assert_eq!(continuation.reminders(), 0);
        assert!(
            continuation
                .due(Some(&more), Some("Starting on second."), 4)
                .is_some()
        );
    }

    #[test]
    fn an_error_end_names_its_cause() {
        let limited = CodexErr::RetryLimit(codex_protocol::error::RetryLimitReachedError {
            status: http::StatusCode::TOO_MANY_REQUESTS,
            request_id: None,
        });
        assert_eq!(end_reason(&limited), "turn_error:retry_limit");
        assert_eq!(
            end_reason(&CodexErr::ServerOverloaded),
            "turn_error:server_overloaded"
        );
        assert_eq!(
            end_reason(&CodexErr::Io(std::io::Error::other("socket closed"))),
            "turn_error:other"
        );
    }

    #[test]
    fn the_error_retry_budget_tracks_the_unfinished_steps() {
        assert_eq!(error_retry_limit(0), MIN_REMINDERS);
        assert_eq!(error_retry_limit(1), MIN_REMINDERS);
        assert_eq!(error_retry_limit(20), MAX_REMINDERS);
        assert_eq!(error_retry_limit(40), MAX_REMINDERS);
    }
}
