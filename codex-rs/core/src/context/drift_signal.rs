//! Detects tool calls whose target paths leave the active plan/operator surface.
//!
//! The helpers here are intentionally pure: they only classify a call and do
//! not touch dispatch, history, or tool execution. A caller turns a positive
//! result into an advisory note; the result never blocks a call.
#![allow(dead_code)]

use serde_json::Value;

/// Shell first tokens that inspect state and do not mutate the workspace.
const READ_ONLY_TOOLS: [&str; 11] = [
    "rg",
    "fd",
    "grep",
    "ls",
    "cat",
    "bat",
    "sindexer",
    "memsearch",
    "jq",
    "yq",
    "sed",
];

/// `git` subcommands that only read repository state.
const READ_ONLY_GIT_SUBCOMMANDS: [&str; 9] = [
    "status",
    "diff",
    "log",
    "show",
    "rev-parse",
    "ls-files",
    "ls-remote",
    "branch",
    "blame",
];

/// Extracts path-like targets from free text, JSON arguments, or plan-step text.
///
/// Recognized forms are absolute paths (`/a/b`), cwd-relative paths (`./a/b`,
/// `../a/b`), and home-relative paths (`~/a/b`). Paths are returned in first
/// appearance order with duplicate text removed; no expansion or existence
/// check is performed.
pub(crate) fn extract_surface_paths(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for raw_token in text_tokens(text) {
        let Some(path) = path_token(&raw_token) else {
            continue;
        };
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

fn text_tokens(text: &str) -> Vec<String> {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        let mut tokens = Vec::new();
        collect_json_strings(&value, &mut tokens);
        return tokens;
    }
    text.split_whitespace().map(str::to_string).collect()
}

fn collect_json_strings(value: &Value, tokens: &mut Vec<String>) {
    match value {
        Value::String(string) => tokens.extend(string.split_whitespace().map(str::to_string)),
        Value::Array(values) => {
            for value in values {
                collect_json_strings(value, tokens);
            }
        }
        Value::Object(object) => {
            for value in object.values() {
                collect_json_strings(value, tokens);
            }
        }
        _ => {}
    }
}

/// Returns whether every target path lies outside the allowed surface.
///
/// Matching is component-prefix based after lexical normalization against
/// `cwd`, so `/a/b` allows `/a/b/file` but neither `/a/bb` nor `/a/bother`.
/// An empty allowed surface is treated as "no surface is known" and returns
/// `false`; callers decide separately whether that case should be silent.
pub(crate) fn is_out_of_scope(targets: &[String], allowed: &[String], cwd: &str) -> bool {
    if allowed.is_empty() || targets.is_empty() {
        return false;
    }
    let allowed: Vec<Vec<String>> = allowed
        .iter()
        .map(|path| normalize_path(path, cwd))
        .collect();
    targets.iter().all(|target| {
        let target = normalize_path(target, cwd);
        !allowed
            .iter()
            .any(|prefix| prefix.len() <= target.len() && prefix[..] == target[..prefix.len()])
    })
}

/// Whether this call is a mutating/artifact call that can produce a drift note.
///
/// Patch and write tools always qualify. For a shell call, a first token that
/// is not a known read-only command qualifies; read-only discovery commands,
/// read-only `git` subcommands, and non-in-place `sed` stay silent.
pub(crate) fn should_note(tool_name: &str, arguments: &str) -> bool {
    let lowered = tool_name.to_lowercase();
    if lowered.contains("apply_patch") || lowered.contains("write_file") {
        return true;
    }

    let Some(command) = shell_command(arguments) else {
        return false;
    };
    let Some(first) = command.split_whitespace().next().map(str::to_lowercase) else {
        return false;
    };
    match first.as_str() {
        "git" => {
            let mut words = command.split_whitespace();
            let _git = words.next();
            match words.next().map(str::to_lowercase).as_deref() {
                Some(subcommand) => !READ_ONLY_GIT_SUBCOMMANDS.contains(&subcommand),
                None => true,
            }
        }
        "sed" => command
            .split_whitespace()
            .any(|word| word == "-i" || word == "--in-place"),
        tool => !READ_ONLY_TOOLS.contains(&tool),
    }
}

/// Renders the one-line advisory note for an out-of-scope target.
pub(crate) fn surface_note(target: &str) -> String {
    format!(
        "Note: tool call targeted {target}, which is outside the current plan steps and \
         latest operator ask. Verify this is required before continuing."
    )
}

fn path_token(raw_token: &str) -> Option<String> {
    let mut token = raw_token
        .trim_matches(|ch: char| {
            matches!(
                ch,
                '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';'
            )
        })
        .rsplit('=')
        .next()
        .unwrap_or(raw_token);
    token = token.trim_matches(|ch: char| {
        matches!(
            ch,
            '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';'
        )
    });
    let token = token.trim_end_matches(|ch: char| matches!(ch, '.' | ':' | '!'));
    if token.starts_with('/')
        || token.starts_with("./")
        || token.starts_with("../")
        || token == "~"
        || token.starts_with("~/")
    {
        Some(token.to_string())
    } else {
        None
    }
}

fn shell_command(arguments: &str) -> Option<String> {
    let value: Value = serde_json::from_str(arguments).ok()?;
    let object = value.as_object()?;
    for key in ["command", "cmd"] {
        match object.get(key)? {
            Value::String(command) => return Some(command.clone()),
            Value::Array(parts) => {
                let mut words = Vec::with_capacity(parts.len());
                for part in parts {
                    let Value::String(word) = part else {
                        return None;
                    };
                    words.push(word.as_str());
                }
                if !words.is_empty() {
                    return Some(words.join(" "));
                }
            }
            _ => continue,
        }
    }
    None
}

/// Lexically normalizes a path token against `cwd`.
///
/// This never touches the filesystem: `..` removes the preceding component,
/// `.` is dropped, and relative paths are anchored at `cwd`. A `~` token is
/// kept as its own root so two home-relative paths compare without reading
/// machine state.
fn normalize_path(path: &str, cwd: &str) -> Vec<String> {
    let cwd = normalize_root(cwd);
    let absolute_root = vec!["".to_string()];
    let (root, rest) = if path.starts_with('/') {
        (absolute_root, &path[1..])
    } else if path == "~" || path.starts_with("~/") {
        (
            vec!["~".to_string()],
            path.trim_start_matches('~').trim_start_matches('/'),
        )
    } else {
        (cwd, path.trim_start_matches("./"))
    };

    let mut components = root;
    for component in rest.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            component => components.push(component.to_string()),
        }
    }
    components
}

