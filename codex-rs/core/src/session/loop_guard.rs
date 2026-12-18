//! Detects and breaks intra-turn verification, polling, and narration spirals.
//!
//! A model that keeps issuing equivalent read-only/polling commands and getting
//! the same normalized result (ignoring volatile `Chunk ID:` / `Wall time:`
//! headers), alternates `sleep N; ...` with empty `write_stdin` polls, or
//! repeats the same completed-step commentary preamble across turns is not
//! making progress.
//!
//! The guard operates in two stages:
//! 1. **Steer**: inject one concise `<codex_loop_guard>` developer fragment
//!    naming the detected spiral and directing the model to use event-driven
//!    wait primitives (`gh-pr-wait`, `summon wait`, `gh event listen`), batch
//!    independent calls in parallel, and advance or conclude.
//! 2. **Stop**: if the model ignores steering and continues the same spiral
//!    without making progress, stop the turn cleanly with a warning.

use std::collections::HashMap;
use std::hash::Hasher;

use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::LocalShellAction;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::input_text;

/// Consecutive identical normalized call/result pairs before steering.
pub(crate) const STEER_IDENTICAL_TOOL_RESULTS: usize = 3;

/// Consecutive identical normalized call/result pairs before hard-stopping.
pub(crate) const STOP_IDENTICAL_TOOL_RESULTS: usize = 5;

/// Consecutive polling steps (empty `write_stdin` or `sleep`-polling
/// `exec_command`) before steering.
pub(crate) const STEER_POLL_STEPS: usize = 4;

/// Consecutive polling steps before hard-stopping.
pub(crate) const STOP_POLL_STEPS: usize = 10;

/// How many polling steps past the threshold may pass without a result.
///
/// The stop for a polling spiral waits for the result of the poll that
/// crossed the threshold, because a poll that returns payload is progress.
/// A spiral that produces no result at all still has to stop, so the streak
/// may pass the threshold by this many steps before the guard ends the turn.
const POLL_RESULT_GRACE: usize = 2;

/// Consecutive assistant preambles with the same normalized opening clause
/// before injecting a steering nudge.
pub(crate) const STEER_REPEATED_PREAMBLES: usize = 4;

/// Minimum steps between steering nudges so the guard never spams context.
const STEER_COOLDOWN_STEPS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LoopGuardAction {
    Steer(String),
    Stop(String),
}

