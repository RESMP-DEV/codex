use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookOutputEntry;
use codex_protocol::protocol::HookOutputEntryKind;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use serde_json::Value;

use super::common;
use crate::engine::ClaudeHooksEngine;
use crate::engine::ConfiguredHandler;
use crate::engine::HandlerRunResult;
use crate::engine::dispatcher;
use crate::engine::output_parser;
use crate::output_spill::AdditionalContext;
use crate::schema::PostToolUseCommandInput;
use crate::schema::SubagentCommandInputFields;

#[derive(Debug, Clone)]
pub struct PostToolUseRequest {
    pub session_id: ThreadId,
    pub turn_id: String,
    pub subagent: Option<common::SubagentHookContext>,
    pub cwd: AbsolutePathBuf,
    /// Original local execution cwd for hook stdin. Remote commands leave this
    /// unset to retain the host cwd. The hook process still runs in `cwd`.
    pub tool_cwd: Option<PathUri>,
    pub tool_target_is_remote: Option<bool>,
    pub transcript_path: Option<PathBuf>,
    pub model: String,
    pub permission_mode: String,
    pub tool_name: String,
    pub matcher_aliases: Vec<String>,
    pub tool_use_id: String,
    pub parent_tool_use_id: Option<String>,
    pub tool_input: Value,
    pub tool_response: Value,
}

