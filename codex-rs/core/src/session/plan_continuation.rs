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
use std::sync::LazyLock;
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
        "/tmp",
    );
}

/// Append one decision about a turn that would end to the telemetry sink.
///
/// `outcome` is `continue` when the turn was kept open and `decline` when it
/// was left to end; `action` names why. Every path that ends a turn with
/// unfinished steps writes one of these, so an uncovered end is a line in the
/// sink rather than a guess. `cwd` is the turn's working directory, passed in
/// because the process directory of a long-lived daemon is not it.
fn append_record(path: &Path, outcome: &str, action: &str, detail: String, cwd: &str) {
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
        "cwd": cwd,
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
    cwd: String,
) {
    record_decision(
        path,
        "continue",
        "turn",
        format!("reminders={reminders} unfinished={unfinished} turn={turn_id}"),
        cwd,
    )
    .await;
}

/// Write one decision to the configured sink off the sampling thread.
async fn record_decision(
    path: Option<PathBuf>,
    outcome: &'static str,
    action: &'static str,
    detail: String,
    cwd: String,
) {
    let Some(path) = path else {
        return;
    };
    let _ =
        tokio::task::spawn_blocking(move || append_record(&path, outcome, action, detail, &cwd))
            .await;
}

/// Why the continuation gate does not apply to this turn at all, when it does
/// not. Shared by the gate and the provider-error retry, so the two can never
/// disagree about which turns are left alone.
pub(super) fn precondition(turn_context: &TurnContext, sess: &Session) -> Option<&'static str> {
    if !turn_context.config.update_plan_enabled {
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
        Some("work_budget")
    } else {
        None
    }
}

/// Read the thread's stored plan off the sampling thread: the document, or
/// `None` when the thread has no plan. A read failure is logged and returned
/// as `Err(())`; it is not "no plan", and no caller may treat it as one.
async fn read_plan(
    sess: &Session,
    turn_context: &TurnContext,
) -> Result<Option<crate::plan_store::PlanDocument>, ()> {
    let codex_home = turn_context.config.codex_home.clone();
    let thread_id = sess.thread_id();
    match tokio::task::spawn_blocking(move || crate::plan_store::load_plan(&codex_home, thread_id))
        .await
    {
        Ok(Ok(plan)) => Ok(plan),
        Ok(Err(err)) => {
            tracing::warn!(
                thread_id = %sess.thread_id(),
                turn_id = %turn_context.sub_id,
                error = %err,
                "failed to load the stored plan document"
            );
            Err(())
        }
        Err(err) => {
            tracing::warn!(
                thread_id = %sess.thread_id(),
                turn_id = %turn_context.sub_id,
                error = %err,
                "failed to run the stored plan read"
            );
            Err(())
        }
    }
}

/// How many steps of the thread's stored plan are not completed.
///
/// `None` when the plan cannot be read: that is not a finished plan, and no
/// caller may treat it as one. A plan that does not exist is `Some(0)`.
async fn unfinished_steps(sess: &Session, turn_context: &TurnContext) -> Option<usize> {
    read_plan(sess, turn_context)
        .await
        .ok()
        .map(|plan| plan.as_ref().map_or(0, unfinished_count))
}

/// Whether the operator's newest words end the work. Read by the gate and by
/// the provider-error retry, so the two agree by construction.
pub(super) async fn operator_stopped(sess: &Session) -> bool {
    sess.newest_user_message()
        .await
        .is_some_and(|text| is_explicit_stop(&text))
}

/// Token for an end whose plan could not be read. A constant because the
/// decision names it and the recorder recognizes it; a literal in each place
/// could drift apart and silently stop recording these ends.
pub(super) const PLAN_UNREADABLE: &str = "plan_unreadable";

/// Record why a turn was left to end while its plan had unfinished steps.
/// Nothing is read or written when no sink is configured. A plan that could
/// not be read is the one exception to "no count, no line": see
/// [`decline_count`].
async fn record_decline(sess: &Session, turn_context: &TurnContext, reason: &'static str) {
    if turn_context.config.continuation_events_path.is_none() {
        return;
    }
    let unfinished = unfinished_steps(sess, turn_context).await;
    record_decline_with(turn_context, reason, unfinished, "").await;
}

/// Record why a turn ended on a path the continuation gate never reached.
pub(super) async fn record_end(sess: &Session, turn_context: &TurnContext, reason: &'static str) {
    record_decline(sess, turn_context, reason).await;
}

/// The unfinished count a decline records, or `None` when nothing is written.
///
/// A finished plan is the turn ending as intended, so it gets no line. An
/// unreadable plan is still an end worth a line: the count is unknown, not
/// zero. Any other decline with an unreadable plan stays unrecorded, because
/// whether there was work is exactly what could not be read.
fn decline_count(unfinished: Option<usize>, reason: &str) -> Option<String> {
    match unfinished {
        Some(0) => None,
        Some(count) => Some(count.to_string()),
        None if reason == PLAN_UNREADABLE => Some("unknown".to_string()),
        None => None,
    }
}

/// The cwd recorded with a continuation decision: the selected turn
/// environment when one is ready, else the session cwd.
fn decision_cwd(turn_context: &TurnContext) -> String {
    turn_context
        .initial_environments
        .local_environment_cwd()
        .unwrap_or_else(|| turn_context.config.cwd.clone())
        .display()
        .to_string()
}

/// Record a provider-error wait that completed, so the line describes what
/// happened rather than what was intended.
pub(super) async fn record_error_retry(
    turn_context: &TurnContext,
    wait: Duration,
    attempts: usize,
    unfinished: usize,
) {
    record_decision(
        turn_context.config.continuation_events_path.clone(),
        "continue",
        "error_retry",
        format!(
            "wait_ms={} attempts={attempts} unfinished={unfinished} turn={}",
            u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            turn_context.sub_id
        ),
        decision_cwd(turn_context),
    )
    .await;
}

