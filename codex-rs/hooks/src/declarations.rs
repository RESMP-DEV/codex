use std::collections::HashMap;

use codex_plugin::PluginHookSource;
use codex_protocol::protocol::HookEventName;

use crate::identity::canonical_handler_config;
use crate::identity::hook_declaration_hash;
use crate::identity::stable_hook_key;

/// Minimal declaration metadata for one bundled plugin hook handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginHookDeclaration {
    pub key: String,
    pub event_name: HookEventName,
}

/// Return the hook handlers declared by plugin bundles without projecting live runtime state.
pub fn plugin_hook_declarations(hook_sources: &[PluginHookSource]) -> Vec<PluginHookDeclaration> {
    let mut declarations = Vec::new();

    for source in hook_sources {
        let key_source = plugin_hook_key_source(
            source.plugin_id.as_key().as_str(),
            source.source_relative_path.as_str(),
        );
        let mut occurrences: HashMap<String, usize> = HashMap::new();
        for (event_name, groups) in source.hooks.clone().into_matcher_groups() {
            for group in groups {
                for handler in group.hooks {
                    let config = canonical_handler_config(event_name, &handler);
                    let declaration_hash =
                        hook_declaration_hash(event_name, group.matcher.as_deref(), &config);
                    let occurrence = *occurrences.entry(declaration_hash.clone()).or_insert(0);
                    occurrences.insert(declaration_hash.clone(), occurrence + 1);
                    declarations.push(PluginHookDeclaration {
                        key: stable_hook_key(
                            &key_source,
                            event_name,
                            &declaration_hash,
                            occurrence,
                        ),
                        event_name,
                    });
                }
            }
        }
    }

    declarations
}

pub(crate) fn plugin_hook_key_source(plugin_id: &str, source_relative_path: &str) -> String {
    format!("{plugin_id}:{source_relative_path}")
}

#[cfg(test)]
mod tests {
    use codex_config::HookEventsToml;
    use codex_config::HookHandlerConfig;
    use codex_config::MatcherGroup;
    use codex_plugin::PluginId;
    use codex_utils_absolute_path::test_support::PathBufExt;
    use codex_utils_absolute_path::test_support::test_path_buf;
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::identity::canonical_handler_config;
    use crate::identity::hook_declaration_hash;
    use crate::identity::stable_hook_key;

    #[test]
    fn lists_declared_plugin_handlers_with_persisted_hook_keys() {
        let plugin_root = test_path_buf("/tmp/plugin").abs();
        let source_path = plugin_root.join("hooks/hooks.json");
        let declarations = plugin_hook_declarations(&[PluginHookSource {
            plugin_id: PluginId::parse("demo@test").expect("plugin id"),
            plugin_root: plugin_root.clone(),
            plugin_data_root: plugin_root.join("data"),
            source_path,
            source_relative_path: "hooks/hooks.json".to_string(),
            hooks: HookEventsToml {
                pre_tool_use: vec![MatcherGroup {
                    matcher: None,
                    hooks: vec![
                        HookHandlerConfig::Prompt {},
                        HookHandlerConfig::Command {
                            command: "echo hi".to_string(),
                            command_windows: None,
                            timeout_sec: None,
                            r#async: false,
                            status_message: None,
                            on_failure: None,
                            include_workspace_roots: false,
                            additional_context_limit: None,
                        },
                    ],
                }],
                session_start: vec![MatcherGroup {
                    matcher: None,
                    hooks: vec![HookHandlerConfig::Agent {}],
                }],
                ..Default::default()
            },
        }]);

        let key_source = "demo@test:hooks/hooks.json";
        let prompt_hash = hook_declaration_hash(
            HookEventName::PreToolUse,
            None,
            &canonical_handler_config(HookEventName::PreToolUse, &HookHandlerConfig::Prompt {}),
        );
        let command_handler = HookHandlerConfig::Command {
            command: "echo hi".to_string(),
            command_windows: None,
            timeout_sec: None,
            r#async: false,
            status_message: None,
            on_failure: None,
            additional_context_limit: None,
        };
        let command_hash = hook_declaration_hash(
            HookEventName::PreToolUse,
            None,
            &canonical_handler_config(HookEventName::PreToolUse, &command_handler),
        );
        let agent_hash = hook_declaration_hash(
            HookEventName::SessionStart,
            None,
            &canonical_handler_config(HookEventName::SessionStart, &HookHandlerConfig::Agent {}),
        );

        assert_ne!(prompt_hash, command_hash);
        assert_eq!(
            declarations,
            vec![
                PluginHookDeclaration {
                    key: stable_hook_key(key_source, HookEventName::PreToolUse, &prompt_hash, 0,),
                    event_name: HookEventName::PreToolUse,
                },
                PluginHookDeclaration {
                    key: stable_hook_key(key_source, HookEventName::PreToolUse, &command_hash, 0,),
                    event_name: HookEventName::PreToolUse,
                },
                PluginHookDeclaration {
                    key: stable_hook_key(key_source, HookEventName::SessionStart, &agent_hash, 0,),
                    event_name: HookEventName::SessionStart,
                },
            ]
        );
        for declaration in &declarations {
            let (_, occurrence) = declaration
                .key
                .rsplit_once('#')
                .expect("stable key occurrence suffix");
            assert_eq!(occurrence, "0");
            assert!(declaration.key.contains(":sha256:"));
        }
    }
}
