//! Unit tests for deterministic warning triage, grouping, persistent suppression, and JSONL logging.

use super::*;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

fn msg(source: &str, details: &str) -> WarningEntry {
    WarningEntry {
        id: WarningId::Message(details.to_string()),
        source: source.to_string(),
        details: details.to_string(),
    }
}

#[test]
fn auto_dismisses_known_instruction_size_noise_and_logs_it() {
    let dir = TempDir::new().unwrap();
    let mut engine =
        WarningTriageEngine::for_codex_home(dir.path().to_path_buf(), dir.path().to_path_buf());
    let dismissed = BTreeMap::new();
    let entries = vec![
        msg(
            "Startup",
            "Combined user instructions use 99763 bytes, above the 32768-byte `project_doc_max_bytes` setting. The total includes global and thread instructions.",
        ),
        msg("Startup", "Config error: invalid TOML at line 4"),
    ];

    let visible = engine.process(entries, &dismissed);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].details, "Config error: invalid TOML at line 4");

    let log_text = std::fs::read_to_string(dir.path().join(LOG_FILENAME)).unwrap();
    let lines: Vec<serde_json::Value> = log_text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["disposition"], "auto_dismiss");
    assert_eq!(lines[0]["category"], "instruction_size_notice");
    assert_eq!(lines[1]["disposition"], "surface");
    assert_eq!(lines[1]["category"], "config_error");
}

#[test]
fn collapses_twenty_skill_errors_into_one_grouped_warning() {
    let mut engine = WarningTriageEngine::default();
    let dismissed = BTreeMap::new();
    let mut entries: Vec<WarningEntry> = (0..20)
        .map(|i| {
            msg(
                "Startup",
                &format!("/repo/.agents/skills/skill-{i}/SKILL.md: missing description"),
            )
        })
        .collect();
    entries.push(WarningEntry {
        id: WarningId::McpServer("github".into()),
        source: "MCP · github".into(),
        details: "MCP github failed to start".into(),
    });

    let visible = engine.process(entries, &dismissed);
    assert_eq!(visible.len(), 2);
    assert_eq!(visible[0].source, "MCP · github");
    assert_eq!(visible[1].source, "Startup · Skills (×20)");
    assert!(visible[1].details.contains("Collapsed 20 warnings"));
    assert!(visible[1].details.contains("... and 12 more"));
}

#[test]
fn persistent_suppression_survives_engine_restart_and_suppresses_group() {
    let dir = TempDir::new().unwrap();
    let mut engine =
        WarningTriageEngine::for_codex_home(dir.path().to_path_buf(), dir.path().to_path_buf());
    let dismissed = BTreeMap::new();
    let entries = vec![
        msg("Startup", "/a/SKILL.md: invalid frontmatter"),
        msg("Startup", "/b/SKILL.md: missing name"),
        msg("Deprecation", "`[features].multi_agent` is deprecated."),
    ];

    let visible = engine.process(entries.clone(), &dismissed);
    assert_eq!(visible.len(), 2);

    // Suppress both the deprecation notice and the collapsed skill group persistently.
    engine.suppress_entries(&visible, "user_suppress", "acknowledged");

    let mut restarted =
        WarningTriageEngine::for_codex_home(dir.path().to_path_buf(), dir.path().to_path_buf());
    let visible_after = restarted.process(entries, &dismissed);
    assert!(visible_after.is_empty());
}

#[test]
fn user_toml_rules_override_builtin_classification() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join(RULES_FILENAME),
        r#"
[[rules]]
name = "ignore_multi_agent_deprecation"
action = "auto_dismiss"
pattern = "multi_agent.*deprecated"

[[rules]]
name = "keep_instruction_size"
action = "surface"
pattern = "project_doc_max_bytes"
"#,
    )
    .unwrap();

    let mut engine =
        WarningTriageEngine::for_codex_home(dir.path().to_path_buf(), dir.path().to_path_buf());
    let dismissed = BTreeMap::new();
    let entries = vec![
        msg("Startup", "`[features].multi_agent` is deprecated."),
        msg(
            "Startup",
            "Combined user instructions use 99763 bytes, above the 32768-byte `project_doc_max_bytes` setting.",
        ),
    ];

    let visible = engine.process(entries, &dismissed);
    assert_eq!(visible.len(), 1);
    assert!(visible[0].details.contains("project_doc_max_bytes"));
}

#[test]
fn template_normalization_is_stable_across_paths_numbers_and_uuids() {
    let a = normalize_warning_template(
        "Thread 01a2343e-db34-76b1-9283-8ac358afa196 failed at /Users/kearm/repo/foo.rs after 42 ms",
    );
    let b = normalize_warning_template(
        "Thread ffffffff-1111-2222-3333-444444444444 failed at /tmp/other/bar.rs after 999 ms",
    );
    assert_eq!(a, b);
    assert_eq!(
        a,
        "Thread <uuid> failed at <path> after <num> ms"
    );
}