/// Record a decline with a count that was already read. The count travels
/// with the decision that used it, so the line never describes a different
/// read of the plan than the one that ended the turn.
pub(super) async fn record_decline_with(
    turn_context: &TurnContext,
    reason: &'static str,
    unfinished: Option<usize>,
    error: &str,
) {
    record_decline_line(
        turn_context.config.continuation_events_path.clone(),
        reason,
        unfinished,
        error,
        &turn_context.sub_id,
        decision_cwd(turn_context),
    )
    .await;
}

/// Write one decline to `path` when there is a line worth writing.
async fn record_decline_line(
    path: Option<PathBuf>,
    reason: &'static str,
    unfinished: Option<usize>,
    error: &str,
    turn_id: &str,
    cwd: String,
) {
    let Some(unfinished) = decline_count(unfinished, reason) else {
        return;
    };
    // The error kind, when the end came from one, so a rate-limited turn and
    // an overloaded one are told apart in the sink.
    let error = (!error.is_empty())
        .then(|| format!(" error={error}"))
        .unwrap_or_default();
    record_decision(
        path,
        "decline",
        reason,
        format!("unfinished={unfinished}{error} turn={turn_id}"),
        cwd,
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

/// The longest single wait a turn holds for a provider: the harness's own
/// maximum retry delay, already the bound on its connection retries. A server
/// deadline farther than that ends the turn with a recorded reason instead of
/// holding the session for hours.
pub(super) fn max_error_wait() -> Duration {
    crate::responses_retry::MAX_CONNECTION_RETRY_DELAY
}

/// What a turn does with a provider error while its plan has work.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RetryDecision {
    /// Sample again after this wait.
    Wait(Duration),
    /// End the turn; the token names why, for the sink.
    Decline(&'static str),
}

/// The retry decision as a function of its inputs, so it is testable without a
/// session.
///
/// An unreadable plan is declined, not treated as finished. A missing or
/// already-expired server hint is declined rather than sampled again at once:
/// the stream retry loop has already waited out that deadline, and a zero wait
/// would hit a throttling provider back to back.
pub(super) fn decide_error_retry(
    precondition: Option<&'static str>,
    unfinished: Option<usize>,
    retries: usize,
    server_wait: Option<Duration>,
) -> RetryDecision {
    if let Some(reason) = precondition {
        return RetryDecision::Decline(reason);
    }
    let Some(unfinished) = unfinished else {
        return RetryDecision::Decline(PLAN_UNREADABLE);
    };
    if unfinished == 0 {
        return RetryDecision::Decline("plan_finished");
    }
    if retries >= error_retry_limit(unfinished) {
        return RetryDecision::Decline("error_budget");
    }
    let Some(wait) = server_wait.filter(|wait| !wait.is_zero()) else {
        return RetryDecision::Decline("no_retry_hint");
    };
    if wait > max_error_wait() {
        return RetryDecision::Decline("retry_too_far");
    }
    RetryDecision::Wait(wait)
}

/// What the retry decided for a turn that hit a provider error.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ErrorRetryOutcome {
    /// The error is not one the turn waits out; the caller records its own end.
    NotApplicable,
    /// Sample again after this wait, once it has completed: the caller
    /// records it then, so the sink never claims a continuation an interrupt
    /// cut short. Carries the plan count this decision read.
    Wait {
        wait: Duration,
        attempts: usize,
        unfinished: usize,
    },
    /// End the turn; the caller records this reason exactly once, with the
    /// plan count this decision already read and the error's kind.
    Declined(&'static str, Option<usize>, &'static str),
}

/// How long to wait before sampling again after a provider error.
///
/// A rate limit is not the model stopping: the plan still has work and the
/// error carries the server's own deadline. The wait is that deadline, read
/// from the error itself so no earlier advice can be reused. A hint beyond
/// [`max_error_wait`] ends the turn rather than being shortened to it, and the
/// count is bounded by [`error_retry_limit`]. The
/// gate's preconditions and an operator's stop apply here exactly as they do
/// to a normal end. A decline is returned, not recorded, so the caller writes
/// one line for the end.
pub(super) async fn error_retry(
    sess: &Session,
    turn_context: &TurnContext,
    state: &mut PlanContinuation,
    err: &CodexErr,
) -> ErrorRetryOutcome {
    if !matches!(
        err.details(),
        CodexErrorDetails::RetryLimit(_) | CodexErrorDetails::ServerOverloaded
    ) {
        return ErrorRetryOutcome::NotApplicable;
    }
    let blocked_by = precondition(turn_context, sess);
    let unfinished = unfinished_steps(sess, turn_context).await;
    let stopped = blocked_by.is_none() && operator_stopped(sess).await;
    let decision = if stopped {
        RetryDecision::Decline("operator_stop")
    } else {
        decide_error_retry(
            blocked_by,
            unfinished,
            state.error_retries,
            err.server_retry_delay(),
        )
    };
    match decision {
        RetryDecision::Wait(wait) => {
            state.error_retries += 1;
            ErrorRetryOutcome::Wait {
                wait,
                attempts: state.error_retries,
                unfinished: unfinished.unwrap_or(0),
            }
        }
        RetryDecision::Decline(reason) => {
            ErrorRetryOutcome::Declined(reason, unfinished, end_reason(err))
        }
    }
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
    let precondition = precondition(turn_context, sess);
    if let Some(reason) = precondition {
        record_decline(sess, turn_context, reason).await;
        return None;
    }
    // An operator who says stop means it. The newest user message is read
    // before the plan file: nothing below may override it.
    if operator_stopped(sess).await {
        tracing::info!(
            turn_id = %turn_context.sub_id,
            "the operator stopped the turn; not continuing it on the plan"
        );
        record_decline(sess, turn_context, "operator_stop").await;
        return None;
    }
    // Not the same as "no plan": the allowance issued so far in this turn
    // stands, so a transient read error cannot reset it. The end is still
    // recorded, with an unknown count, as on the retry path.
    let plan = match read_plan(sess, turn_context).await {
        Ok(plan) => plan,
        Err(()) => {
            record_decline_with(turn_context, PLAN_UNREADABLE, None, "").await;
            return None;
        }
    };
    if plan.is_none() {
        // No plan file: nothing to continue, and no need to walk the history.
        state.due_in_turn(None, last_message, 0, 0, false);
        return None;
    }
    let (tool_calls, turn_progress_calls, newest_user_message) =
        sess.turn_progress_snapshot().await;
    let operator_question = newest_user_message
        .as_deref()
        .is_some_and(is_operator_question);
    let unfinished = Some(plan.as_ref().map_or(0, unfinished_count));
    let body = match state.due_in_turn(
        plan.as_ref(),
        last_message,
        tool_calls,
        turn_progress_calls,
        operator_question,
    ) {
        Some(body) => body,
        None => {
            // Only an end with unfinished steps is worth a record; a finished
            // plan is the turn ending as intended.
            if let Some(reason) = state.last_decline() {
                record_decline_with(turn_context, reason, unfinished, "").await;
            }
            return None;
        }
    };
    record_continuation(
        turn_context.config.continuation_events_path.clone(),
        state.reminders(),
        unfinished.unwrap_or(0),
        &turn_context.sub_id,
        decision_cwd(turn_context),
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
    #[cfg(test)]
    pub(super) async fn external_tool_call_count(&self) -> usize {
        self.state
            .lock()
            .await
            .history
            .raw_items()
            .filter(|item| is_progress_call(item))
            .count()
    }

    /// Number of progress tool calls made after the newest operator message,
    /// so a prior turn's work is not mistaken for work in this one. All
    /// progress calls count when the history holds no operator message.
    #[cfg(test)]
    pub(super) async fn turn_progress_call_count(&self) -> usize {
        let state = self.state.lock().await;
        let mut calls = 0usize;
        for item in state.history.raw_items().rev() {
            if is_operator_user_message(item) {
                // The newest operator message ends the turn-scoped count:
                // nothing older than it belongs to this turn.
                break;
            } else if is_progress_call(item) {
                calls += 1;
            }
        }
        calls
    }

    /// One locked pass over the history: the tool-call count, the turn's
    /// progress-call count, and the newest operator message, read together.
    ///
    /// The three answers come from the same walk, so the history is locked
    /// once and nothing is copied into a `Vec` on the way.
    pub(super) async fn turn_progress_snapshot(&self) -> (usize, usize, Option<String>) {
        let state = self.state.lock().await;
        let mut tool_calls = 0usize;
        let mut turn_progress_calls = 0usize;
        let mut newest_user_message: Option<String> = None;
        let mut seen_operator = false;
        for item in state.history.raw_items().rev() {
            if newest_user_message.is_none() && is_operator_user_message(item) {
                newest_user_message = operator_message_text(item);
                seen_operator = true;
            } else if is_progress_call(item) {
                tool_calls += 1;
                // Anything seen before the newest operator message in this
                // reverse walk came after it in the history.
                if !seen_operator {
                    turn_progress_calls += 1;
                }
            }
        }
        (tool_calls, turn_progress_calls, newest_user_message)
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
            .filter(|item| is_operator_user_message(item))
            .find_map(operator_message_text)
    }
}

/// The operator's own words in one history item, when it carries any.
fn operator_message_text(item: &ResponseItem) -> Option<String> {
    match item {
        ResponseItem::Message { content, .. } => Some(
            content
                .iter()
                .filter_map(|part| match part {
                    ContentItem::InputText { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>(),
        ),
        _ => None,
    }
}

/// Whether one history item is the operator's own words, or the marker of an
/// interrupted turn. Injected blocks, including this module's own reminders,
/// are not operator words.
fn is_operator_user_message(item: &ResponseItem) -> bool {
    let ResponseItem::Message { role, content, .. } = item else {
        return false;
    };
    if role != "user" {
        return false;
    }
    let text: String = content
        .iter()
        .filter_map(|part| match part {
            ContentItem::InputText { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    text.starts_with("<turn_aborted>") || crate::context::is_operator_message(item)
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

/// Whether the operator's newest message is a question rather than an
/// instruction. A trailing question mark is the direct case; the openings
/// cover decision questions and question-shaped wh-openings. An imperative
/// that merely addresses the operator ("Finish the plan without waiting for
/// me.") is work and stays work, and so is a sentence that merely starts
/// with a wh-word ("What remains is step two; implement it now.").
fn is_operator_question(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.ends_with('?') {
        return true;
    }
    let lowered = trimmed.to_ascii_lowercase();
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
    [
        "can you",
        "could you",
        "could we",
        "would you",
        "would we",
        "will you",
        "should i",
        "should we",
        "do you",
        "do we",
        "did you",
        "did we",
        "does this",
        "is this",
        "is there",
        "are you",
        "are we",
        "are there",
        "have you",
        "have we",
        "what is",
        "what are",
        "what was",
        "what were",
        "what's",
        "what do",
        "what does",
        "what did",
        "what would",
        "what should",
        "what can",
        "what could",
        "what will",
        "why is",
        "why are",
        "why was",
        "why were",
        "why did",
        "why does",
        "why do",
        "why would",
        "why should",
        "how is",
        "how are",
        "how do",
        "how does",
        "how did",
        "how would",
        "how should",
        "how can",
        "how could",
        "how to",
        "how's",
        "when is",
        "when are",
        "when will",
        "when should",
        "when did",
        "when would",
        "where is",
        "where are",
        "where did",
        "where should",
        "where do",
        "which is",
        "which are",
        "which one",
        "which step",
        "which option",
        "which should",
        "which would",
        "who is",
        "who are",
        "who should",
        "who would",
    ]
    .iter()
    .any(|opening| {
        rest.strip_prefix(opening).is_some_and(|tail| {
            tail.is_empty() || !tail.starts_with(|c: char| c.is_ascii_alphanumeric())
        })
    })
}

/// Whether an unfinished step declares the work blocked on an operator
/// decision, input, or approval. "Fix blocked requests" names ordinary
/// engineering work and does not match: the wording must pair a blocker
/// phrase with the operator side of the decision, and the operator side must
/// sit inside the clause the blocker phrase governs as an explicit decision
/// wording: an operator, human, or user (or "you"/"your") paired with a
/// decision noun, or named as the source of the block ("from operator",
/// "by the user"). "Blocked on upstream fix, assign to me" is a blocker
/// clause without an operator decision in it, so it does not match, and
/// neither does "Blocked on the human verification bug": there the human is
/// the name of the work, not the side making a decision.
fn declares_operator_blocker(text: &str) -> bool {
    let lowered = squeeze(text).to_ascii_lowercase();
    let mut rest = lowered.as_str();
    let mut tagged_blocked = false;
    if let Some(after) = rest.strip_prefix('[')
        && let Some(end) = after.find(']')
    {
        tagged_blocked = after[..end] == *"blocked";
        rest = after[end + 1..].trim_start();
    }
    let blocker_phrases = [
        "blocked on",
        "blocked by",
        "blocked:",
        "waiting on",
        "waiting for",
        "awaiting",
    ];
    // The earliest blocker phrase governs the clause that follows it.
    let blocker_at = blocker_phrases
        .iter()
        .filter_map(|phrase| rest.find(phrase).map(|index| (index, phrase.len())))
        .min_by_key(|(index, _)| *index);
    let clause = match blocker_at {
        Some((index, len)) => &rest[index + len..],
        // A tagged `[blocked]` step with no explicit blocker phrase: the
        // clause after the tag is the blocker clause.
        None if tagged_blocked => rest,
        None => return false,
    };
    // The clause ends at the first clause punctuation.
    let clause = clause
        .split(|c: char| matches!(c, ',' | ';' | '.' | ':'))
        .next()
        .unwrap_or("");
    OPERATOR_DECISION_PHRASES
        .iter()
        .any(|phrase| contains_bounded(clause, phrase))
}

/// The sides that make a decision on the operator's behalf.
const DECISION_ACTORS: [&str; 3] = ["operator", "human", "user"];

/// What those sides are asked to give.
const DECISION_NOUNS: [&str; 7] = [
    "decision",
    "input",
    "approval",
    "clarification",
    "confirmation",
    "response",
    "choice",
];

/// Every explicit wording that names an operator decision, each matched as
/// a whole phrase: an actor paired with a decision noun ("operator
/// approval"), the same nouns addressed to the reader ("your input"), the
/// actor named as the source of the block ("from the user", "by operator"),
/// and "you to" ("blocked until you to choose").
static OPERATOR_DECISION_PHRASES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut phrases = Vec::new();
    for actor in DECISION_ACTORS {
        for noun in DECISION_NOUNS {
            phrases.push(format!("{actor} {noun}"));
        }
        for preposition in ["from", "by"] {
            phrases.push(format!("{preposition} {actor}"));
            phrases.push(format!("{preposition} the {actor}"));
        }
    }
    for noun in DECISION_NOUNS {
        phrases.push(format!("your {noun}"));
    }
    phrases.push("you to".to_string());
    phrases
});

/// Whether `text` contains `phrase` with both ends bounded by the start or
/// end of the text or a non-ASCII-alphanumeric character (the same boundary
/// rule the question openings use), so a phrase never matches inside a
/// longer word.
fn contains_bounded(text: &str, phrase: &str) -> bool {
    text.match_indices(phrase).any(|(index, _)| {
        let before_bounded = text[..index]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let after_bounded = text[index + phrase.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        before_bounded && after_bounded
    })
}

#[derive(Debug, Default)]
pub(super) struct PlanContinuation {
    reminders: usize,
    error_retries: usize,
    limit: usize,
    steps_at_last_reminder: Option<Vec<(StepStatus, String)>>,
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
    #[cfg(test)]
    pub(super) fn due(
        &mut self,
        plan: Option<&PlanDocument>,
        last_message: Option<&str>,
        tool_calls: usize,
    ) -> Option<String> {
        self.due_in_turn(plan, last_message, tool_calls, usize::MAX, false)
    }

    /// [`Self::due`] with the current turn's context: how many progress tool
    /// calls were made after the newest operator message, and whether that
    /// message was a question. A first reminder requires work in the turn
    /// when the operator asked a question, and a plan that already declares
    /// an operator blocker ends the turn without one.
    pub(super) fn due_in_turn(
        &mut self,
        plan: Option<&PlanDocument>,
        last_message: Option<&str>,
        tool_calls: usize,
        turn_progress_calls: usize,
        operator_question: bool,
    ) -> Option<String> {
        let unfinished: Vec<(StepStatus, String)> = plan
            .into_iter()
            .flat_map(|plan| plan.steps.iter())
            .filter(|step| !matches!(step.status, StepStatus::Completed))
            .map(|step| (step.status.clone(), step.step.clone()))
            .collect();
        // The snapshot holds every step, not only the unfinished ones: a
        // completion is progress only when the same step text was unfinished
        // before, and that cannot be told from a deleted step without the
        // completed ones.
        let all_steps: Vec<(StepStatus, String)> = plan
            .into_iter()
            .flat_map(|plan| plan.steps.iter())
            .map(|step| (step.status.clone(), squeeze(&step.step)))
            .collect();
        if unfinished.is_empty() {
            // A finished plan resets the counter: later work in the same turn
            // that adds steps starts from a fresh allowance.
            *self = Self::default();
            return None;
        }

        let blocked_on_operator = unfinished
            .iter()
            .any(|(_, step)| declares_operator_blocker(step));
        // Twice the unfinished steps, so every remaining step gets a second
        // pass. A plan that grows after the first reminder gets the larger
        // allowance.
        let wanted = (unfinished.len().saturating_mul(2)).clamp(MIN_REMINDERS, MAX_REMINDERS);
        if self.reminders == 0 {
            self.limit = wanted;
            // A question with no work in the turn is not a moment the plan
            // can advance, and neither is a plan that already names the
            // operator as the blocker.
            if turn_progress_calls == 0 {
                if operator_question {
                    self.last_decline = Some("operator_question");
                    return None;
                }
                if blocked_on_operator {
                    self.last_decline = Some("blocked_on_operator");
                    return None;
                }
            }
        } else {
            self.limit = self.limit.max(wanted);
            let plan_advanced = self
                .steps_at_last_reminder
                .as_ref()
                .is_some_and(|previous| plan.is_some_and(|doc| plan_advanced(previous, doc)));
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
            // The model answered the reminder by renaming the blocker instead
            // of working: a second reminder buys another rename.
            if blocked_on_operator && !tools_ran {
                self.last_decline = Some("blocked_on_operator");
                return None;
            }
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
            self.last_decline = Some("reminder_budget");
            return None;
        }

        self.reminders += 1;
        self.steps_at_last_reminder = Some(all_steps);
        self.tool_calls_at_last_reminder = tool_calls;
        self.last_message_reminded = last_message.map(squeeze);
        let render_steps: Vec<(&StepStatus, &str)> = unfinished
            .iter()
            .map(|(status, step)| (status, step.as_str()))
            .collect();
        Some(render(&render_steps))
    }

    /// Reminders issued so far in this turn.
    pub(super) fn reminders(&self) -> usize {
        self.reminders
    }

    /// Why the last decision left the turn to end, when the plan had work.
    pub(super) fn last_decline(&self) -> Option<&'static str> {
        self.last_decline
    }
}

/// Whether the plan moved forward since the last reminder, read from the
/// steps themselves, compared per step text.
///
/// Only a real promotion counts: a step that was unfinished and is now
/// completed, or a step that was pending and is now in progress. A step that
/// was deleted, reworded, or replaced by a different step is not progress, and
/// neither is adding a step or demoting in-progress work back to pending.
fn plan_advanced(previous: &[(StepStatus, String)], plan: &PlanDocument) -> bool {
    let now: Vec<(StepStatus, String)> = plan
        .steps
        .iter()
        .map(|step| (step.status.clone(), squeeze(&step.step)))
        .collect();
    // Every distinct step text the plan had at the last reminder, in the
    // order it was first seen.
    let mut texts: Vec<&str> = Vec::new();
    for (_, text) in previous {
        if !texts.contains(&text.as_str()) {
            texts.push(text.as_str());
        }
    }
    for text in texts {
        let prev_pending = status_count(previous, text, |status| {
            matches!(status, StepStatus::Pending)
        });
        let prev_in_progress = status_count(previous, text, |status| {
            matches!(status, StepStatus::InProgress)
        });
        let prev_completed = status_count(previous, text, |status| {
            matches!(status, StepStatus::Completed)
        });
        let now_pending = status_count(&now, text, |status| matches!(status, StepStatus::Pending));
        let now_in_progress = status_count(&now, text, |status| {
            matches!(status, StepStatus::InProgress)
        });
        let now_completed =
            status_count(&now, text, |status| matches!(status, StepStatus::Completed));
        // A step that was unfinished and now carries the same text as
        // completed is done. The unfinished count for the text must also
        // drop: adding a Completed copy while the unfinished copy stays as
        // it was leaves the work where it was.
        if now_completed > prev_completed
            && (now_pending + now_in_progress) < (prev_pending + prev_in_progress)
        {
            return true;
        }
        // A step that was pending and now carries the same text as in
        // progress has started.
        if now_in_progress > prev_in_progress && now_pending < prev_pending {
            return true;
        }
    }
    false
}

/// How many steps with the given text carry the status the predicate names.
fn status_count(
    steps: &[(StepStatus, String)],
    text: &str,
    matches_status: impl Fn(&StepStatus) -> bool,
) -> usize {
    steps
        .iter()
        .filter(|(status, step)| step.as_str() == text && matches_status(status))
        .count()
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
        record_continuation(None, 1, 2, "turn-1", "/Users/kearm/permctl".to_string()).await;
        assert!(!path.exists());
        record_continuation(
            Some(path.clone()),
            1,
            2,
            "turn-1",
            "/Users/kearm/permctl".to_string(),
        )
        .await;
        let text = std::fs::read_to_string(&path).expect("written");
        assert!(text.contains("\"guard\":\"turn-continuation\""), "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("\"cwd\":\"/Users/kearm/permctl\""), "{text}");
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
        assert_eq!(
            continuation.due(Some(&pending), Some("Working on 9."), 9),
            None
        );
        assert_eq!(continuation.last_decline(), Some("reminder_budget"));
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
    fn a_recorded_decline_names_its_cause_and_the_turns_working_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("events.jsonl");
        append_record(
            &path,
            "decline",
            "no_progress",
            "unfinished=2 turn=turn-1".to_string(),
            "/Users/kearm/permctl",
        );
        append_record(
            &path,
            "continue",
            "error_retry",
            "wait_ms=1000 attempts=1 unfinished=2 turn=turn-1".to_string(),
            "/Users/kearm/toolbelt",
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
        // The turn's directory, passed in; not whatever directory the process runs in.
        assert_eq!(lines[0]["cwd"], "/Users/kearm/permctl");
        assert_eq!(lines[1]["cwd"], "/Users/kearm/toolbelt");
    }

    #[test]
    fn a_provider_error_is_waited_out_only_when_nothing_declines_it() {
        let wait = Duration::from_millis(1500);
        assert_eq!(
            decide_error_retry(None, Some(3), 0, Some(wait)),
            RetryDecision::Wait(wait)
        );
    }

    #[test]
    fn a_provider_error_names_why_it_was_not_waited_out() {
        let wait = Duration::from_secs(30);
        assert_eq!(
            decide_error_retry(Some("plan_mode"), Some(3), 0, Some(wait)),
            RetryDecision::Decline("plan_mode")
        );
        assert_eq!(
            decide_error_retry(Some("work_budget"), Some(3), 0, Some(wait)),
            RetryDecision::Decline("work_budget")
        );
        assert_eq!(
            decide_error_retry(None, None, 0, Some(wait)),
            RetryDecision::Decline("plan_unreadable")
        );
        assert_eq!(
            decide_error_retry(None, Some(0), 0, Some(wait)),
            RetryDecision::Decline("plan_finished")
        );
        assert_eq!(
            decide_error_retry(None, Some(1), error_retry_limit(1), Some(wait)),
            RetryDecision::Decline("error_budget")
        );
        assert_eq!(
            decide_error_retry(None, Some(3), 0, None),
            RetryDecision::Decline("no_retry_hint")
        );
        // An expired hint would mean an immediate re-sample of a throttling provider.
        assert_eq!(
            decide_error_retry(None, Some(3), 0, Some(Duration::ZERO)),
            RetryDecision::Decline("no_retry_hint")
        );
    }

    #[test]
    fn a_reworded_or_demoted_plan_is_not_progress_without_tools() {
        let plan = document(&[("Second", StepStatus::Pending)]);
        let mut continuation = PlanContinuation::new();
        assert!(
            continuation
                .due(Some(&plan), Some("Starting on step two."), 5)
                .is_some()
        );

        // Rewording the step changes no status: it is not progress.
        let reworded = document(&[("Step two, reworded", StepStatus::Pending)]);
        assert_eq!(
            continuation.due(Some(&reworded), Some("Step two, reworded."), 5),
            None
        );

        // Demoting in-progress work back to pending is not progress either.
        let mut continuation = PlanContinuation::new();
        let started = document(&[("Second", StepStatus::InProgress)]);
        assert!(
            continuation
                .due(Some(&started), Some("Working on step two."), 5)
                .is_some()
        );
        let demoted = document(&[("Second", StepStatus::Pending)]);
        assert_eq!(
            continuation.due(Some(&demoted), Some("Moving it back to pending."), 5),
            None
        );
    }

    #[test]
    fn a_pending_step_moved_to_in_progress_is_progress_without_tools() {
        let previous = document(&[
            ("First", StepStatus::Completed),
            ("Second", StepStatus::Pending),
        ]);
        let mut continuation = PlanContinuation::new();
        assert!(
            continuation
                .due(Some(&previous), Some("Beginning step two."), 5)
                .is_some()
        );
        let started = document(&[
            ("First", StepStatus::Completed),
            ("Second", StepStatus::InProgress),
        ]);
        assert!(
            continuation
                .due(Some(&started), Some("Step two is under way."), 5)
                .is_some()
        );
    }

    #[test]
    fn an_operator_question_with_no_work_in_the_turn_ends_the_turn() {
        let plan = document(&[("Second", StepStatus::Pending)]);
        let mut continuation = PlanContinuation::new();
        // Prior turns may have made progress calls; the turn-scoped count is
        // what gates the first reminder.
        assert_eq!(
            continuation.due_in_turn(Some(&plan), Some("I can clarify."), 40, 0, true),
            None
        );
        assert_eq!(continuation.last_decline(), Some("operator_question"));

        // Work in the turn keeps the continuation even on a question.
        let mut continuation = PlanContinuation::new();
        assert!(
            continuation
                .due_in_turn(Some(&plan), Some("I can clarify."), 40, 2, true)
                .is_some()
        );
    }

    #[test]
    fn an_operator_question_helper_sees_questions_and_not_imperatives() {
        for text in [
            "Can you finish the plan?",
            "what is left to do",
            "what are the remaining steps",
            "how do I run the checks",
            "which step failed",
            "What would you do next?",
            "Should we drop the failing step",
        ] {
            assert!(is_operator_question(text), "{text}");
        }
        for text in [
            "Finish the plan without waiting for me.",
            "Fix the build and run the tests.",
            "Continue with step two.",
            "However, keep going and finish the remaining steps.",
            "Whatever is left, implement it now.",
            "Explain why the build fails and fix it",
            "Tell me when done and keep going.",
            "What remains is step two; implement it now.",
            "Which tests fail is unknown; continue anyway.",
            "How the parser works is irrelevant; finish the plan.",
        ] {
            assert!(!is_operator_question(text), "{text}");
        }
    }

    #[test]
    fn a_deleted_unfinished_step_is_not_progress() {
        let previous = document(&[
            ("First", StepStatus::Pending),
            ("Second", StepStatus::Pending),
        ]);
        let mut continuation = PlanContinuation::new();
        assert!(
            continuation
                .due(Some(&previous), Some("Starting on step one."), 5)
                .is_some()
        );
        // The step is gone, not done: fewer unfinished steps is not progress.
        let deleted = document(&[("Second", StepStatus::Pending)]);
        assert_eq!(
            continuation.due(Some(&deleted), Some("Dropped the first step."), 5),
            None
        );
        assert_eq!(continuation.last_decline(), Some("no_progress"));
    }

    #[test]
    fn a_replaced_pending_step_is_not_progress() {
        let previous = document(&[("First", StepStatus::Pending)]);
        let mut continuation = PlanContinuation::new();
        assert!(
            continuation
                .due(Some(&previous), Some("Starting on step one."), 5)
                .is_some()
        );
        // A different step is in progress: the pending step was replaced, not
        // started.
        let replaced = document(&[("Second", StepStatus::InProgress)]);
        assert_eq!(
            continuation.due(Some(&replaced), Some("Replaced the first step."), 5),
            None
        );
        assert_eq!(continuation.last_decline(), Some("no_progress"));
    }

    #[test]
    fn an_unchanged_duplicate_step_is_not_progress() {
        let previous = document(&[
            ("Step", StepStatus::Completed),
            ("Step", StepStatus::Pending),
        ]);
        let mut continuation = PlanContinuation::new();
        assert!(
            continuation
                .due(Some(&previous), Some("Working on the step."), 5)
                .is_some()
        );
        // The same statuses on the same texts: nothing moved.
        assert_eq!(
            continuation.due(Some(&previous), Some("Still on the step."), 5),
            None
        );
        assert_eq!(continuation.last_decline(), Some("no_progress"));
    }

    #[test]
    fn a_completed_step_is_progress_even_when_a_step_is_added() {
        let previous = document(&[("First", StepStatus::InProgress)]);
        let mut continuation = PlanContinuation::new();
        assert!(
            continuation
                .due(Some(&previous), Some("Working on step one."), 5)
                .is_some()
        );
        let advanced = document(&[
            ("First", StepStatus::Completed),
            ("Second", StepStatus::Pending),
        ]);
        assert!(
            continuation
                .due(Some(&advanced), Some("Step one is done."), 5)
                .is_some()
        );
    }

    #[test]
    fn an_ordinary_blocker_clause_is_not_an_operator_blocker() {
        // The blocker clause names no operator decision, so the step is
        // ordinary engineering work.
        assert!(!declares_operator_blocker(
            "Blocked on upstream fix, assign to me"
        ));
        assert!(!declares_operator_blocker(
            "Waiting for CI, ping me when green"
        ));
        assert!(!declares_operator_blocker(
            "Blocked: fix the user login flow"
        ));
        assert!(!declares_operator_blocker(
            "Waiting on my test fixture to build"
        ));
    }

    #[tokio::test]
    async fn turn_progress_call_count_ignores_prior_turns() {
        let (session, turn_context) = super::super::tests::make_session_and_context().await;
        let user_msg = |text: &str| ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: text.to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };
        let exec_call = |id: &str| ResponseItem::FunctionCall {
            name: "exec_command".to_string(),
            namespace: None,
            arguments: "{}".to_string(),
            call_id: id.to_string(),
            id: None,
            status: None,
            encrypted_content: None,
            encrypted_function_args: None,
            internal_chat_message_metadata_passthrough: None,
        };
        session
            .record_conversation_items(
                &turn_context,
                turn_context.model_info(),
                &[
                    user_msg("Fix the build."),
                    exec_call("c1"),
                    exec_call("c2"),
                    user_msg("Wait, did we check why X failed?"),
                ],
            )
            .await;
        assert_eq!(session.external_tool_call_count().await, 2);
        assert_eq!(session.turn_progress_call_count().await, 0);
        // The one-pass snapshot answers the same questions at once.
        let (tool_calls, turn_progress_calls, newest) = session.turn_progress_snapshot().await;
        assert_eq!(tool_calls, 2);
        assert_eq!(turn_progress_calls, 0);
        assert_eq!(newest.as_deref(), Some("Wait, did we check why X failed?"));

        // A compaction summary appended after the operator question must not
        // mask the question.
        let summary: ResponseItem = crate::context::ContextualUserFragment::into(
            crate::context::CompactionSummary::new("Two steps remain."),
        );
        session
            .record_conversation_items(&turn_context, turn_context.model_info(), &[summary])
            .await;
        let (_, _, newest_after_compaction) = session.turn_progress_snapshot().await;
        assert_eq!(
            newest_after_compaction.as_deref(),
            Some("Wait, did we check why X failed?")
        );
    }

    #[test]
    fn an_operator_blocker_declines_without_new_tools() {
        let working = document(&[("Run the checks", StepStatus::Pending)]);
        let mut continuation = PlanContinuation::new();
        assert!(
            continuation
                .due(Some(&working), Some("Running the checks."), 5)
                .is_some()
        );

        // The model renamed the step to name an operator blocker instead of
        // working: no second reminder.
        let blocked = document(&[(
            "[pending] Blocked on an operator decision: which database to use",
            StepStatus::Pending,
        )]);
        assert_eq!(
            continuation.due(Some(&blocked), Some("Blocked on the operator."), 5),
            None
        );
        assert_eq!(continuation.last_decline(), Some("blocked_on_operator"));

        // Ordinary engineering wording is not an operator blocker.
        assert!(!declares_operator_blocker("Fix blocked requests"));
        assert!(!declares_operator_blocker(
            "Blocked: fix the flaky retry loop"
        ));
        assert!(declares_operator_blocker(
            "Blocked on an operator decision: which database to use"
        ));
        assert!(declares_operator_blocker(
            "[blocked] waiting for user approval"
        ));

        // A plan that declares the blocker before any reminder ends the turn
        // immediately when the turn itself made no progress calls.
        let mut fresh = PlanContinuation::new();
        assert_eq!(
            fresh.due_in_turn(Some(&blocked), Some("Blocked."), 0, 0, false),
            None
        );
        assert_eq!(fresh.last_decline(), Some("blocked_on_operator"));
    }

    #[test]
    fn engineering_blockers_naming_a_person_or_approval_are_not_operator_blockers() {
        // The work is named by the noun; nobody is asked to decide anything.
        for text in [
            "Blocked on the human verification bug",
            "Blocked on an operator precedence fix",
            "Waiting on the approval-service outage",
            "Awaiting clarification of the spec from the design doc",
            "Blocked on confirmation email delivery",
        ] {
            assert!(
                !declares_operator_blocker(text),
                "{text} is engineering work, not an operator decision"
            );
        }
        // Explicit decision wordings still count.
        for text in [
            "Blocked on operator approval",
            "Waiting for human confirmation",
            "Waiting for your input",
            "Blocked on user decision",
            "Awaiting your choice",
            "[blocked] waiting for user approval",
            "Blocked on an operator decision: which database to use",
            "Awaiting sign-off by the human",
            "Waiting on a response from the user",
            "Blocked on you to choose a database",
        ] {
            assert!(
                declares_operator_blocker(text),
                "{text} names an operator decision"
            );
        }
    }

    #[test]
    fn a_duplicate_completed_step_is_not_progress() {
        let pending = [(StepStatus::Pending, "Run the checks".to_string())];
        let in_progress = [(StepStatus::InProgress, "Run the checks".to_string())];
        // A second, Completed copy is added while the unfinished copy stays.
        let duplicated_pending = document(&[
            ("Run the checks", StepStatus::Pending),
            ("Run the checks", StepStatus::Completed),
        ]);
        let duplicated_in_progress = document(&[
            ("Run the checks", StepStatus::InProgress),
            ("Run the checks", StepStatus::Completed),
        ]);
        assert!(!plan_advanced(&pending, &duplicated_pending));
        assert!(!plan_advanced(&in_progress, &duplicated_in_progress));
        // A Completed copy added beside two still-unfinished copies: the
        // unfinished count did not drop and nothing started.
        let tripled = document(&[
            ("Run the checks", StepStatus::Pending),
            ("Run the checks", StepStatus::InProgress),
            ("Run the checks", StepStatus::Completed),
        ]);
        assert!(!plan_advanced(&pending, &tripled));

        // The unfinished copy actually finishing still counts.
        let done = document(&[("Run the checks", StepStatus::Completed)]);
        assert!(plan_advanced(&pending, &done));
        assert!(plan_advanced(&in_progress, &done));
        // Two unfinished copies, one of which finishes: the count drops.
        let twice = document(&[
            ("Run the checks", StepStatus::Completed),
            ("Run the checks", StepStatus::Completed),
        ]);
        assert!(plan_advanced(
            &[
                (StepStatus::Pending, "Run the checks".to_string()),
                (StepStatus::InProgress, "Run the checks".to_string()),
            ],
            &twice
        ));
    }

    #[test]
    fn a_decline_records_a_count_only_when_there_is_something_to_name() {
        assert_eq!(decline_count(Some(0), "no_progress"), None);
        assert_eq!(decline_count(Some(2), "no_progress"), Some("2".to_string()));
        // The plan could not be read: the end is real, the count is not known.
        assert_eq!(
            decline_count(None, "plan_unreadable"),
            Some("unknown".to_string())
        );
        assert_eq!(decline_count(None, "no_progress"), None);
    }

    #[tokio::test]
    async fn an_unreadable_plan_records_its_end_with_an_unknown_count() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("events.jsonl");
        record_decline_line(
            Some(path.clone()),
            PLAN_UNREADABLE,
            None,
            "",
            "turn-1",
            "/Users/kearm/permctl".to_string(),
        )
        .await;
        // Any other decline with an unreadable plan writes nothing.
        record_decline_line(
            Some(path.clone()),
            "no_progress",
            None,
            "",
            "turn-1",
            "/Users/kearm/permctl".to_string(),
        )
        .await;
        let text = std::fs::read_to_string(&path).expect("written");
        assert_eq!(text.lines().count(), 1, "{text}");
        let line: serde_json::Value =
            serde_json::from_str(text.lines().next().expect("one line")).expect("one json object");
        assert_eq!(line["outcome"], "decline");
        assert_eq!(line["action"], "plan_unreadable");
        assert!(
            line["detail"]
                .as_str()
                .unwrap()
                .contains("unfinished=unknown")
        );
        assert!(!line["detail"].as_str().unwrap().contains("error="));
    }

    #[tokio::test]
    async fn a_declined_provider_error_records_its_kind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("events.jsonl");
        record_decline_line(
            Some(path.clone()),
            "error_budget",
            Some(2),
            end_reason(&CodexErr::ServerOverloaded),
            "turn-1",
            "/Users/kearm/permctl".to_string(),
        )
        .await;
        let text = std::fs::read_to_string(&path).expect("written");
        let line: serde_json::Value =
            serde_json::from_str(text.lines().next().expect("one line")).expect("one json object");
        let detail = line["detail"].as_str().unwrap();
        assert_eq!(line["action"], "error_budget");
        assert!(detail.contains("unfinished=2"), "{detail}");
        assert!(
            detail.contains("error=turn_error:server_overloaded"),
            "{detail}"
        );
    }

    #[test]
    fn a_server_deadline_past_the_harness_maximum_ends_the_turn() {
        assert_eq!(
            decide_error_retry(None, Some(3), 0, Some(max_error_wait())),
            RetryDecision::Wait(max_error_wait())
        );
        assert_eq!(
            decide_error_retry(
                None,
                Some(3),
                0,
                Some(max_error_wait() + Duration::from_secs(1))
            ),
            RetryDecision::Decline("retry_too_far")
        );
        // So the longest a turn can ever be held is the count bound times the wait bound.
        assert_eq!(max_error_wait(), Duration::from_secs(60));
        assert_eq!(
            max_error_wait() * MAX_REMINDERS as u32,
            Duration::from_secs(60 * 32)
        );
    }
}