impl LoopGuardAction {
    pub(crate) fn steering_item(guidance: &str) -> ResponseItem {
        ResponseItem::Message {
            id: None,
            role: "developer".to_string(),
            content: vec![input_text(format!(
                "<codex_loop_guard>\n{guidance}\n</codex_loop_guard>"
            ))],
            phase: None,
            encrypted_content: None,
            status: None,
            internal_chat_message_metadata_passthrough: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct NormalizedCall {
    name: String,
    normalized_args: String,
    is_poll: bool,
    is_mutating: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CompletedToolCall {
    name: String,
    normalized_args: String,
    output_hash: u64,
}

/// The kind of call a call id belongs to.
///
/// Call ids are scoped by output kind, not globally, so an id on its own does
/// not identify a call: the same id can name a function call and a custom
/// tool call in one turn, and a map keyed by the id alone resolves both of
/// them to the same call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CallKind {
    Function,
    Custom,
    LocalShell,
}

#[derive(Debug, Default)]
pub(crate) struct TurnLoopGuard {
    pending: HashMap<(CallKind, String), NormalizedCall>,
    last_completed: Option<CompletedToolCall>,
    identical_repeats: usize,
    poll_streak: usize,
    last_preamble: Option<String>,
    preamble_repeats: usize,
    steps_observed: usize,
    last_steer_step: Option<usize>,
    steered_for_identical: bool,
    steered_for_polls: bool,
    steering_delivered: bool,
}

impl TurnLoopGuard {
    pub(crate) fn observe<'a>(
        &mut self,
        items: impl IntoIterator<Item = &'a ResponseItem>,
    ) -> Option<LoopGuardAction> {
        let mut steer_candidate: Option<String> = None;
        let mut saw_step_item = false;

        for item in items {
            match item {
                ResponseItem::Message { role, content, .. } if role == "assistant" => {
                    saw_step_item = true;
                    if let Some(msg) = self.observe_assistant_message(content) {
                        steer_candidate.get_or_insert(msg);
                    }
                }
                ResponseItem::FunctionCall {
                    name,
                    arguments,
                    call_id,
                    ..
                } => {
                    saw_step_item = true;
                    match self.observe_call(
                        CallKind::Function,
                        Some(call_id.as_str()),
                        name,
                        arguments,
                    ) {
                        Some(LoopGuardAction::Stop(msg)) => {
                            return Some(LoopGuardAction::Stop(msg));
                        }
                        Some(LoopGuardAction::Steer(msg)) => {
                            steer_candidate.get_or_insert(msg);
                        }
                        None => {}
                    }
                }
                ResponseItem::CustomToolCall {
                    name,
                    input,
                    call_id,
                    ..
                } => {
                    saw_step_item = true;
                    match self.observe_call(CallKind::Custom, Some(call_id.as_str()), name, input) {
                        Some(LoopGuardAction::Stop(msg)) => {
                            return Some(LoopGuardAction::Stop(msg));
                        }
                        Some(LoopGuardAction::Steer(msg)) => {
                            steer_candidate.get_or_insert(msg);
                        }
                        None => {}
                    }
                }
                ResponseItem::LocalShellCall {
                    call_id,
                    action,
                    ..
                } => {
                    saw_step_item = true;
                    // A local-shell call is real work between the polling
                    // steps, so it breaks the poll streak, and a repeated
                    // local-shell command is a repetition the guard has to
                    // see. Its result arrives through the function output
                    // namespace, so the call is tracked under its own kind.
                    let (command, working_directory) = match action {
                        LocalShellAction::Exec(exec) => {
                            (exec.command.join(" "), exec.working_directory.clone())
                        }
                    };
                    let identity = match working_directory {
                        Some(directory) if !directory.trim().is_empty() => {
                            format!("{command} @ {}", directory.trim())
                        }
                        _ => command,
                    };
                    match self.observe_call(
                        CallKind::LocalShell,
                        call_id.as_deref(),
                        "local_shell",
                        &identity,
                    ) {
                        Some(LoopGuardAction::Stop(msg)) => {
                            return Some(LoopGuardAction::Stop(msg));
                        }
                        Some(LoopGuardAction::Steer(msg)) => {
                            steer_candidate.get_or_insert(msg);
                        }
                        None => {}
                    }
                }
                ResponseItem::FunctionCallOutput {
                    call_id: Some(call_id),
                    output,
                    ..
                } => match self.observe_output(CallKind::Function, call_id, &output.body) {
                    Some(LoopGuardAction::Stop(msg)) => return Some(LoopGuardAction::Stop(msg)),
                    Some(LoopGuardAction::Steer(msg)) => {
                        steer_candidate.get_or_insert(msg);
                    }
                    None => {}
                },
                ResponseItem::CustomToolCallOutput {
                    call_id, output, ..
                } => match self.observe_output(CallKind::Custom, call_id.as_str(), &output.body) {
                    Some(LoopGuardAction::Stop(msg)) => return Some(LoopGuardAction::Stop(msg)),
                    Some(LoopGuardAction::Steer(msg)) => {
                        steer_candidate.get_or_insert(msg);
                    }
                    None => {}
                },
                _ => {}
            }
        }

        if saw_step_item {
            self.steps_observed = self.steps_observed.saturating_add(1);
        }

        if let Some(msg) = steer_candidate {
            let cooling_down = self.last_steer_step.is_some_and(|prev| {
                self.steps_observed.saturating_sub(prev) < STEER_COOLDOWN_STEPS
            });
            if !cooling_down {
                self.last_steer_step = Some(self.steps_observed);
                // The guidance reached the model, so a later stop can rely on
                // it having been given a chance to act on the guidance. A
                // candidate the cooldown suppressed is not delivered.
                self.steering_delivered = true;
                return Some(LoopGuardAction::Steer(msg));
            }
        }
        None
    }

    fn observe_assistant_message(&mut self, content: &[ContentItem]) -> Option<String> {
        let text = content.iter().find_map(|part| match part {
            ContentItem::OutputText { text, .. } | ContentItem::InputText { text }
                if !text.trim().is_empty() =>
            {
                Some(text.as_str())
            }
            _ => None,
        })?;
        let preamble = normalize_preamble(text);
        if preamble.len() < 16 {
            return None;
        }
        if self.last_preamble.as_deref() == Some(preamble.as_str()) {
            self.preamble_repeats = self.preamble_repeats.saturating_add(1);
        } else {
            self.last_preamble = Some(preamble);
            self.preamble_repeats = 1;
        }
        if self.preamble_repeats >= STEER_REPEATED_PREAMBLES {
            let count = self.preamble_repeats;
            // Reset so the next trigger requires another full streak after cooldown.
            self.preamble_repeats = 0;
            return Some(format!(
                "Repeated narration detected: the same opening status preamble appeared {count} times in a row. Stop restating completed work, do not re-run read-only checks whose results are already recorded, batch any remaining independent inspections in parallel, and move directly to the next unfinished step or final answer."
            ));
        }
        None
    }

    fn observe_call(
        &mut self,
        kind: CallKind,
        call_id: Option<&str>,
        name: &str,
        args: &str,
    ) -> Option<LoopGuardAction> {
        let normalized = classify_call(name, args);
        if normalized.is_mutating {
            self.poll_streak = 0;
            self.identical_repeats = 0;
            self.last_completed = None;
            self.steered_for_identical = false;
            self.steered_for_polls = false;
            self.steering_delivered = false;
        } else if normalized.is_poll {
            // The call is tracked before the streak is judged, because the
            // result decides whether the poll made progress: a poll that
            // returns payload restarts the streak instead of ending the turn.
            if let Some(call_id) = call_id {
                self.pending.insert((kind, call_id.to_string()), normalized.clone());
            }
            self.poll_streak = self.poll_streak.saturating_add(1);
            if self.poll_streak >= STEER_POLL_STEPS && !self.steered_for_polls {
                self.steered_for_polls = true;
                return Some(LoopGuardAction::Steer(format!(
                    "Polling spiral detected ({} consecutive poll/sleep steps). Stop hand-rolling sleep + status or empty write_stdin loops. Use blocking/event-driven wait primitives (`gh-pr-wait`, `summon wait`, `gh event listen`) once, or batch independent checks in parallel and advance to the next step.",
                    self.poll_streak
                )));
            }
            // The stop waits for the result of the poll that crossed the
            // threshold, because a poll that returns payload is progress. A
            // spiral that produces no result at all still stops, one grace
            // step past the threshold.
            if self.poll_streak >= STOP_POLL_STEPS + POLL_RESULT_GRACE && self.steering_delivered {
                return Some(LoopGuardAction::Stop(format!(
                    "Stopped an intra-turn polling spiral: {} consecutive sleep/status/write_stdin poll steps without progress.",
                    self.poll_streak
                )));
            }
        } else {
            self.poll_streak = 0;
            self.steered_for_polls = false;
        }

        if let Some(call_id) = call_id {
            self.pending.insert((kind, call_id.to_string()), normalized);
        }
        None
    }

    fn observe_output(
        &mut self,
        kind: CallKind,
        call_id: &str,
        output: &FunctionCallOutputBody,
    ) -> Option<LoopGuardAction> {
        let mut call = self.pending.remove(&(kind, call_id.to_string()));
        if call.is_none() && kind == CallKind::Function {
            // A local-shell call reports its result through the function
            // output namespace, so the result is found under that kind too.
            call = self
                .pending
                .remove(&(CallKind::LocalShell, call_id.to_string()));
        }
        let Some(call) = call else {
            return None;
        };
        if call.name == "write_stdin" && call.is_poll {
            // An empty poll that returns payload is progress: a command that
            // is still producing output is not an empty polling loop, so the
            // streak restarts instead of reaching the stop threshold. An empty
            // poll contributes no completed result to compare.
            if poll_output_has_payload(output) {
                self.poll_streak = 0;
                self.steered_for_polls = false;
                self.steering_delivered = false;
            } else if self.poll_streak >= STOP_POLL_STEPS {
                if !self.steering_delivered {
                    // The polling guidance has to reach the model before the
                    // turn ends, the same rule as the identical-result stop.
                    self.steered_for_polls = true;
                    return Some(LoopGuardAction::Steer(format!(
                        "Polling spiral detected: {} consecutive sleep/status/write_stdin poll steps without progress. Stop the polling loop, wait for the pending result with a blocking or event-driven wait, and advance to the next unfinished step.",
                        self.poll_streak
                    )));
                }
                return Some(LoopGuardAction::Stop(format!(
                    "Stopped an intra-turn polling spiral: {} consecutive sleep/status/write_stdin poll steps without progress.",
                    self.poll_streak
                )));
            }
            return None;
        }
        if call.is_poll {
            // A poll that returns payload made progress, so the streak
            // restarts. The identical-result detection below still runs: a
            // repeated poll command is the repetition this guard is for.
            if poll_output_has_payload(output) {
                self.poll_streak = 0;
                self.steered_for_polls = false;
                self.steering_delivered = false;
            } else if self.poll_streak >= STOP_POLL_STEPS {
                if !self.steering_delivered {
                    self.steered_for_polls = true;
                    return Some(LoopGuardAction::Steer(format!(
                        "Polling spiral detected: {} consecutive sleep/status/write_stdin poll steps without progress. Stop the polling loop, wait for the pending result with a blocking or event-driven wait, and advance to the next unfinished step.",
                        self.poll_streak
                    )));
                }
                return Some(LoopGuardAction::Stop(format!(
                    "Stopped an intra-turn polling spiral: {} consecutive sleep/status/write_stdin poll steps without progress.",
                    self.poll_streak
                )));
            }
        }
        if call.is_mutating {
            return None;
        }
        let output_hash = hash_normalized_output(output);
        let completed = CompletedToolCall {
            name: call.name.clone(),
            normalized_args: call.normalized_args,
            output_hash,
        };
        if self.last_completed.as_ref() == Some(&completed) {
            self.identical_repeats = self.identical_repeats.saturating_add(1);
        } else {
            self.identical_repeats = 1;
            self.steered_for_identical = false;
            // A changed result starts a new streak, so guidance delivered for
            // the previous streak does not carry over.
            self.steering_delivered = false;
            self.last_completed = Some(completed);
        }
        if self.identical_repeats >= STOP_IDENTICAL_TOOL_RESULTS {
            if !self.steering_delivered {
                // The redundancy guidance was detected but never delivered, so
                // stopping here would end the turn before the model can act
                // on it. Deliver the guidance first; the repetition after the
                // guidance stops the turn.
                self.steered_for_identical = true;
                return Some(LoopGuardAction::Steer(format!(
                    "Redundant verification detected: {} returned the same normalized result {} times in a row. Do not re-run identical read-only commands when nothing changed; use the recorded findings, batch independent checks in parallel, and advance to the next unfinished step or synthesize the final answer.",
                    call.name, self.identical_repeats
                )));
            }
            return Some(LoopGuardAction::Stop(format!(
                "Stopped an intra-turn verification loop: {} returned the same normalized result {} times in a row.",
                call.name, self.identical_repeats
            )));
        }
        if self.identical_repeats >= STEER_IDENTICAL_TOOL_RESULTS && !self.steered_for_identical {
            self.steered_for_identical = true;
            return Some(LoopGuardAction::Steer(format!(
                "Redundant verification detected: {} returned the same normalized result {} times in a row. Do not re-run identical read-only commands when nothing changed; use the recorded findings, batch independent checks in parallel, and advance to the next unfinished step or synthesize the final answer.",
                call.name, self.identical_repeats
            )));
        }
        None
    }
}

fn classify_call(name: &str, args: &str) -> NormalizedCall {
    if name == "apply_patch" || name == "update_plan" {
        return NormalizedCall {
            name: name.to_string(),
            normalized_args: args.to_string(),
            is_poll: false,
            is_mutating: true,
        };
    }
    if name == "write_stdin" {
        let empty = is_empty_write_stdin_args(args);
        return NormalizedCall {
            name: name.to_string(),
            normalized_args: if empty {
                "empty_poll".to_string()
            } else {
                args.to_string()
            },
            is_poll: empty,
            is_mutating: !empty,
        };
    }
    if name == "exec_command" {
        let cmd = extract_exec_cmd(args);
        let is_mutating = is_mutating_shell_cmd(&cmd);
        let is_poll = !is_mutating && is_polling_shell_cmd(&cmd);
        let normalized_args = normalize_shell_cmd(&cmd);
        // The execution context belongs to the call identity: the same
        // command in two different directories is two different calls, and
        // collapsing them would stop a turn that is inspecting independent
        // trees.
        let normalized_args = match extract_exec_workdir(args) {
            Some(workdir) if !workdir.trim().is_empty() => {
                format!("{normalized_args} @ {}", workdir.trim())
            }
            _ => normalized_args,
        };
        return NormalizedCall {
            name: name.to_string(),
            normalized_args,
            is_poll,
            is_mutating,
        };
    }
    NormalizedCall {
        name: name.to_string(),
        normalized_args: args.to_string(),
        is_poll: false,
        is_mutating: false,
    }
}

fn is_empty_write_stdin_args(args: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(args) else {
        return false;
    };
    match parsed.get("chars") {
        None => true,
        Some(serde_json::Value::String(chars)) => chars.trim().is_empty(),
        Some(_) => false,
    }
}

fn extract_exec_workdir(raw_args: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(raw_args)
        .ok()
        .and_then(|parsed| {
            parsed
                .get("workdir")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        })
}

fn extract_exec_cmd(raw_args: &str) -> String {
    serde_json::from_str::<serde_json::Value>(raw_args)
        .ok()
        .and_then(|v| v.get("cmd").and_then(|c| c.as_str()).map(str::to_string))
        .unwrap_or_else(|| raw_args.to_string())
}

fn normalize_shell_cmd(cmd: &str) -> String {
    let collapsed = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    strip_leading_sleep(&collapsed).to_string()
}

fn strip_leading_sleep(cmd: &str) -> &str {
    let trimmed = cmd.trim_start();
    let Some(rest) = trimmed.strip_prefix("sleep ") else {
        return trimmed;
    };
    let rest = rest.trim_start();
    let after_num = rest.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == 's');
    let after_num = after_num.trim_start();
    if let Some(next) = after_num.strip_prefix(';') {
        next.trim_start()
    } else if let Some(next) = after_num.strip_prefix("&&") {
        next.trim_start()
    } else {
        trimmed
    }
}

fn is_polling_shell_cmd(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    let trimmed = lower.trim();
    let is_bare_sleep = trimmed.starts_with("sleep ")
        && trimmed.strip_prefix("sleep ").is_some_and(|rest| {
            let rest = rest.trim();
            !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.' || c == 's')
        });
    let is_sleep_poll = lower.contains("sleep ")
        && (lower.contains("gh pr view")
            || lower.contains("summon status")
            || lower.contains("status.json")
            || lower.contains("openrabbit")
            || lower.contains("gh api"));
    is_sleep_poll || is_bare_sleep
}

fn is_mutating_shell_cmd(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    [
        "git commit",
        "git push",
        "git merge",
        "git rebase",
        "git add ",
        "gh pr merge",
        "gh-pr-create",
        "gh pr create",
        "gh pr close",
        "gh pr comment",
        "cargo test",
        "pytest",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn normalize_preamble(text: &str) -> String {
    let first_sentence = text
        .split(['.', '!', '?', '\n'])
        .next()
        .unwrap_or(text)
        .trim();
    let mut out = String::with_capacity(first_sentence.len().min(80));
    let mut prev_space = true;
    for ch in first_sentence.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
        if out.len() >= 72 {
            break;
        }
    }
    let trimmed = out.trim();
    // Collapse minor synonym drift ("complete"/"done", "the history rewrite"/"the rewrite").
    trimmed
        .replace("the history rewrite is complete", "history rewrite done")
        .replace("the history rewrite is done", "history rewrite done")
        .replace("the rewrite is complete", "history rewrite done")
        .replace("the rewrite is done", "history rewrite done")
}

fn is_volatile_exec_header_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("Chunk ID:")
        || trimmed.starts_with("Wall time:")
        || trimmed.starts_with("Process running with session ID")
        || trimmed.starts_with("Original token count:")
}

/// The execution wrapper lines a tool result carries.
///
/// A successful result carries the chunk id, the wall time and the process
/// state even when the command produced no output, so those lines are not
/// payload. Only the lines in front of the `Output:` marker are wrapper
/// lines: a payload line that reads like a header is payload.
fn is_exec_wrapper_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("Chunk ID:")
        || trimmed.starts_with("Wall time:")
        || trimmed.starts_with("Process exited with code")
        || trimmed.starts_with("Process running with session ID")
        || trimmed.starts_with("Original token count:")
}

