//! Stable, declaration-derived identities for hook handlers.
//!
//! Persisted hook state is keyed by the handler's declaration instead of its
//! position in the config, so reordering or inserting handlers does not move
//! trust or enablement to a different declaration.

use codex_config::HookHandlerConfig;
use codex_config::MatcherGroup;
use codex_config::TomlValue;
use codex_config::version_for_toml;
use codex_protocol::hooks::MAX_MCP_HOOK_CONTEXT_TOKENS;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookHandlerType;
use serde::Serialize;

use crate::events::common::matcher_pattern_for_event;
use crate::events::session_end::SESSION_END_DEFAULT_TIMEOUT_SEC;
use crate::events::session_end::SESSION_END_MAX_TIMEOUT_SEC;
use crate::output_spill::DEFAULT_HOOK_OUTPUT_TOKEN_LIMIT;

/// Returns the hook event label used in persisted hook-state keys.
pub fn hook_event_key_label(event_name: HookEventName) -> &'static str {
    match event_name {
        HookEventName::PreToolUse => "pre_tool_use",
        HookEventName::PermissionRequest => "permission_request",
        HookEventName::PostToolUse => "post_tool_use",
        HookEventName::PreCompact => "pre_compact",
        HookEventName::PostCompact => "post_compact",
        HookEventName::PreModelRequest => "pre_model_request",
        HookEventName::PostModelRequest => "post_model_request",
        HookEventName::SessionStart => "session_start",
        HookEventName::SessionEnd => "session_end",
        HookEventName::UserPromptSubmit => "user_prompt_submit",
        HookEventName::SubagentStart => "subagent_start",
        HookEventName::SubagentStop => "subagent_stop",
        HookEventName::Stop => "stop",
        HookEventName::Interrupt => "interrupt",
    }
}

/// Builds the legacy positional config-state key for one discovered hook handler.
///
/// This format is kept only so state written by older versions can still be read
/// during migration; new state is written under [`stable_hook_key`].
pub fn legacy_hook_key(
    key_source: &str,
    event_name: HookEventName,
    group_index: usize,
    handler_index: usize,
) -> String {
    format!(
        "{key_source}:{}:{group_index}:{handler_index}",
        hook_event_key_label(event_name)
    )
}

/// Builds the stable config-state key for one discovered hook handler.
///
/// The key names the declaration (normalized matcher plus handler config) and
/// an occurrence ordinal for exact duplicates, so it does not change when other
/// handlers are reordered or inserted.
pub fn stable_hook_key(
    key_source: &str,
    event_name: HookEventName,
    declaration_hash: &str,
    occurrence: usize,
) -> String {
    format!(
        "{key_source}:{}:{declaration_hash}#{occurrence}",
        hook_event_key_label(event_name)
    )
}

/// Hashes one normalized handler declaration for persisted hook trust.
///
/// The algorithm matches the legacy `hook_hash` exactly: the event label, the
/// normalized matcher, and the full normalized handler config are serialized to
/// a sorted TOML value and hashed. Existing `trusted_hash` values must keep
/// verifying, so this must not change.
pub fn hook_declaration_hash(
    event_name: HookEventName,
    matcher: Option<&str>,
    normalized_handler: &HookHandlerConfig,
) -> String {
    let group = MatcherGroup {
        matcher: matcher_pattern_for_event(event_name, matcher).map(ToOwned::to_owned),
        hooks: vec![normalized_handler.clone()],
    };
    let identity = NormalizedHookIdentity {
        event_name: hook_event_key_label(event_name),
        group,
    };
    let Ok(value) = TomlValue::try_from(identity) else {
        unreachable!("normalized hook identity should serialize to TOML");
    };
    version_for_toml(&value)
}