#[derive(Debug)]
pub struct PostToolUseOutcome {
    pub hook_events: Vec<HookCompletedEvent>,
    pub should_block: bool,
    pub additional_contexts: Vec<crate::HookContext>,
    pub feedback_message: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct PostToolUseHandlerData {
    should_block: bool,
    additional_contexts_for_model: Vec<AdditionalContext>,
    feedback_messages_for_model: Vec<String>,
}

pub(crate) fn preview(
    handlers: &[ConfiguredHandler],
    request: &PostToolUseRequest,
) -> Vec<HookRunSummary> {
    let matcher_inputs = common::matcher_inputs(&request.tool_name, &request.matcher_aliases);
    dispatcher::select_handlers_for_matcher_inputs(
        handlers,
        HookEventName::PostToolUse,
        &matcher_inputs,
    )
    .into_iter()
    .map(|handler| {
        common::hook_run_for_tool_use(dispatcher::running_summary(&handler), &request.tool_use_id)
    })
    .collect()
}

pub(crate) async fn run(
    engine: &ClaudeHooksEngine,
    request: PostToolUseRequest,
) -> PostToolUseOutcome {
    let matcher_inputs = common::matcher_inputs(&request.tool_name, &request.matcher_aliases);
    let matched = dispatcher::select_handlers_for_matcher_inputs(
        &engine.handlers,
        HookEventName::PostToolUse,
        &matcher_inputs,
    );
    if matched.is_empty() {
        return PostToolUseOutcome {
            hook_events: Vec::new(),
            should_block: false,
            additional_contexts: Vec::new(),
            feedback_message: None,
        };
    }

    let input = match command_input(&request) {
        Ok(input) => input,
        Err(error) => {
            let hook_events = common::serialization_failure_hook_events_for_tool_use(
                matched,
                Some(request.turn_id.clone()),
                format!("failed to serialize post tool use hook input: {error}"),
                &request.tool_use_id,
            );
            return serialization_failure_outcome(hook_events);
        }
    };

    let results = dispatcher::execute_handlers(
        engine,
        matched,
        &input,
        request.cwd.as_path(),
        Some(request.turn_id.clone()),
        parse_completed,
    )
    .await;

    let additional_contexts = common::flatten_additional_contexts(
        results
            .iter()
            .map(|result| result.data.additional_contexts_for_model.as_slice()),
    );
    let additional_contexts = engine
        .command_runtime
        .output_spiller()
        .maybe_spill_additional_contexts(additional_contexts)
        .await;
    let should_block = results.iter().any(|result| result.data.should_block);
    let feedback_message = common::join_text_chunks(
        results
            .iter()
            .flat_map(|result| result.data.feedback_messages_for_model.clone())
            .collect(),
    );

    PostToolUseOutcome {
        hook_events: results
            .into_iter()
            .map(|result| {
                common::hook_completed_for_tool_use(result.completed, &request.tool_use_id)
            })
            .collect(),
        should_block,
        additional_contexts,
        feedback_message,
    }
}

/// Serializes command stdin for a selected `PostToolUse` hook.
///
/// Handler selection may include internal matcher aliases, but hook stdin keeps
/// the canonical `tool_name` for logs and for consumers that pair pre/post
/// events across processes. Shell-like tools pass `{ "command": ... }` as
/// `tool_input`; MCP tools pass their resolved JSON arguments.
fn command_input(request: &PostToolUseRequest) -> Result<Value, serde_json::Error> {
    let subagent = SubagentCommandInputFields::from(request.subagent.as_ref());
    let affected_files = extract_affected_files(&request.tool_name, &request.tool_input);
    serde_json::to_value(PostToolUseCommandInput {
        session_id: request.session_id.to_string(),
        turn_id: request.turn_id.clone(),
        agent_id: subagent.agent_id,
        agent_type: subagent.agent_type,
        transcript_path: crate::schema::NullableString::from_path(request.transcript_path.clone()),
        workspace_roots: None,
        cwd: common::command_input_cwd(request.cwd.as_ref(), request.tool_cwd.as_ref()),
        tool_target_is_remote: request.tool_target_is_remote,
        hook_event_name: "PostToolUse".to_string(),
        model: request.model.clone(),
        permission_mode: request.permission_mode.clone(),
        tool_name: request.tool_name.clone(),
        tool_input: request.tool_input.clone(),
        tool_response: request.tool_response.clone(),
        tool_use_id: request.tool_use_id.clone(),
        affected_files,
        parent_tool_use_id: request.parent_tool_use_id.clone(),
        workspace_cwd: request
            .parent_tool_use_id
            .as_ref()
            .map(|_| request.cwd.display().to_string()),
    })
}

/// Tool names whose inputs always describe writes to the paths they name.
const WRITE_TOOL_NAMES: &[&str] = &["apply_patch", "Edit", "MultiEdit", "NotebookEdit", "Write"];

/// Leading verbs that mark a mutating tool. MCP tool names carry the server and
/// the tool in `mcp__<server>__<tool>` segments, so the verb is read from the
/// final segment, as in `mcp__filesystem__write_file`.
const WRITE_TOOL_VERBS: &[&str] = &[
    "append", "apply", "create", "delete", "edit", "insert", "modify", "move", "patch", "remove",
    "rename", "replace", "save", "update", "write",
];

/// Input keys that carry the content for the paths an input names. Their
/// presence means the input describes a write even when the tool name does not
/// say so.
const WRITE_PAYLOAD_KEYS: &[&str] = &[
    "body",
    "content",
    "contents",
    "edits",
    "new_content",
    "new_str",
    "new_string",
    "new_text",
    "old_str",
    "old_string",
    "replacement",
    "replacements",
];

/// Git diff header lines that can sit between a file's `diff --git` line and its
/// `---`/`+++` pair. An empty file has no hunk header, so these lines are the
/// only evidence that the pair starts a file header.
const DIFF_HEADER_PREFIXES: &[&str] = &["deleted file mode ", "index ", "new file mode "];

/// Extract file paths affected by a tool call from its input JSON.
///
/// Only an input that describes a write or a patch contributes paths, so a
/// read-only tool that names a file, such as `mcp__filesystem__read_file`, never
/// reports that file as affected. [`tool_input_describes_write`] decides whether
/// an input describes a write.
///
/// Handles common tool input shapes:
/// - `{ "file_path": "..." }` or `{ "path": "..." }` — direct file tools
/// - `{ "patch": "--- a/foo\n+++ b/foo\n..." }` — unified diff tools
/// - `{ "command": "*** Begin Patch\n*** Update File: foo\n..." }` — `apply_patch`
fn extract_affected_files(tool_name: &str, tool_input: &Value) -> Option<Vec<String>> {
    let obj = tool_input.as_object()?;
    let mut files: Vec<String> = Vec::new();

    // Direct file path fields, but only when the input describes a write.
    if tool_input_describes_write(tool_name, obj) {
        for key in ["file_path", "path", "filePath"] {
            if let Some(Value::String(p)) = obj.get(key)
                && !p.is_empty()
            {
                files.push(p.clone());
            }
        }
    }

    // Unified diff content — extract paths from --- / +++ headers.
    for key in ["patch", "diff"] {
        if let Some(Value::String(text)) = obj.get(key) {
            let lines = text.lines().collect::<Vec<_>>();
            for (index, pair) in lines.windows(2).enumerate() {
                let Some(old_path) = pair[0].strip_prefix("--- ") else {
                    continue;
                };
                let Some(new_path) = pair[1].strip_prefix("+++ ") else {
                    continue;
                };
                let old_path = old_path
                    .split_once('\t')
                    .map_or(old_path, |(path, _)| path)
                    .trim();
                let new_path = new_path
                    .split_once('\t')
                    .map_or(new_path, |(path, _)| path)
                    .trim();
                let has_standard_prefix = (old_path == "/dev/null" || old_path.starts_with("a/"))
                    && (new_path == "/dev/null" || new_path.starts_with("b/"));
                let has_header_boundary = index == 0
                    || lines[index - 1].starts_with("diff --git ")
                    || lines[index - 1].starts_with("+++ b/")
                    || lines[index - 1].starts_with("+++ /dev/null")
                    || DIFF_HEADER_PREFIXES
                        .iter()
                        .any(|prefix| lines[index - 1].starts_with(prefix))
                    || lines
                        .get(index + 2)
                        .is_some_and(|line| line.starts_with("@@"));
                if !has_standard_prefix || !has_header_boundary {
                    continue;
                }
                for path in [old_path, new_path] {
                    let path = path
                        .strip_prefix("a/")
                        .or_else(|| path.strip_prefix("b/"))
                        .unwrap_or(path);
                    if path != "/dev/null" && !path.is_empty() {
                        files.push(path.to_string());
                    }
                }
            }
        }
    }

    // The native apply_patch tool carries its patch text in `command` and
    // names files with the markers from the apply-patch grammar. Include both
    // sides of a move so hook consumers can invalidate the source and target.
    if tool_name == "apply_patch"
        && let Some(Value::String(command)) = obj.get("command")
    {
        for line in command.lines() {
            let path = [
                "*** Add File: ",
                "*** Delete File: ",
                "*** Update File: ",
                "*** Move to: ",
            ]
            .into_iter()
            .find_map(|marker| line.strip_prefix(marker));
            if let Some(path) = path.map(str::trim)
                && !path.is_empty()
            {
                files.push(path.to_string());
            }
        }
    }

    files.sort();
    files.dedup();
    if files.is_empty() { None } else { Some(files) }
}

/// Reports whether a tool input describes a write to the paths it names.
///
/// A path field on its own is ambiguous: a read-only tool such as
/// `mcp__filesystem__read_file` names a file it only reads. An input describes
/// a write when the tool is known to mutate files, when its name marks it as a
/// mutating tool, or when it carries the content for the paths it names.
fn tool_input_describes_write(tool_name: &str, input: &serde_json::Map<String, Value>) -> bool {
    if WRITE_TOOL_NAMES.contains(&tool_name) || is_mutating_tool_name(tool_name) {
        return true;
    }

    input
        .keys()
        .any(|key| WRITE_PAYLOAD_KEYS.contains(&key.as_str()))
}

/// Reports whether the final segment of a tool name marks a mutating tool.
fn is_mutating_tool_name(tool_name: &str) -> bool {
    let segment = tool_name.rsplit("__").next().unwrap_or(tool_name);
    let verb = segment.split('_').next().unwrap_or("");
    WRITE_TOOL_VERBS.contains(&verb)
}

fn parse_completed(
    handler: &ConfiguredHandler,
    run_result: HandlerRunResult,
    turn_id: Option<String>,
) -> dispatcher::ParsedHandler<PostToolUseHandlerData> {
    let mut entries = Vec::new();
    let mut status = HookRunStatus::Completed;
    let mut should_block = false;
    let mut additional_contexts_for_model = Vec::new();
    let mut feedback_messages_for_model = Vec::new();

    match run_result.error.as_deref() {
        Some(error) => {
            status = HookRunStatus::Failed;
            entries.push(HookOutputEntry {
                kind: HookOutputEntryKind::Error,
                text: error.to_string(),
            });
        }
        None => match run_result.exit_code {
            Some(0) => {
                let trimmed_stdout = run_result.stdout.trim();
                if trimmed_stdout.is_empty() {
                } else if let Some(parsed) = output_parser::parse_post_tool_use(&run_result.stdout)
                {
                    if let Some(system_message) = parsed.universal.system_message {
                        entries.push(HookOutputEntry {
                            kind: HookOutputEntryKind::Warning,
                            text: system_message,
                        });
                    }
                    if (!handler.can_apply_control_effects()
                        || parsed.invalid_reason.is_none() && parsed.invalid_block_reason.is_none())
                        && let Some(additional_context) = parsed.additional_context
                    {
                        common::append_additional_context(
                            &mut entries,
                            &mut additional_contexts_for_model,
                            handler,
                            additional_context,
                            &run_result.context_metadata,
                        );
                    }
                    if handler.can_apply_control_effects() {
                        if !parsed.universal.continue_processing {
                            status = HookRunStatus::Stopped;
                            let stop_text = parsed.universal.stop_reason.unwrap_or_else(|| {
                                "PostToolUse hook stopped execution".to_string()
                            });
                            entries.push(HookOutputEntry {
                                kind: HookOutputEntryKind::Stop,
                                text: stop_text.clone(),
                            });
                            let model_feedback = parsed
                                .reason
                                .as_deref()
                                .and_then(common::trimmed_non_empty)
                                .unwrap_or(stop_text);
                            feedback_messages_for_model.push(model_feedback);
                        } else if let Some(invalid_reason) = parsed.invalid_reason {
                            status = HookRunStatus::Failed;
                            entries.push(HookOutputEntry {
                                kind: HookOutputEntryKind::Error,
                                text: invalid_reason,
                            });
                        } else if let Some(invalid_block_reason) = parsed.invalid_block_reason {
                            status = HookRunStatus::Failed;
                            entries.push(HookOutputEntry {
                                kind: HookOutputEntryKind::Error,
                                text: invalid_block_reason,
                            });
                        } else if parsed.should_block {
                            status = HookRunStatus::Blocked;
                            should_block = true;
                            if let Some(reason) = parsed.reason {
                                entries.push(HookOutputEntry {
                                    kind: HookOutputEntryKind::Feedback,
                                    text: reason.clone(),
                                });
                                feedback_messages_for_model.push(reason);
                            }
                        }
                    }
                } else if output_parser::looks_like_json(&run_result.stdout) {
                    status = HookRunStatus::Failed;
                    entries.push(HookOutputEntry {
                        kind: HookOutputEntryKind::Error,
                        text: "hook returned invalid post-tool-use JSON output".to_string(),
                    });
                }
            }
            Some(2) if handler.can_apply_control_effects() => {
                if let Some(reason) = common::trimmed_non_empty(&run_result.stderr) {
                    status = HookRunStatus::Blocked;
                    should_block = true;
                    entries.push(HookOutputEntry {
                        kind: HookOutputEntryKind::Feedback,
                        text: reason.clone(),
                    });
                    feedback_messages_for_model.push(reason);
                } else {
                    status = HookRunStatus::Failed;
                    entries.push(HookOutputEntry {
                        kind: HookOutputEntryKind::Error,
                        text: "PostToolUse hook exited with code 2 but did not write feedback to stderr".to_string(),
                    });
                }
            }
            Some(exit_code) => {
                status = HookRunStatus::Failed;
                entries.push(HookOutputEntry {
                    kind: HookOutputEntryKind::Error,
                    text: format!("hook exited with code {exit_code}"),
                });
            }
            None => {
                status = HookRunStatus::Failed;
                entries.push(HookOutputEntry {
                    kind: HookOutputEntryKind::Error,
                    text: "hook exited without a status code".to_string(),
                });
            }
        },
    }

    if let Some(reason) = common::apply_failure_policy(handler, &mut status, &mut entries) {
        should_block = true;
        feedback_messages_for_model.push(reason);
    }

    let completed = HookCompletedEvent {
        turn_id,
        run: dispatcher::completed_summary(handler, &run_result, status, entries),
    };

    dispatcher::ParsedHandler {
        completed,
        data: PostToolUseHandlerData {
            should_block,
            additional_contexts_for_model,
            feedback_messages_for_model,
        },
        completion_order: 0,
    }
}

fn serialization_failure_outcome(hook_events: Vec<HookCompletedEvent>) -> PostToolUseOutcome {
    let feedback_message = common::failure_block_reason(&hook_events);
    PostToolUseOutcome {
        hook_events,
        should_block: feedback_message.is_some(),
        additional_contexts: Vec::new(),
        feedback_message,
    }
}

#[cfg(test)]
mod tests {
    use codex_protocol::ThreadId;
    use codex_protocol::protocol::HookEventName;
    use codex_protocol::protocol::HookOutputEntry;
    use codex_protocol::protocol::HookOutputEntryKind;
    use codex_protocol::protocol::HookRunStatus;
    use codex_utils_absolute_path::test_support::PathBufExt;
    use codex_utils_absolute_path::test_support::test_path_buf;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::PostToolUseHandlerData;
    use super::command_input;
    use super::extract_affected_files;
    use super::parse_completed;
    use super::preview;
    use crate::engine::ConfiguredHandler;
    use crate::engine::HandlerRunResult;
    use crate::events::common;
    use crate::output_spill::AdditionalContext;
    use crate::output_spill::AdditionalContextLimit;

