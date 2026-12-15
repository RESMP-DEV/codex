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
//! reminders. An operator who says stop ends the turn: nothing here
//! overrides that.

use super::session::Session;
use super::turn_context::TurnContext;
use crate::plan_store::PlanDocument;
use codex_protocol::config_types::ModeKind;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::plan_tool::StepStatus;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

/// Ceiling on reminders in one turn. The limit starts at twice the unfinished
/// steps, so every remaining step gets a second pass, and this caps a model
/// that keeps changing things without ever completing a step.
const MAX_REMINDERS: usize = 32;

/// Floor on reminders in one turn, so a one-step plan is not cut to two.
const MIN_REMINDERS: usize = 4;

/// Source label of the hidden context block; also the audit key in the rollout.
pub(super) const SOURCE: &str = "plan_continuation";

/// How many steps of a plan are not completed, for the telemetry line.
fn unfinished_count(plan: &PlanDocument) -> usize {
    plan.steps
        .iter()
        .filter(|step| !matches!(step.status, StepStatus::Completed))
        .count()
}

/// Append one continuation decision to the broker's telemetry sink.
///
/// Best effort by design: telemetry must never break a turn, so a failure is
/// logged and otherwise ignored. The record is built with `serde_json`, so a
/// quote or newline in the turn id cannot break the line or forge another.
/// The path is a parameter so a test can point it at a temp file.
#[cfg(test)]
fn append_telemetry(path: &Path, reminders: usize, unfinished: usize, turn_id: &str) {
    append_record(
        path,
        "continue",
        "turn",
        format!("reminders={reminders} unfinished={unfinished} turn={turn_id}"),
    );
}

/// Append one decision about a turn that would end to the telemetry sink.
///
/// `outcome` is `continue` when the turn was kept open and `decline` when it
/// was left to end; `action` names why. Every path that ends a turn with
/// unfinished steps writes one of these, so an uncovered end is a line in the
/// sink rather than a guess.
fn append_record(path: &Path, outcome: &str, action: &str, detail: String) {
    // `create(true)` makes the file, not its directory; on a machine where
    // nothing else has written to the sink yet, every record would be lost.
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let line = serde_json::json!({
        "at": chrono::Utc::now().to_rfc3339(),
        "guard": "turn-continuation",
        "outcome": outcome,
        "action": action,
        "detail": detail,
        "cwd": std::env::current_dir().map(|dir| dir.display().to_string()).unwrap_or_default(),
    });
    let Ok(mut handle) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        tracing::debug!(path = %path.display(), "continuation telemetry was not written");
        return;
    };
    if let Err(err) = handle.write_all(format!("{line}\n").as_bytes()) {
        tracing::debug!(path = %path.display(), error = %err, "continuation telemetry was not written");
    }
}

/// Record a continuation in the configured sink, when one is configured.
///
/// The append is a blocking file write, so it runs off the thread the turn is
/// sampled on. `path` is the `continuation_events_path` config value.
async fn record_continuation(
    path: Option<PathBuf>,
    reminders: usize,
    unfinished: usize,
    turn_id: &str,
) {
    record_decision(
        path,
        "continue",
        "turn",
        format!("reminders={reminders} unfinished={unfinished} turn={turn_id}"),
    )
    .await;
}

/// Write one decision to the configured sink off the sampling thread.
async fn record_decision(
    path: Option<PathBuf>,
    outcome: &'static str,
    action: &'static str,
    detail: String,
) {
    let Some(path) = path else {
        return;
    };
    let _ =
        tokio::task::spawn_blocking(move || append_record(&path, outcome, action, detail)).await;
}

/// How many steps of the thread's stored plan are not completed.
///
/// Zero when there is no plan or it cannot be read: a decline is only worth a
/// record when the plan really has unfinished steps.
async fn unfinished_steps(sess: &Session, turn_context: &TurnContext) -> usize {
    let codex_home = turn_context.config.codex_home.clone();
    let thread_id = sess.thread_id();
    match tokio::task::spawn_blocking(move || crate::plan_store::load_plan(&codex_home, thread_id))
        .await
    {
        Ok(Ok(Some(plan))) => unfinished_count(&plan),
        _ => 0,
    }
}

/// Record why a turn was left to end while its plan had unfinished steps.
async fn record_decline(sess: &Session, turn_context: &TurnContext, reason: &'static str) {
    let unfinished = unfinished_steps(sess, turn_context).await;
    record_decline_with(turn_context, reason, unfinished).await;
}