/// Normalizes one declared handler the same way discovery does before hashing.
///
/// Discovery keeps its own normalization because it also emits path-specific
/// warnings; this mirror is used by plugin declaration summaries and tests, and
/// must stay field-for-field identical to the config discovery hashes.
pub(crate) fn canonical_handler_config(
    event_name: HookEventName,
    handler: &HookHandlerConfig,
) -> HookHandlerConfig {
    match handler {
        HookHandlerConfig::Command {
            command,
            command_windows,
            timeout_sec,
            r#async,
            status_message,
            on_failure,
            include_workspace_roots,
            additional_context_limit,
        } => {
            let command = if cfg!(windows) {
                command_windows.clone().unwrap_or_else(|| command.clone())
            } else {
                command.clone()
            };
            HookHandlerConfig::Command {
                command,
                command_windows: None,
                timeout_sec: Some(canonical_command_timeout(event_name, *timeout_sec)),
                r#async: *r#async,
                status_message: status_message.clone(),
                on_failure: *on_failure,
                include_workspace_roots: *include_workspace_roots,
                additional_context_limit: canonical_additional_context_limit(
                    event_name,
                    HookHandlerType::Command,
                    *additional_context_limit,
                )
                .filter(|limit| *limit != DEFAULT_HOOK_OUTPUT_TOKEN_LIMIT),
            }
        }
        HookHandlerConfig::McpTool {
            server,
            tool,
            input,
            timeout_sec,
            status_message,
            on_failure,
            include_workspace_roots,
            additional_context_limit,
        } => HookHandlerConfig::McpTool {
            server: server.clone(),
            tool: tool.clone(),
            input: input.clone(),
            timeout_sec: Some(canonical_command_timeout(event_name, *timeout_sec)),
            status_message: status_message.clone(),
            on_failure: *on_failure,
            include_workspace_roots: *include_workspace_roots,
            additional_context_limit: canonical_additional_context_limit(
                event_name,
                HookHandlerType::McpTool,
                *additional_context_limit,
            )
            .filter(|limit| *limit != DEFAULT_HOOK_OUTPUT_TOKEN_LIMIT),
        },
        HookHandlerConfig::Prompt {} | HookHandlerConfig::Agent {} => handler.clone(),
    }
}

fn canonical_command_timeout(event_name: HookEventName, timeout_sec: Option<u64>) -> u64 {
    match event_name {
        HookEventName::SessionEnd | HookEventName::Interrupt => timeout_sec
            .unwrap_or(SESSION_END_DEFAULT_TIMEOUT_SEC)
            .clamp(1, SESSION_END_MAX_TIMEOUT_SEC),
        _ => timeout_sec.unwrap_or(600).max(1),
    }
}

fn canonical_additional_context_limit(
    event_name: HookEventName,
    handler_type: HookHandlerType,
    limit: Option<usize>,
) -> Option<usize> {
    let limit = limit?;
    if !matches!(
        event_name,
        HookEventName::PreToolUse
            | HookEventName::PostToolUse
            | HookEventName::SessionStart
            | HookEventName::UserPromptSubmit
            | HookEventName::SubagentStart
    ) {
        return None;
    }
    if handler_type == HookHandlerType::McpTool
        && !(1..=MAX_MCP_HOOK_CONTEXT_TOKENS).contains(&limit)
    {
        return Some(MAX_MCP_HOOK_CONTEXT_TOKENS);
    }
    Some(limit)
}

/// Hash a normalized, config-derived identity instead of source text so equivalent
/// hooks from config TOML and hooks.json converge on the same trust identity.
#[derive(Serialize)]
struct NormalizedHookIdentity {
    event_name: &'static str,
    #[serde(flatten)]
    group: MatcherGroup,
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn command(
        command: &str,
        timeout_sec: Option<u64>,
        additional_context_limit: Option<usize>,
    ) -> HookHandlerConfig {
        HookHandlerConfig::Command {
            command: command.to_string(),
            command_windows: None,
            timeout_sec,
            r#async: false,
            status_message: None,
            on_failure: None,
            additional_context_limit,
        }
    }