    #[test]
    fn command_input_uses_execution_cwd_path_convention() {
        let mut request = request_for_tool_use("call-cwd");
        let original = command_input(&request).unwrap();
        for (uri, expected) in [
            ("file:///repo-B", "/repo-B"),
            ("file:///C:/repo-B", r"C:\repo-B"),
        ] {
            request.tool_cwd = Some(codex_utils_path_uri::PathUri::parse(uri).unwrap());
            let actual = command_input(&request).unwrap();
            let mut expected_input = original.clone();
            expected_input["cwd"] = serde_json::json!(expected);
            assert_eq!(actual, expected_input);
        }
    }

    #[test]
    fn command_input_uses_request_tool_name() {
        let mut request = request_for_tool_use("call-apply-patch");
        request.tool_name = "apply_patch".to_string();

        let input = command_input(&request).expect("serialize command input");

        assert_eq!(input["tool_name"], "apply_patch");
    }

    #[test]
    fn affected_files_include_direct_and_patch_paths() {
        let tool_input = json!({
            "file_path": "src/direct.rs",
            "path": "src/direct.rs",
            "patch": "--- a/src/old.rs\n+++ b/src/new.rs\n--- /dev/null\n+++ b/src/created.rs\n",
        });

        assert_eq!(
            extract_affected_files("Edit", &tool_input),
            Some(vec![
                "src/created.rs".to_string(),
                "src/direct.rs".to_string(),
                "src/new.rs".to_string(),
                "src/old.rs".to_string(),
            ])
        );
    }