/// Record why a turn ended on a path the continuation gate never reached.
pub(super) async fn record_end(sess: &Session, turn_context: &TurnContext, reason: &'static str) {
    record_decline(sess, turn_context, reason).await;
}

async fn record_decline_with(turn_context: &TurnContext, reason: &'static str, unfinished: usize) {
    if unfinished == 0 {
        return;
    }
    record_decision(
        turn_context.config.continuation_events_path.clone(),
        "decline",
        reason,
        format!("unfinished={unfinished} turn={}", turn_context.sub_id),
    )
    .await;
}

/// Why a turn ended on an error, as a stable token for the sink.
pub(super) fn end_reason(err: &CodexErr) -> &'static str {
    match err.details() {
        CodexErrorDetails::RetryLimit(_) => "turn_error:retry_limit",
        CodexErrorDetails::ServerOverloaded => "turn_error:server_overloaded",
        _ => "turn_error:other",
    }
}

/// How many provider errors one turn may wait out. Twice the unfinished steps,
/// bounded like the reminder allowance, so a plan with more work left earns
/// more waits and a provider that never recovers cannot hold the turn open.
pub(super) fn error_retry_limit(unfinished: usize) -> usize {
    unfinished
        .saturating_mul(2)
        .clamp(MIN_REMINDERS, MAX_REMINDERS)
}

/// How long to wait before sampling again after a provider error, or `None`
/// when the turn should end.
///
/// A rate limit is not the model stopping: the plan still has work and the
/// provider said when to try again. The wait is the server's own deadline,
/// kept per turn so a reused session cannot apply it twice, and the count is
/// bounded by [`error_retry_limit`].
pub(super) async fn error_retry(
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
    let unfinished = unfinished_steps(sess, turn_context).await;
    if unfinished == 0 || state.error_retries >= error_retry_limit(unfinished) {
        return None;
    }
    let advice = sess
        .services
        .thread_extension_data
        .get::<crate::responses_retry::ExhaustedResponseRetry>()?;
    if advice.turn_id != turn_context.sub_id {
        return None;
    }
    let wait = advice
        .retry_at?
        .saturating_duration_since(tokio::time::Instant::now());
    state.error_retries += 1;
    record_decision(
        turn_context.config.continuation_events_path.clone(),
        "continue",
        "error_retry",
        format!(
            "wait_ms={} attempts={} unfinished={unfinished} turn={}",
            u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            state.error_retries,
            turn_context.sub_id
        ),
    )
    .await;
    Some(wait)
}