fn normalize_root(cwd: &str) -> Vec<String> {
    if cwd.starts_with('/') {
        vec!["".to_string()]
    } else if cwd == "~" || cwd.starts_with("~/") {
        vec!["~".to_string()]
    } else {
        cwd.split('/')
            .filter(|component| !component.is_empty() && *component != ".")
            .map(str::to_string)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn extracts_absolute_relative_and_home_paths() {
        assert_eq!(
            extract_surface_paths(
                "read /tmp/report.json then ./src/main.rs, ../config.toml and ~/.codex/config.toml"
            ),
            vec![
                "/tmp/report.json",
                "./src/main.rs",
                "../config.toml",
                "~/.codex/config.toml",
            ]
        );
    }

    #[test]
    fn extracts_paths_from_json_arguments_and_deduplicates() {
        let arguments = r#"{"path":"/repo/a.txt","workdir":"/repo","other":"x"}"#;
        assert_eq!(
            extract_surface_paths(arguments),
            vec!["/repo/a.txt", "/repo"]
        );
        assert_eq!(
            extract_surface_paths("/repo/a.txt /repo/a.txt"),
            vec!["/repo/a.txt"]
        );
    }

    #[test]
    fn ignores_words_that_are_not_path_tokens() {
        assert_eq!(
            extract_surface_paths("write the file and rerun tests"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn component_prefix_match_respects_path_boundaries() {
        assert!(!is_out_of_scope(
            &["/a/b/file.txt".to_string()],
            &["/a/b".to_string()],
            "/"
        ));
        assert!(is_out_of_scope(
            &["/a/bb/file.txt".to_string()],
            &["/a/b".to_string()],
            "/"
        ));
        assert!(is_out_of_scope(
            &["/a/bother.txt".to_string()],
            &["/a/b".to_string()],
            "/"
        ));
    }

    #[test]
    fn normalizes_targets_and_allowed_paths_against_cwd() {
        assert!(!is_out_of_scope(
            &["./core/src/lib.rs".to_string()],
            &["core".to_string()],
            "/repo"
        ));
        assert!(!is_out_of_scope(
            &["/repo/core/../docs/x.md".to_string()],
            &["/repo/docs".to_string()],
            "/"
        ));
        assert!(is_out_of_scope(
            &["../outside.txt".to_string()],
            &["/repo/src".to_string()],
            "/repo/src/deep"
        ));
    }

    #[test]
    fn home_relative_paths_share_a_virtual_root() {
        assert!(!is_out_of_scope(
            &["~/.codex/config.toml".to_string()],
            &["~/.codex".to_string()],
            "/repo"
        ));
        assert!(is_out_of_scope(
            &["~/.cache/model.bin".to_string()],
            &["~/.codex".to_string()],
            "/repo"
        ));
    }

    #[test]
    fn empty_allowed_surface_is_silent() {
        assert!(!is_out_of_scope(
            &["/outside/file".to_string()],
            &[],
            "/repo"
        ));
    }

    #[test]
    fn every_target_must_be_outside_to_signal() {
        assert!(!is_out_of_scope(
            &["/outside/file".to_string(), "/a/b/file".to_string()],
            &["/a/b".to_string()],
            "/"
        ));
    }

    #[test]
    fn notes_patch_and_write_tools() {
        assert!(should_note("apply_patch", "{}"));
        assert!(should_note("write_file", r#"{"path":"/tmp/x"}"#));
        assert!(!should_note("read_file", r#"{"path":"/tmp/x"}"#));
    }

    #[test]
    fn notes_mutating_shell_commands() {
        assert!(should_note(
            "shell",
            r#"{"command":["cargo","test","-p","codex-core"]}"#
        ));
        assert!(should_note(
            "exec_command",
            r#"{"command":"sed -i 's/a/b/' /repo/file"}"#
        ));
    }

    #[test]
    fn stays_silent_for_known_read_only_shell_commands() {
        for command in [
            r#"{"command":["rg","pattern","/repo"]}"#,
            r#"{"command":["fd","drift_signal","/repo"]}"#,
            r#"{"command":"ls /repo"}"#,
            r#"{"command":"cat /repo/file"}"#,
            r#"{"command":["sindexer","search","/repo","drift"]}"#,
            r#"{"command":["memsearch","drift"]}"#,
            r#"{"command":["jq",".path","/repo/file.json"]}"#,
            r#"{"command":["yq",".path","/repo/file.yaml"]}"#,
            r#"{"command":["sed","'s/a/b/'","/repo/file"]}"#,
        ] {
            assert!(!should_note("shell", command), "{command}");
        }
    }

    #[test]
    fn distinguishes_read_only_and_mutating_git_subcommands() {
        for command in [
            r#"{"command":["git","status","--short"]}"#,
            r#"{"command":["git","diff"]}"#,
            r#"{"command":["git","log","-1"]}"#,
            r#"{"command":["git","show","HEAD"]}"#,
            r#"{"command":["git","rev-parse","HEAD"]}"#,
            r#"{"command":["git","ls-files"]}"#,
            r#"{"command":["git","ls-remote"]}"#,
            r#"{"command":["git","blame","file"]}"#,
        ] {
            assert!(!should_note("shell", command), "{command}");
        }
        for command in [
            r#"{"command":["git","add","file"]}"#,
            r#"{"command":["git","commit","-m","x"]}"#,
            r#"{"command":["git","push"]}"#,
        ] {
            assert!(should_note("shell", command), "{command}");
        }
    }

    #[test]
    fn non_shell_tools_without_patch_names_are_silent() {
        assert!(!should_note("view_image", r#"{"path":"/tmp/image.png"}"#));
        assert!(!should_note("update_plan", r#"{"plan":[]}"#));
    }

    #[test]
    fn renders_the_advisory_note() {
        assert_eq!(
            surface_note("/outside/file"),
            "Note: tool call targeted /outside/file, which is outside the current plan steps \
             and latest operator ask. Verify this is required before continuing."
        );
    }
}