    #[test]
    fn command_input_reports_native_apply_patch_paths() {
        let mut request = request_for_tool_use("call-apply-patch");
        request.tool_name = "apply_patch".to_string();
        request.tool_input = json!({
            "command": "*** Begin Patch\n*** Add File: src/new.rs\n+new\n*** Update File: src/old.rs\n*** Move to: src/moved.rs\n@@\n-old\n+new\n*** Delete File: src/gone.rs\n*** End Patch"
        });

        let input = command_input(&request).expect("serialize command input");

        assert_eq!(
            input["affected_files"],
            json!(["src/gone.rs", "src/moved.rs", "src/new.rs", "src/old.rs"])
        );
    }

    #[test]
    fn affected_files_ignore_diff_content_that_looks_like_headers() {
        let tool_input = json!({
            "diff": "diff --git a/src/code.rs b/src/code.rs\n--- a/src/code.rs\n+++ b/src/code.rs\n@@ -1,2 +1,2 @@\n--- bogus-old-path\n+++ bogus-new-path\n"
        });

        assert_eq!(
            extract_affected_files("Edit", &tool_input),
            Some(vec!["src/code.rs".to_string()])
        );
    }

    #[test]
    fn affected_files_include_multiple_plain_unified_diff_files() {
        let tool_input = json!({
            "diff": "--- a/src/one.rs\n+++ b/src/one.rs\n@@ -1 +1 @@\n-old\n+new\n--- a/src/two.rs\n+++ b/src/two.rs\n@@ -1 +1 @@\n-old2\n+new2\n"
        });

        assert_eq!(
            extract_affected_files("Edit", &tool_input),
            Some(vec!["src/one.rs".to_string(), "src/two.rs".to_string()])
        );
    }