/// Decides once, for a turn that is about to end, whether core continues it.
///
/// Returns the hidden user-context item to record, or `None` when the turn
/// should end. Internal sessions (memory consolidation and the like) have no
/// operator waiting on a plan and are left alone. So is a Plan-mode turn: its
/// purpose is to end with a proposal for approval, and `update_plan` is
/// rejected there anyway.
pub(super) async fn continuation_item(
    sess: &Session,
    turn_context: &TurnContext,
    state: &mut PlanContinuation,
    last_message: Option<&str>,
) -> Option<ResponseItem> {
    // Each precondition names itself, so a turn that was left to end is a
    // line in the sink with its cause rather than a silent `None`.
    let precondition = if !turn_context.config.update_plan_enabled {
        Some("plan_tool_disabled")
    } else if turn_context.mode() == ModeKind::Plan {
        Some("plan_mode")
    } else if !turn_context
        .config
        .features
        .enabled(codex_features::Feature::RetainedOperatorContext)
    {
        Some("feature_off")
    } else if !super::retained_context_applies(&turn_context.session_source) {
        Some("session_source")
    } else if sess.work_budget().is_exhausted() {
        Some("budget")
    } else {
        None
    };
    if let Some(reason) = precondition {
        record_decline(sess, turn_context, reason).await;
        return None;
    }
    // An operator who says stop means it. The newest user message is read
    // before the plan file: nothing below may override it.
    if sess
        .newest_user_message()
        .await
        .is_some_and(|text| is_explicit_stop(&text))
    {
        tracing::info!(
            turn_id = %turn_context.sub_id,
            "the operator stopped the turn; not continuing it on the plan"
        );
        record_decline(sess, turn_context, "operator_stop").await;
        return None;
    }
    // The plan file is read off the thread the turn is sampled on.
    let codex_home = turn_context.config.codex_home.clone();
    let thread_id = sess.thread_id();
    let plan = match tokio::task::spawn_blocking(move || {
        crate::plan_store::load_plan(&codex_home, thread_id)
    })
    .await
    {
        Ok(Ok(plan)) => plan,
        Ok(Err(err)) => {
            // Not the same as "no plan": the allowance issued so far in this
            // turn stands, so a transient read error cannot reset it.
            tracing::warn!(
                thread_id = %sess.thread_id(),
                error = %err,
                "failed to load the stored plan document before ending the turn"
            );
            return None;
        }
        Err(err) => {
            tracing::warn!(
                thread_id = %sess.thread_id(),
                error = %err,
                "failed to run the stored plan read before ending the turn"
            );
            return None;
        }
    };
    if plan.is_none() {
        // No plan file: nothing to continue, and no need to walk the history.
        state.due(None, last_message, 0);
        return None;
    }
    let tool_calls = sess.external_tool_call_count().await;
    let unfinished = plan.as_ref().map_or(0, unfinished_count);
    let body = match state.due(plan.as_ref(), last_message, tool_calls) {
        Some(body) => body,
        None => {
            // Only an end with unfinished steps is worth a record; a finished
            // plan is the turn ending as intended.
            if let Some(reason) = state.last_decline() {
                record_decline_with(turn_context, reason, unfinished).await;
            }
            return None;
        }
    };
    record_continuation(
        turn_context.config.continuation_events_path.clone(),
        state.reminders(),
        unfinished,
        &turn_context.sub_id,
    )
    .await;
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

    /// The newest user message that is the operator's own words, or the
    /// marker of an interrupted turn when that came last. Injected blocks,
    /// including this module's own reminders, are not operator words.
    pub(super) async fn newest_user_message(&self) -> Option<String> {
        self.state
            .lock()
            .await
            .history
            .raw_items()
            .rev()
            .find_map(|item| {
                let ResponseItem::Message { role, content, .. } = item else {
                    return None;
                };
                if role != "user" {
                    return None;
                }
                let text: String = content
                    .iter()
                    .filter_map(|part| match part {
                        ContentItem::InputText { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                (text.starts_with("<turn_aborted>") || crate::context::is_operator_message(item))
                    .then_some(text)
            })
    }
}

/// Whether the operator's newest message ends the work. The continuation
/// exists because a model stops early; an operator who says stop means it.
/// Only a message that opens with the word counts, after any "please" or
/// "ok". "Stop the service and restart it" is work as well; read as a stop it
/// costs one turn without a reminder, which is the cheaper mistake.
fn is_explicit_stop(text: &str) -> bool {
    if text.trim_start().starts_with("<turn_aborted>") {
        return true;
    }
    let lowered = text.trim().to_ascii_lowercase();
    let mut rest = lowered.as_str();
    for _ in 0..2 {
        let stripped = ["please", "okay", "ok"].iter().find_map(|filler| {
            let after = rest.strip_prefix(filler)?;
            let trimmed = after.trim_start_matches(|c: char| !c.is_alphanumeric());
            (trimmed.len() != after.len()).then_some(trimmed)
        });
        match stripped {
            Some(trimmed) => rest = trimmed,
            None => break,
        }
    }
    let first_word: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '\'')
        .collect();
    if matches!(
        first_word.as_str(),
        "stop" | "pause" | "halt" | "cancel" | "cancelled" | "canceled"
    ) {
        return true;
    }
    [
        "do not continue",
        "don't continue",
        "do not go on",
        "leave it",
        "leave the plan",
    ]
    .iter()
    .any(|phrase| rest.starts_with(phrase))
}

#[derive(Debug, Default)]
pub(super) struct PlanContinuation {
    reminders: usize,
    error_retries: usize,
    limit: usize,
    steps_at_last_reminder: Option<String>,
    tool_calls_at_last_reminder: usize,
    last_message_reminded: Option<String>,
    /// Why the last decision left the turn to end, when the plan had work.
    last_decline: Option<&'static str>,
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
        // Twice the unfinished steps, so every remaining step gets a second
        // pass. A plan that grows after the first reminder gets the larger
        // allowance.
        let wanted = (unfinished.len().saturating_mul(2)).clamp(MIN_REMINDERS, MAX_REMINDERS);
        if self.reminders == 0 {
            self.limit = wanted;
        } else {
            self.limit = self.limit.max(wanted);
            let plan_advanced = self.steps_at_last_reminder.as_deref() != Some(steps.as_str());
            // Only an increase is progress. The count is over the whole
            // history, which a compaction replaces: a drop means the history
            // was rewritten, not that nothing ran, so the baseline moves with
            // it and calls made after the compaction are still measurable.
            if tool_calls < self.tool_calls_at_last_reminder {
                self.tool_calls_at_last_reminder = tool_calls;
            }
            let tools_ran = tool_calls > self.tool_calls_at_last_reminder;
            let said_the_same_thing = last_message.is_some_and(|message| {
                Some(squeeze(message).as_str()) == self.last_message_reminded.as_deref()
            });
            // Without progress a further reminder only buys the same reply.
            if !plan_advanced && !tools_ran {
                self.last_decline = Some("no_progress");
                return None;
            }
            // Same closing text, plan unchanged: the model is restating, not working.
            if said_the_same_thing && !plan_advanced {
                self.last_decline = Some("restating");
                return None;
            }
        }
        if self.reminders >= self.limit {
            self.last_decline = Some("budget");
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

    /// Why the last decision left the turn to end, when the plan had work.
    pub(super) fn last_decline(&self) -> Option<&'static str> {
        self.last_decline
    }

    /// Waits kept open after a provider error in this turn.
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
    use std::sync::Arc;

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
    fn a_plan_that_grows_gets_the_larger_allowance() {
        let mut state = PlanContinuation::new();
        let one = document(&[("Only step", StepStatus::Pending)]);
        assert!(state.due(Some(&one), None, 0).is_some());
        assert_eq!(state.limit, MIN_REMINDERS);
        let grown = document(&[
            ("Step 1", StepStatus::Pending),
            ("Step 2", StepStatus::Pending),
            ("Step 3", StepStatus::Pending),
            ("Step 4", StepStatus::Pending),
            ("Step 5", StepStatus::Pending),
            ("Step 6", StepStatus::Pending),
            ("Step 7", StepStatus::Pending),
            ("Step 8", StepStatus::Pending),
            ("Step 9", StepStatus::Pending),
            ("Step 10", StepStatus::Pending),
        ]);
        // A tool ran since the last reminder, so a further one is due.
        assert!(state.due(Some(&grown), Some("still working"), 1).is_some());
        assert_eq!(state.limit, 20);
    }

    #[test]
    fn a_drop_in_the_history_count_moves_the_progress_baseline() {
        let mut state = PlanContinuation::new();
        let plan = document(&[("Step", StepStatus::Pending)]);
        assert!(state.due(Some(&plan), Some("working"), 40).is_some());
        // A compaction replaced the history: fewer calls are recorded, and
        // none since.
        assert!(state.due(Some(&plan), Some("working"), 12).is_none());
        // A call made after the compaction is still measurable as progress.
        // (A different closing message: the same one with an unchanged plan is
        // restating, which never earns a reminder.)
        assert!(
            state
                .due(Some(&plan), Some("working on the next step"), 13)
                .is_some()
        );
    }

    #[test]
    fn an_explicit_stop_is_recognized_and_work_is_not() {
        for text in [
            "Stop.",
            "stop, don't do that - just answer the question",
            "Please pause the plan",
            "Pause the plan until I say so",
            "<turn_aborted>The user interrupted the turn.</turn_aborted>",
            "cancel the remaining steps",
        ] {
            assert!(is_explicit_stop(text), "{text}");
        }
        for text in [
            "continue",
            "Continue with the first pending step now",
            "Stopped services should be restarted",
            "Can you stop by with the logs?",
            "PLAN WATCHDOG: this session ended its turn with unfinished plan steps.",
        ] {
            assert!(!is_explicit_stop(text), "{text}");
        }
    }

    #[tokio::test]
    async fn the_record_is_appended_to_the_configured_sink_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("events.jsonl");
        // Nothing is written, and no file made, without a configured sink.
        record_continuation(None, 1, 2, "turn-1").await;
        assert!(!path.exists());
        record_continuation(Some(path.clone()), 1, 2, "turn-1").await;
        let text = std::fs::read_to_string(&path).expect("written");
        assert!(text.contains("\"guard\":\"turn-continuation\""), "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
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

    #[tokio::test]
    async fn an_unreadable_plan_ends_the_check_without_resetting_the_allowance() {
        let (session, mut turn_context) = super::super::tests::make_session_and_context().await;
        Arc::make_mut(&mut turn_context.config).update_plan_enabled = true;
        let mut state = PlanContinuation::new();
        let stored = document(&[("First", StepStatus::Pending)]);
        assert!(
            state
                .due(Some(&stored), Some("Working on the first step."), 1)
                .is_some()
        );
        assert_eq!(state.reminders(), 1);

        // A directory where the plan file should be: the read fails, which is
        // not the same as "no plan file".
        std::fs::create_dir_all(crate::plan_store::plan_file_path(
            &turn_context.config.codex_home,
            session.thread_id(),
        ))
        .expect("make the plan path unreadable");

        assert!(
            continuation_item(&session, &turn_context, &mut state, Some("Still working."))
                .await
                .is_none()
        );
        assert_eq!(
            state.reminders(),
            1,
            "a read error must not reset the reminders issued so far"
        );
    }

    #[test]
    fn telemetry_creates_its_directory_and_survives_an_odd_turn_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Nothing has created the sink's directory yet.
        let path = dir.path().join("state/permctl/events.jsonl");
        append_telemetry(&path, 1, 2, "turn-\"1\n{\"forged\":true}");
        append_telemetry(&path, 2, 2, "turn-2");
        let text = std::fs::read_to_string(&path).expect("the directory and file were created");
        let records: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line is one JSON record"))
            .collect();
        assert_eq!(records.len(), 2, "{text}");
        assert_eq!(records[0]["guard"], "turn-continuation");
        assert!(
            records[0]["detail"]
                .as_str()
                .unwrap()
                .contains("turn-\"1\n{\"forged\":true}")
        );
    }

    #[test]
    fn a_lower_tool_call_count_is_not_progress() {
        // A compaction replaces the history, so the count can drop with no
        // tool call since the reminder. That must not buy another reminder.
        let plan = document(&[
            ("First", StepStatus::Completed),
            ("Second", StepStatus::Pending),
        ]);
        let mut continuation = PlanContinuation::new();
        assert!(
            continuation
                .due(Some(&plan), Some("Working on step two."), 40)
                .is_some()
        );
        assert_eq!(
            continuation.due(Some(&plan), Some("Still on step two."), 3),
            None
        );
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
    fn a_decline_names_its_cause() {
        let pending = document(&[("First", StepStatus::Pending)]);
        let mut continuation = PlanContinuation::new();
        assert_eq!(continuation.last_decline(), None);
        assert!(
            continuation
                .due(Some(&pending), Some("Working."), 0)
                .is_some()
        );
        // Same plan, no new tool calls: a further reminder buys the same reply.
        assert_eq!(continuation.due(Some(&pending), Some("Working."), 0), None);
        assert_eq!(continuation.last_decline(), Some("no_progress"));
        // Tools ran, but the same closing text repeats over an unchanged plan.
        assert_eq!(continuation.due(Some(&pending), Some("Working."), 1), None);
        assert_eq!(continuation.last_decline(), Some("restating"));
        // Fresh text and tool calls each time, but the plan never advances: the allowance runs out.
        for calls in 2..=5 {
            let text = format!("Working on {calls}.");
            let _ = continuation.due(Some(&pending), Some(&text), calls);
        }
        assert_eq!(continuation.due(Some(&pending), Some("Working on 9."), 9), None);
        assert_eq!(continuation.last_decline(), Some("budget"));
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
    }

    #[test]
    fn a_recorded_decline_names_its_cause_and_the_working_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("events.jsonl");
        append_record(
            &path,
            "decline",
            "no_progress",
            "unfinished=2 turn=turn-1".to_string(),
        );
        append_record(
            &path,
            "continue",
            "error_retry",
            "wait_ms=1000 attempts=1 unfinished=2 turn=turn-1".to_string(),
        );
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
            .expect("read events")
            .lines()
            .map(|line| serde_json::from_str(line).expect("one json object per line"))
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["guard"], "turn-continuation");
        assert_eq!(lines[0]["outcome"], "decline");
        assert_eq!(lines[0]["action"], "no_progress");
        assert_eq!(lines[1]["outcome"], "continue");
        assert_eq!(lines[1]["action"], "error_retry");
        assert!(lines[0]["cwd"].as_str().is_some_and(|dir| !dir.is_empty()));
    }
}
