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

use super::session::Session;
use super::turn_context::TurnContext;
use crate::plan_store::PlanDocument;
use codex_protocol::config_types::ModeKind;
use codex_protocol::models::ResponseItem;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::protocol::SessionSource;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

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
fn append_telemetry(path: &Path, reminders: usize, unfinished: usize, turn_id: &str) {
    // `create(true)` makes the file, not its directory; on a machine where
    // nothing else has written to the sink yet, every record would be lost.
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let line = serde_json::json!({
        "at": chrono::Utc::now().to_rfc3339(),
        "guard": "turn-continuation",
        "outcome": "continue",
        "action": "turn",
        "detail": format!("reminders={reminders} unfinished={unfinished} turn={turn_id}"),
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

/// Record a continuation in the sink the guards also write to.
fn record_continuation(reminders: usize, unfinished: usize, turn_id: &str) {
    let path = std::env::var_os("PERMIT_EVENTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let mut path = match std::env::var_os("HOME") {
                Some(home) => PathBuf::from(home),
                None => PathBuf::from("/"),
            };
            path.push(".local/state/permctl/events.jsonl");
            path
        });
    append_telemetry(&path, reminders, unfinished, turn_id);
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
    if !turn_context.config.update_plan_enabled
        || turn_context.mode() == ModeKind::Plan
        || matches!(turn_context.session_source, SessionSource::Internal(_))
        || sess.work_budget().is_exhausted()
    {
        return None;
    }
    let plan = match crate::plan_store::load_plan(&turn_context.config.codex_home, sess.thread_id())
    {
        Ok(plan) => plan,
        Err(err) => {
            // Not the same as "no plan": the allowance issued so far in this
            // turn stands, so a transient read error cannot reset it.
            tracing::warn!(
                thread_id = %sess.thread_id(),
                error = %err,
                "failed to load the stored plan document before ending the turn"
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
    let body = state.due(plan.as_ref(), last_message, tool_calls)?;
    record_continuation(
        state.reminders(),
        plan.as_ref().map_or(0, unfinished_count),
        &turn_context.sub_id,
    );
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
            // Only an increase is progress. The count is over the whole
            // history, which a compaction replaces, so a drop means nothing
            // ran.
            let tools_ran = tool_calls > self.tool_calls_at_last_reminder;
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
}