    #[test]
    fn affected_files_exclude_read_only_tool_paths() {
        for tool_name in [
            "Read",
            "Grep",
            "mcp__filesystem__read_file",
            "mcp__filesystem__read_media_file",
            "mcp__github__get_file_contents",
        ] {
            let tool_input = json!({
                "file_path": "src/lib.rs",
                "path": "src/lib.rs",
                "filePath": "src/lib.rs"
            });

            assert_eq!(
                extract_affected_files(tool_name, &tool_input),
                None,
                "{tool_name} only reads the named path"
            );
        }
    }

    #[test]
    fn affected_files_include_write_tool_paths() {
        for tool_name in ["Edit", "Write", "MultiEdit", "NotebookEdit"] {
            let tool_input = json!({ "file_path": "src/lib.rs", "content": "fn main() {}" });

            assert_eq!(
                extract_affected_files(tool_name, &tool_input),
                Some(vec!["src/lib.rs".to_string()]),
                "{tool_name} writes the named path"
            );
        }

        // A mutating MCP tool name is enough even when its input only names the path.
        for tool_name in ["mcp__filesystem__write_file", "mcp__filesystem__edit_file"] {
            let tool_input = json!({ "path": "src/lib.rs" });

            assert_eq!(
                extract_affected_files(tool_name, &tool_input),
                Some(vec!["src/lib.rs".to_string()]),
                "{tool_name} is a mutating MCP tool"
            );
        }
    }