    #[test]
    fn stable_and_legacy_key_formats_are_distinct() {
        assert_eq!(
            stable_hook_key(
                "/tmp/config.toml",
                HookEventName::PreToolUse,
                "sha256:abc",
                2,
            ),
            "/tmp/config.toml:pre_tool_use:sha256:abc#2",
        );
        assert_eq!(
            legacy_hook_key("/tmp/config.toml", HookEventName::PreToolUse, 1, 3),
            "/tmp/config.toml:pre_tool_use:1:3",
        );
        assert_eq!(
            crate::hook_key("/tmp/config.toml", HookEventName::PreToolUse, 1, 3),
            "/tmp/config.toml:pre_tool_use:1:3",
        );
    }

    #[test]
    fn canonical_config_applies_discovery_defaults_and_clamps() {
        let omitted =
            canonical_handler_config(HookEventName::PreToolUse, &command("echo hi", None, None));
        let explicit = canonical_handler_config(
            HookEventName::PreToolUse,
            &command("echo hi", Some(600), Some(DEFAULT_HOOK_OUTPUT_TOKEN_LIMIT)),
        );
        assert_eq!(omitted, explicit);

        let mcp = HookHandlerConfig::McpTool {
            server: "srv".to_string(),
            tool: "tool".to_string(),
            input: Default::default(),
            timeout_sec: None,
            status_message: None,
            on_failure: None,
            additional_context_limit: Some(20_000),
        };
        let normalized = canonical_handler_config(HookEventName::PreToolUse, &mcp);
        assert_eq!(
            normalized,
            HookHandlerConfig::McpTool {
                server: "srv".to_string(),
                tool: "tool".to_string(),
                input: Default::default(),
                timeout_sec: Some(600),
                status_message: None,
                on_failure: None,
                additional_context_limit: Some(MAX_MCP_HOOK_CONTEXT_TOKENS),
            }
        );

        assert_eq!(
            canonical_handler_config(
                HookEventName::SessionEnd,
                &command("echo hi", Some(10), None)
            ),
            command("echo hi", Some(SESSION_END_MAX_TIMEOUT_SEC), None),
        );
        assert_eq!(
            canonical_handler_config(HookEventName::SessionEnd, &command("echo hi", None, None)),
            command("echo hi", Some(SESSION_END_DEFAULT_TIMEOUT_SEC), None),
        );
    }

    #[test]
    fn declaration_hash_ignores_matcher_when_dispatch_ignores_it() {
        let stop = canonical_handler_config(HookEventName::Stop, &command("echo hi", None, None));
        assert_eq!(
            hook_declaration_hash(HookEventName::Stop, Some("Bash"), &stop),
            hook_declaration_hash(HookEventName::Stop, None, &stop),
        );

        let pre_tool_use =
            canonical_handler_config(HookEventName::PreToolUse, &command("echo hi", None, None));
        assert_ne!(
            hook_declaration_hash(HookEventName::PreToolUse, Some("Bash"), &pre_tool_use),
            hook_declaration_hash(HookEventName::PreToolUse, Some("Edit"), &pre_tool_use),
        );
    }

    #[test]
    fn declaration_hash_converges_equivalent_defaults() {
        let omitted = hook_declaration_hash(
            HookEventName::PreToolUse,
            None,
            &canonical_handler_config(HookEventName::PreToolUse, &command("echo hi", None, None)),
        );
        let explicit = hook_declaration_hash(
            HookEventName::PreToolUse,
            None,
            &canonical_handler_config(
                HookEventName::PreToolUse,
                &command("echo hi", Some(600), Some(DEFAULT_HOOK_OUTPUT_TOKEN_LIMIT)),
            ),
        );
        assert_eq!(omitted, explicit);

        let different = hook_declaration_hash(
            HookEventName::PreToolUse,
            None,
            &canonical_handler_config(HookEventName::PreToolUse, &command("echo bye", None, None)),
        );
        assert_ne!(omitted, different);
    }

    #[test]
    fn declaration_hash_command_golden() {
        let handler =
            canonical_handler_config(HookEventName::PreToolUse, &command("echo hi", None, None));
        assert_eq!(
            hook_declaration_hash(HookEventName::PreToolUse, None, &handler),
            "sha256:c2ab198fe0750494126041254c4d031ad06f4b267edca02168d8a6745e4141c5",
        );
    }
}