fn text_has_payload(text: &str) -> bool {
    let mut in_payload = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("Output:") {
            in_payload = true;
            continue;
        }
        if !in_payload && is_exec_wrapper_line(trimmed) {
            continue;
        }
        return true;
    }
    false
}

/// Whether a poll returned payload, which means the command is still
/// producing output rather than sitting in an empty polling loop.
fn poll_output_has_payload(output: &FunctionCallOutputBody) -> bool {
    match output {
        FunctionCallOutputBody::Text(text) => text_has_payload(text),
        FunctionCallOutputBody::ContentItems(items) => items.iter().any(|item| {
            match item {
                codex_protocol::models::FunctionCallOutputContentItem::InputText { text } => {
                    text_has_payload(text)
                }
                _ => true,
            }
        }),
    }
}

fn hash_normalized_output(output: &FunctionCallOutputBody) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match output {
        FunctionCallOutputBody::Text(text) => hash_stable_lines(&mut hasher, text),
        FunctionCallOutputBody::ContentItems(items) => {
            for item in items {
                if let codex_protocol::models::FunctionCallOutputContentItem::InputText { text } =
                    item
                {
                    hash_stable_lines(&mut hasher, text);
                }
            }
        }
    }
    hasher.finish()
}

fn hash_stable_lines(hasher: &mut std::collections::hash_map::DefaultHasher, text: &str) {
    for line in text.lines() {
        if is_volatile_exec_header_line(line) {
            continue;
        }
        hasher.write(line.as_bytes());
        hasher.write_u8(b'\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::models::FunctionCallOutputPayload;
    use pretty_assertions::assert_eq;

    fn call(id: &str, name: &str, args: &str) -> ResponseItem {
        ResponseItem::FunctionCall {
            status: None,
            encrypted_content: None,
            id: None,
            name: name.to_string(),
            namespace: None,
            arguments: args.to_string(),
            call_id: id.to_string(),
            encrypted_function_args: None,
            internal_chat_message_metadata_passthrough: None,
        }
    }

    fn output(id: &str, text: &str) -> ResponseItem {
        ResponseItem::FunctionCallOutput {
            id: None,
            call_id: Some(id.to_string()),
            name: None,
            namespace: None,
            output: FunctionCallOutputPayload::from_text(text.to_string()),
            internal_chat_message_metadata_passthrough: None,
        }
    }

    fn assistant_msg(text: &str) -> ResponseItem {
        ResponseItem::Message {
            id: None,
            role: "assistant".to_string(),
            content: vec![ContentItem::OutputText {
                text: text.to_string(),
                annotations: None,
                logprobs: None,
            }],
            phase: None,
            encrypted_content: None,
            status: None,
            internal_chat_message_metadata_passthrough: None,
        }
    }

    #[test]
    fn identical_exec_command_ignores_volatile_chunk_and_wall_time_headers() {
        let mut guard = TurnLoopGuard::default();
        for index in 0..STOP_IDENTICAL_TOOL_RESULTS {
            let c = call(
                &format!("c{index}"),
                "exec_command",
                r#"{"cmd":"git status --short"}"#,
            );
            let o = output(
                &format!("c{index}"),
                &format!(
                    "Chunk ID: {:06x}\nWall time: 0.{index:04} seconds\nProcess exited with code 0\nOutput:\nclean\n",
                    index + 100
                ),
            );
            let action = guard.observe([&c, &o]);
            if index + 1 == STEER_IDENTICAL_TOOL_RESULTS {
                assert!(matches!(action, Some(LoopGuardAction::Steer(_))));
            } else if index + 1 == STOP_IDENTICAL_TOOL_RESULTS {
                assert!(matches!(action, Some(LoopGuardAction::Stop(_))));
            } else {
                assert_eq!(action, None);
            }
        }
    }

    #[test]
    fn sleep_prefix_differences_still_match_same_poll_command() {
        let mut guard = TurnLoopGuard::default();
        let sleeps = [30, 60, 90];
        let mut saw_steer = false;
        for (index, secs) in sleeps.iter().enumerate() {
            let c = call(
                &format!("c{index}"),
                "exec_command",
                &format!(r#"{{"cmd":"sleep {secs}; gh pr view 47 --json state"}}"#),
            );
            let o = output(
                &format!("c{index}"),
                &format!("Chunk ID: a{index}\nWall time: {secs}.0 seconds\nOutput:\nOPEN\n"),
            );
            if matches!(guard.observe([&c, &o]), Some(LoopGuardAction::Steer(_))) {
                saw_steer = true;
            }
        }
        assert!(saw_steer, "repeated sleep+gh pr view must steer");
    }

    #[test]
    fn alternating_sleep_exec_and_empty_write_stdin_triggers_poll_guard() {
        let mut guard = TurnLoopGuard::default();
        let mut saw_steer = false;
        let mut saw_stop = false;
        for step in 0..6 {
            let sleep_call = call(
                &format!("e{step}"),
                "exec_command",
                r#"{"cmd":"sleep 60; gh pr view 47"}"#,
            );
            let poll_call = call(
                &format!("w{step}"),
                "write_stdin",
                r#"{"session_id":123,"chars":"","yield_time_ms":30000}"#,
            );
            for item in [&sleep_call, &poll_call] {
                match guard.observe([item]) {
                    Some(LoopGuardAction::Steer(_)) => saw_steer = true,
                    Some(LoopGuardAction::Stop(_)) => saw_stop = true,
                    None => {}
                }
            }
        }
        assert!(saw_steer, "alternating sleep+write_stdin must steer");
        assert!(saw_stop, "sustained alternating poll spiral must stop");
    }

    #[test]
    fn repeated_assistant_preamble_steers_without_hard_stopping() {
        let mut guard = TurnLoopGuard::default();
        let msgs = [
            "The history rewrite is complete and verified. Checking A.",
            "The history rewrite is done and verified. Checking B.",
            "The rewrite is done and verified. Checking C.",
            "The history rewrite is complete and verified. Checking D.",
        ];
        let mut saw_steer = false;
        for msg in msgs {
            let item = assistant_msg(msg);
            match guard.observe([&item]) {
                Some(LoopGuardAction::Steer(text)) => {
                    assert!(text.contains("Repeated narration detected"));
                    saw_steer = true;
                }
                Some(LoopGuardAction::Stop(_)) => {
                    panic!("repeated preamble should steer, not hard-stop")
                }
                None => {}
            }
        }
        assert!(saw_steer);
    }

    #[test]
    fn mutating_call_resets_poll_and_repeat_counters() {
        let mut guard = TurnLoopGuard::default();
        for index in 0..STEER_POLL_STEPS - 1 {
            let poll = call(
                &format!("w{index}"),
                "write_stdin",
                r#"{"session_id":1,"chars":""}"#,
            );
            assert_eq!(guard.observe([&poll]), None);
        }
        let patch = call("p1", "apply_patch", "*** Begin Patch");
        assert_eq!(guard.observe([&patch]), None);
        let poll = call("w_after", "write_stdin", r#"{"session_id":1,"chars":""}"#);
        assert_eq!(guard.observe([&poll]), None);
    }

    #[test]
    fn changing_result_breaks_the_repeat_sequence() {
        let mut guard = TurnLoopGuard::default();
        for index in 0..STOP_IDENTICAL_TOOL_RESULTS {
            let c = call(&format!("c{index}"), "exec_command", r#"{"cmd":"pwd"}"#);
            let o = output(&format!("c{index}"), &format!("output {index}"));
            assert_eq!(guard.observe([&c, &o]), None);
        }
    }

    #[test]
    fn exec_command_identity_includes_the_working_directory() {
        // The same command in two different directories is two different
        // calls, and collapsing them would stop a turn that is inspecting
        // independent trees.
        let first = classify_call(
            "exec_command",
            r#"{"cmd":"git status --short","workdir":"/repo/one"}"#,
        );
        let second = classify_call(
            "exec_command",
            r#"{"cmd":"git status --short","workdir":"/repo/two"}"#,
        );
        assert_ne!(first.normalized_args, second.normalized_args);
    }

    #[test]
    fn the_guard_delivers_guidance_before_it_stops_the_turn() {
        // A turn must not end before the redundancy guidance reaches the
        // model, so the first stop threshold delivers the guidance.
        let mut guard = TurnLoopGuard::default();
        let mut items = Vec::new();
        for index in 0..STOP_IDENTICAL_TOOL_RESULTS {
            items.push(call(
                &format!("c{index}"),
                "exec_command",
                r#"{"cmd":"git status --short"}"#,
            ));
            items.push(output(&format!("c{index}"), "the same result"));
        }
        let action = guard.observe(items.iter());
        assert!(
            matches!(action, Some(LoopGuardAction::Steer(_))),
            "expected steering before the stop, got {action:?}"
        );
    }
}