    #[test]
    fn affected_files_include_paths_from_write_content() {
        // Content for the named path marks an otherwise unknown tool as a write.
        let tool_input = json!({ "path": "src/lib.rs", "content": "fn main() {}" });

        assert_eq!(
            extract_affected_files("mcp__notes__store_note", &tool_input),
            Some(vec!["src/lib.rs".to_string()])
        );
    }

    #[test]
    fn affected_files_include_empty_file_diff_paths() {
        for (key, diff, expected) in [
            (
                "diff",
                "diff --git a/src/created.rs b/src/created.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/created.rs\n",
                "src/created.rs",
            ),
            (
                "patch",
                "diff --git a/src/created.rs b/src/created.rs\nindex 0000000..e69de29\n--- /dev/null\n+++ b/src/created.rs\n",
                "src/created.rs",
            ),
            (
                "diff",
                "diff --git a/src/deleted.rs b/src/deleted.rs\ndeleted file mode 100644\n--- a/src/deleted.rs\n+++ /dev/null\n",
                "src/deleted.rs",
            ),
        ] {
            let tool_input = json!({ key: diff });
            assert_eq!(
                extract_affected_files("Edit", &tool_input),
                Some(vec![expected.to_string()]),
                "empty-file diff {diff:?} should name {expected}"
            );
        }
    }

    #[test]
    fn affected_files_ignore_apply_patch_markers_in_other_commands() {
        let tool_input = json!({
            "command": "echo '*** Update File: not-really-edited.rs'"
        });

        assert_eq!(extract_affected_files("Bash", &tool_input), None);
    }

    #[test]
    fn command_input_omits_affected_files_when_no_path_is_present() {
        let mut request = request_for_tool_use("call-shell");
        request.tool_input = json!({"command": "cargo test"});

        let input = command_input(&request).expect("serialize command input");

        assert_eq!(input.get("affected_files"), None);
    }

    #[test]
    fn block_decision_stops_normal_processing() {
        let parsed = parse_completed(
            &handler(),
            run_result(
                Some(0),
                r#"{"decision":"block","reason":"bash output looked sketchy"}"#,
                "",
            ),
            Some("turn-1".to_string()),
        );

        assert_eq!(
            parsed.data,
            PostToolUseHandlerData {
                should_block: true,
                additional_contexts_for_model: Vec::new(),
                feedback_messages_for_model: vec!["bash output looked sketchy".to_string()],
            }
        );
        assert_eq!(parsed.completed.run.status, HookRunStatus::Blocked);
    }

    #[test]
    fn additional_context_is_recorded() {
        let mut handler = handler();
        handler.additional_context_limit = AdditionalContextLimit::from_config(Some(17));
        let parsed = parse_completed(
            &handler,
            run_result(
                Some(0),
                r#"{"hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":"Remember the bash cleanup note."}}"#,
                "",
            ),
            Some("turn-1".to_string()),
        );

        assert_eq!(
            parsed.data,
            PostToolUseHandlerData {
                should_block: false,
                additional_contexts_for_model: vec![AdditionalContext {
                    context: crate::HookContext::harness(
                        "Remember the bash cleanup note.".to_string()
                    ),
                    limit: AdditionalContextLimit::from_config(Some(17)),
                }],
                feedback_messages_for_model: Vec::new(),
            }
        );
        assert_eq!(
            parsed.completed.run.entries,
            vec![HookOutputEntry {
                kind: HookOutputEntryKind::Context,
                text: "Remember the bash cleanup note.".to_string(),
            }]
        );
    }

    #[test]
    fn unsupported_updated_mcp_tool_output_fails_open() {
        let stdout = r#"{"hookSpecificOutput":{"hookEventName":"PostToolUse","updatedMCPToolOutput":{"ok":true},"additionalContext":"preserved"}}"#;
        let parsed = parse_completed(
            &handler(),
            run_result(Some(0), stdout, ""),
            Some("turn-1".to_string()),
        );

        assert_eq!(
            parsed.data,
            PostToolUseHandlerData {
                should_block: false,
                additional_contexts_for_model: Vec::new(),
                feedback_messages_for_model: Vec::new(),
            }
        );
        assert_eq!(parsed.completed.run.status, HookRunStatus::Failed);
        assert_eq!(
            parsed.completed.run.entries,
            vec![HookOutputEntry {
                kind: HookOutputEntryKind::Error,
                text: "PostToolUse hook returned unsupported updatedMCPToolOutput".to_string(),
            }]
        );

        let async_handler = handler_with_async(/*async*/ true);
        let parsed = parse_completed(
            &async_handler,
            run_result(Some(0), stdout, ""),
            Some("turn-1".to_string()),
        );
        assert_eq!(parsed.completed.run.status, HookRunStatus::Completed);
        assert_eq!(
            parsed.completed.run.entries,
            vec![HookOutputEntry {
                kind: HookOutputEntryKind::Context,
                text: "preserved".to_string(),
            }],
        );
    }

    #[test]
    fn exit_two_blocks_with_feedback() {
        let parsed = parse_completed(
            &handler(),
            run_result(Some(2), "", "post hook says pause"),
            Some("turn-1".to_string()),
        );

        assert_eq!(
            parsed.data,
            PostToolUseHandlerData {
                should_block: true,
                additional_contexts_for_model: Vec::new(),
                feedback_messages_for_model: vec!["post hook says pause".to_string()],
            }
        );
        assert_eq!(parsed.completed.run.status, HookRunStatus::Blocked);
    }

    #[test]
    fn continue_false_stops_with_reason() {
        let parsed = parse_completed(
            &handler(),
            run_result(
                Some(0),
                r#"{"continue":false,"stopReason":"halt after bash output","reason":"post-tool hook says stop"}"#,
                "",
            ),
            Some("turn-1".to_string()),
        );

        assert_eq!(
            parsed.data,
            PostToolUseHandlerData {
                should_block: false,
                additional_contexts_for_model: Vec::new(),
                feedback_messages_for_model: vec!["post-tool hook says stop".to_string()],
            }
        );
        assert_eq!(parsed.completed.run.status, HookRunStatus::Stopped);
        assert_eq!(
            parsed.completed.run.entries,
            vec![HookOutputEntry {
                kind: HookOutputEntryKind::Stop,
                text: "halt after bash output".to_string(),
            }]
        );
    }

    #[test]
    fn continue_false_without_reason_synthesizes_feedback() {
        let parsed = parse_completed(
            &handler(),
            run_result(Some(0), r#"{"continue":false}"#, ""),
            Some("turn-1".to_string()),
        );

        assert_eq!(
            parsed.data,
            PostToolUseHandlerData {
                should_block: false,
                additional_contexts_for_model: Vec::new(),
                feedback_messages_for_model: vec!["PostToolUse hook stopped execution".to_string()],
            }
        );
        assert_eq!(parsed.completed.run.status, HookRunStatus::Stopped);
        assert_eq!(
            parsed.completed.run.entries,
            vec![HookOutputEntry {
                kind: HookOutputEntryKind::Stop,
                text: "PostToolUse hook stopped execution".to_string(),
            }]
        );
    }

    #[test]
    fn plain_stdout_is_ignored_for_post_tool_use() {
        let parsed = parse_completed(
            &handler(),
            run_result(Some(0), "plain text only", ""),
            Some("turn-1".to_string()),
        );

        assert_eq!(
            parsed.data,
            PostToolUseHandlerData {
                should_block: false,
                additional_contexts_for_model: Vec::new(),
                feedback_messages_for_model: Vec::new(),
            }
        );
        assert_eq!(parsed.completed.run.status, HookRunStatus::Completed);
        assert_eq!(parsed.completed.run.entries, Vec::<HookOutputEntry>::new());
    }

    #[test]
    fn preview_and_completed_run_ids_include_tool_use_id() {
        let request = request_for_tool_use("tool-call-456");
        let runs = preview(&[handler()], &request);

        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0].id,
            format!(
                "post-tool-use:0:{}:tool-call-456",
                test_path_buf("/tmp/hooks.json").display()
            )
        );

        let parsed = parse_completed(
            &handler(),
            run_result(Some(0), "", ""),
            Some("turn-1".to_string()),
        );
        let completed = common::hook_completed_for_tool_use(parsed.completed, &request.tool_use_id);

        assert_eq!(completed.run.id, runs[0].id);
    }

    #[test]
    fn serialization_failure_run_ids_include_tool_use_id() {
        let request = request_for_tool_use("tool-call-456");
        let runs = preview(&[handler()], &request);

        let completed = common::serialization_failure_hook_events_for_tool_use(
            vec![handler()],
            Some(request.turn_id.clone()),
            "serialize failed".into(),
            &request.tool_use_id,
        );

        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].run.id, runs[0].id);
    }

    fn handler() -> ConfiguredHandler {
        handler_with_async(/*async*/ false)
    }

    fn handler_with_async(r#async: bool) -> ConfiguredHandler {
        ConfiguredHandler {
            builtin: false,
            plugin_trust: None,
            event_name: HookEventName::PostToolUse,
            matcher: Some(crate::engine::HookMatcher::new("^Bash$").expect("valid matcher")),
            timeout_sec: 5,
            status_message: Some("running post tool use hook".to_string()),
            on_failure: Default::default(),
            include_workspace_roots: false,
            additional_context_limit: Default::default(),
            source_path: test_path_buf("/tmp/hooks.json").abs().into(),
            source: codex_protocol::protocol::HookSource::User,
            display_order: 0,
            kind: crate::engine::ConfiguredHandlerKind::Command {
                command: "python3 post_tool_use_hook.py".to_string(),
                r#async,
                env: std::collections::HashMap::new(),
            },
        }
    }

    fn run_result(exit_code: Option<i32>, stdout: &str, stderr: &str) -> HandlerRunResult {
        HandlerRunResult {
            encrypted_context: Vec::new(),
            structured_content: None,
            context_metadata: codex_protocol::models::ContentItemMetadata::harness(),
            started_at: 1_700_000_000,
            completed_at: 1_700_000_001,
            duration_ms: 12,
            exit_code,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            error: None,
        }
    }

    fn request_for_tool_use(tool_use_id: &str) -> super::PostToolUseRequest {
        super::PostToolUseRequest {
            session_id: ThreadId::new(),
            turn_id: "turn-1".to_string(),
            subagent: None,
            cwd: test_path_buf("/tmp").abs(),
            tool_cwd: None,
            tool_target_is_remote: None,
            transcript_path: None,
            model: "gpt-test".to_string(),
            permission_mode: "default".to_string(),
            tool_name: "Bash".to_string(),
            matcher_aliases: Vec::new(),
            tool_use_id: tool_use_id.to_string(),
            parent_tool_use_id: None,
            tool_input: json!({ "command": "echo hello" }),
            tool_response: json!({"ok": true}),
        }
    }
}
