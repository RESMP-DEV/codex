//! Deterministic intake triage, template grouping, persistent suppression, and JSONL telemetry
//! for TUI warnings. Keeps raw details intact in the transcript while preventing 20+ repetitive
//! or low-signal notices from flooding the footer badge and one-by-one viewer.

use crate::history_cell::WarningEntry;
use crate::history_cell::WarningId;
use chrono::Utc;
use regex_lite::Regex;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

const RULES_FILENAME: &str = "warning-triage.toml";
const STATE_FILENAME: &str = "warning-triage-state.json";
const LOG_FILENAME: &str = "warnings.jsonl";
const LOG_ROTATED_FILENAME: &str = "warnings.jsonl.1";
const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
const STATE_RELOAD_INTERVAL: Duration = Duration::from_secs(2);
const GROUP_ID_PREFIX: &str = "triage-group:";
const MAX_COLLAPSED_SAMPLES: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TriageDisposition {
    Surface,
    AutoDismiss,
    PersistedSuppress,
    Collapse { group_key: String, title: String },
}

impl TriageDisposition {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Surface => "surface",
            Self::AutoDismiss => "auto_dismiss",
            Self::PersistedSuppress => "persisted_suppress",
            Self::Collapse { .. } => "collapse",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TriageDecision {
    pub(crate) category: String,
    pub(crate) pattern_id: String,
    pub(crate) exact_hash: String,
    pub(crate) template: String,
    pub(crate) disposition: TriageDisposition,
    pub(crate) rule: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct TriageRulesFile {
    #[serde(default)]
    rules: Vec<UserRuleConfig>,
}

#[derive(Clone, Debug, Deserialize)]
struct UserRuleConfig {
    name: String,
    action: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    pattern: Option<String>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Clone, Debug)]
struct CompiledUserRule {
    name: String,
    action: UserRuleAction,
    source_prefix: Option<String>,
    regex: Option<Regex>,
}

#[derive(Clone, Debug)]
enum UserRuleAction {
    AutoDismiss,
    Surface,
    Collapse { group_key: String, title: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SuppressedPatternRecord {
    pub(crate) category: String,
    pub(crate) template: String,
    pub(crate) origin: String,
    pub(crate) reason: String,
    pub(crate) updated_at: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct TriageStateFile {
    #[serde(default = "default_schema_version")]
    pub(crate) schema_version: u32,
    #[serde(default)]
    pub(crate) suppressed_patterns: BTreeMap<String, SuppressedPatternRecord>,
    #[serde(default)]
    pub(crate) classifications: BTreeMap<String, serde_json::Value>,
}

fn default_schema_version() -> u32 {
    1
}

#[derive(Serialize)]
struct WarningLogRecord<'a> {
    ts: String,
    pid: u32,
    cwd: Option<&'a str>,
    source: &'a str,
    category: &'a str,
    pattern_id: &'a str,
    exact_hash: &'a str,
    template: &'a str,
    disposition: &'a str,
    rule: &'a str,
    details: &'a str,
}

#[derive(Default)]
pub(crate) struct WarningTriageEngine {
    codex_home: Option<PathBuf>,
    cwd: Option<PathBuf>,
    user_rules: Vec<CompiledUserRule>,
    state: TriageStateFile,
    rules_mtime: Option<SystemTime>,
    state_mtime: Option<SystemTime>,
    last_reload_check: Option<Instant>,
    logged_hashes: HashSet<String>,
    /// Maps rendered entry ID -> (pattern_id, category, template) so `s` persists accurately.
    active_patterns: BTreeMap<WarningId, (String, String, String)>,
}

impl WarningTriageEngine {
    pub(crate) fn for_codex_home(codex_home: PathBuf, cwd: PathBuf) -> Self {
        let mut engine = Self {
            codex_home: Some(codex_home),
            cwd: Some(cwd),
            ..Self::default()
        };
        engine.force_reload();
        engine
    }

    /// Reloads `warning-triage.toml` and `warning-triage-state.json` if their mtime changed.
    /// Returns `true` when rules or persisted suppressions changed.
    pub(crate) fn reload_if_changed(&mut self) -> bool {
        if self.codex_home.is_none() {
            return false;
        }
        let now = Instant::now();
        if self
            .last_reload_check
            .is_some_and(|prev| now.duration_since(prev) < STATE_RELOAD_INTERVAL)
        {
            return false;
        }
        self.last_reload_check = Some(now);
        self.reload_from_disk()
    }

    pub(crate) fn force_reload(&mut self) -> bool {
        self.last_reload_check = Some(Instant::now());
        self.reload_from_disk()
    }

    fn reload_from_disk(&mut self) -> bool {
        let Some(codex_home) = &self.codex_home else {
            return false;
        };
        let mut changed = false;

        let rules_path = codex_home.join(RULES_FILENAME);
        let rules_mtime = file_mtime(&rules_path);
        if rules_mtime != self.rules_mtime {
            self.rules_mtime = rules_mtime;
            self.user_rules = load_user_rules(&rules_path);
            changed = true;
        }

        let state_path = codex_home.join(STATE_FILENAME);
        let state_mtime = file_mtime(&state_path);
        if state_mtime != self.state_mtime {
            self.state_mtime = state_mtime;
            self.state = load_state_file(&state_path);
            changed = true;
        }

        changed
    }

    /// Applies deterministic triage, persistent suppression, grouping, and JSONL telemetry
    /// to a list of raw `WarningEntry` items (already excluding session-dismissed non-grouped items).
    pub(crate) fn process(
        &mut self,
        raw_entries: Vec<WarningEntry>,
        session_dismissed: &BTreeMap<WarningId, String>,
    ) -> Vec<WarningEntry> {
        let mut out: Vec<WarningEntry> = Vec::new();
        let mut groups: BTreeMap<String, CollapsedGroup> = BTreeMap::new();
        let mut group_order: Vec<String> = Vec::new();
        self.active_patterns.clear();

        for entry in raw_entries {
            let decision = self.classify(&entry);
            self.record_observation(&entry, &decision);

            match &decision.disposition {
                TriageDisposition::AutoDismiss | TriageDisposition::PersistedSuppress => {
                    continue;
                }
                TriageDisposition::Surface => {
                    if session_dismissed.get(&entry.id) == Some(&entry.details) {
                        continue;
                    }
                    self.active_patterns.insert(
                        entry.id.clone(),
                        (decision.pattern_id, decision.category, decision.template),
                    );
                    out.push(entry);
                }
                TriageDisposition::Collapse { group_key, title } => {
                    let group_pattern_id = group_pattern_id(group_key);
                    if self.state.suppressed_patterns.contains_key(&group_pattern_id)
                        || self.state.suppressed_patterns.contains_key(&decision.pattern_id)
                    {
                        continue;
                    }
                    if session_dismissed.get(&entry.id) == Some(&entry.details) {
                        continue;
                    }
                    if !groups.contains_key(group_key) {
                        group_order.push(group_key.clone());
                        groups.insert(
                            group_key.clone(),
                            CollapsedGroup {
                                group_key: group_key.clone(),
                                title: title.clone(),
                                category: decision.category.clone(),
                                entries: Vec::new(),
                            },
                        );
                    }
                    if let Some(group) = groups.get_mut(group_key) {
                        group.entries.push((entry, decision));
                    }
                }
            }
        }

        for group_key in group_order {
            let Some(group) = groups.remove(&group_key) else {
                continue;
            };
            if group.entries.is_empty() {
                continue;
            }
            if group.entries.len() == 1 {
                let (entry, decision) = group.entries.into_iter().next().unwrap();
                if session_dismissed.get(&entry.id) == Some(&entry.details) {
                    continue;
                }
                self.active_patterns.insert(
                    entry.id.clone(),
                    (decision.pattern_id, decision.category, decision.template),
                );
                out.push(entry);
            } else {
                let grouped = group.into_warning_entry();
                if session_dismissed.get(&grouped.id) == Some(&grouped.details) {
                    continue;
                }
                let pid = group_pattern_id(&group_key);
                self.active_patterns.insert(
                    grouped.id.clone(),
                    (
                        pid,
                        group_key.clone(),
                        format!("Collapsed group: {}", grouped.source),
                    ),
                );
                out.push(grouped);
            }
        }

        out
    }

    /// Persists suppression for the supplied entries (triggered by `s` in `WarningsView`).
    pub(crate) fn suppress_entries(&mut self, entries: &[WarningEntry], origin: &str, reason: &str) {
        if entries.is_empty() {
            return;
        }
        let now = Utc::now().to_rfc3339();
        for entry in entries {
            let (pattern_id, category, template) = self
                .active_patterns
                .get(&entry.id)
                .cloned()
                .unwrap_or_else(|| {
                    if let WarningId::Message(id) = &entry.id
                        && let Some(group_key) = id.strip_prefix(GROUP_ID_PREFIX)
                    {
                        return (
                            group_pattern_id(group_key),
                            group_key.to_string(),
                            format!("Collapsed group: {}", entry.source),
                        );
                    }
                    let decision = self.classify(entry);
                    (decision.pattern_id, decision.category, decision.template)
                });
            self.state.suppressed_patterns.insert(
                pattern_id,
                SuppressedPatternRecord {
                    category,
                    template,
                    origin: origin.to_string(),
                    reason: reason.to_string(),
                    updated_at: now.clone(),
                },
            );
        }
        self.save_state_file();
    }

    pub(crate) fn classify(&self, entry: &WarningEntry) -> TriageDecision {
        let template = normalize_warning_template(&entry.details);
        let exact_hash = short_sha256(&format!("{}\n{}", entry.source, entry.details));

        // 1. User-defined rules from `$CODEX_HOME/warning-triage.toml` take highest priority.
        for rule in &self.user_rules {
            if let Some(prefix) = &rule.source_prefix
                && !entry.source.starts_with(prefix)
            {
                continue;
            }
            if let Some(regex) = &rule.regex
                && !regex.is_match(&entry.details)
            {
                continue;
            }
            let (category, disposition, pattern_id) = match &rule.action {
                UserRuleAction::AutoDismiss => (
                    rule.name.clone(),
                    TriageDisposition::AutoDismiss,
                    pattern_hash(&entry.source, &template),
                ),
                UserRuleAction::Surface => (
                    rule.name.clone(),
                    TriageDisposition::Surface,
                    pattern_hash(&entry.source, &template),
                ),
                UserRuleAction::Collapse { group_key, title } => (
                    group_key.clone(),
                    TriageDisposition::Collapse {
                        group_key: group_key.clone(),
                        title: title.clone(),
                    },
                    group_pattern_id(group_key),
                ),
            };
            return TriageDecision {
                category,
                pattern_id,
                exact_hash,
                template,
                disposition,
                rule: format!("user:{}", rule.name),
            };
        }

        // 2. Built-in deterministic classification.
        let (category, base_disposition, rule) = classify_builtin(entry);
        let pattern_id = match &base_disposition {
            TriageDisposition::Collapse { group_key, .. } => {
                // Keep per-entry pattern_id for singletons while still honoring group suppression.
                let individual = pattern_hash(&entry.source, &template);
                if self
                    .state
                    .suppressed_patterns
                    .contains_key(&group_pattern_id(group_key))
                {
                    group_pattern_id(group_key)
                } else {
                    individual
                }
            }
            _ => pattern_hash(&entry.source, &template),
        };

        let disposition = if matches!(base_disposition, TriageDisposition::AutoDismiss) {
            TriageDisposition::AutoDismiss
        } else if self.state.suppressed_patterns.contains_key(&pattern_id)
            || self.state.suppressed_patterns.contains_key(&exact_hash)
        {
            TriageDisposition::PersistedSuppress
        } else {
            base_disposition
        };

        TriageDecision {
            category: category.to_string(),
            pattern_id,
            exact_hash,
            template,
            disposition,
            rule: rule.to_string(),
        }
    }

    fn record_observation(&mut self, entry: &WarningEntry, decision: &TriageDecision) {
        let Some(codex_home) = &self.codex_home else {
            return;
        };
        let dedup_key = format!("{}:{}", decision.exact_hash, decision.disposition.as_str());
        if !self.logged_hashes.insert(dedup_key) {
            return;
        }
        let log_path = codex_home.join(LOG_FILENAME);
        if let Ok(meta) = std::fs::metadata(&log_path)
            && meta.len() >= LOG_MAX_BYTES
        {
            let rotated = codex_home.join(LOG_ROTATED_FILENAME);
            let _ = std::fs::rename(&log_path, rotated);
        }
        let record = WarningLogRecord {
            ts: Utc::now().to_rfc3339(),
            pid: std::process::id(),
            cwd: self.cwd.as_deref().and_then(Path::to_str),
            source: &entry.source,
            category: &decision.category,
            pattern_id: &decision.pattern_id,
            exact_hash: &decision.exact_hash,
            template: &decision.template,
            disposition: decision.disposition.as_str(),
            rule: &decision.rule,
            details: &entry.details,
        };
        if let Ok(line) = serde_json::to_string(&record)
            && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&log_path)
        {
            let _ = writeln!(file, "{line}");
        }
    }

    fn save_state_file(&mut self) {
        let Some(codex_home) = &self.codex_home else {
            return;
        };
        let state_path = codex_home.join(STATE_FILENAME);
        let tmp_path = codex_home.join(format!("{STATE_FILENAME}.tmp.{}", std::process::id()));
        if let Ok(payload) = serde_json::to_string_pretty(&self.state)
            && std::fs::write(&tmp_path, payload).is_ok()
            && std::fs::rename(&tmp_path, &state_path).is_ok()
        {
            self.state_mtime = file_mtime(&state_path);
        } else {
            let _ = std::fs::remove_file(&tmp_path);
        }
    }
}

struct CollapsedGroup {
    group_key: String,
    title: String,
    category: String,
    entries: Vec<(WarningEntry, TriageDecision)>,
}

impl CollapsedGroup {
    fn into_warning_entry(self) -> WarningEntry {
        let count = self.entries.len();
        let base_source = self
            .entries
            .first()
            .map(|(entry, _)| entry.source.as_str())
            .unwrap_or("Warning");
        let source = format!("{base_source} · {} (×{count})", self.title);
        let mut lines = vec![format!(
            "Collapsed {count} warnings in `{}` ({}). Press `d` to dismiss all, `s` to suppress this category persistently, or Ctrl+T for full transcript.",
            self.category, self.title
        )];
        lines.push(String::new());
        for (idx, (entry, _)) in self.entries.iter().take(MAX_COLLAPSED_SAMPLES).enumerate() {
            let first_line = entry
                .details
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or(entry.details.as_str());
            lines.push(format!("{}. {first_line}", idx + 1));
        }
        if count > MAX_COLLAPSED_SAMPLES {
            lines.push(format!(
                "... and {} more (all recorded in ~/.codex/{LOG_FILENAME}).",
                count - MAX_COLLAPSED_SAMPLES
            ));
        }
        WarningEntry {
            id: WarningId::Message(format!("{GROUP_ID_PREFIX}{}", self.group_key)),
            source,
            details: lines.join("\n"),
        }
    }
}

fn classify_builtin(entry: &WarningEntry) -> (&'static str, TriageDisposition, &'static str) {
    let d = entry.details.as_str();

    // High-signal classes: always surface individually so real faults are never hidden.
    if matches!(entry.id, WarningId::McpServer(_)) {
        return (
            "mcp_failure",
            TriageDisposition::Surface,
            "builtin:mcp_failure",
        );
    }
    if d.contains("Failed to save the conversation transcript") {
        return (
            "transcript_save_failure",
            TriageDisposition::Surface,
            "builtin:transcript_save_failure",
        );
    }
    if d.contains("couldn't save diagnostic logs") {
        return (
            "log_db_write_failure",
            TriageDisposition::Surface,
            "builtin:log_db_write_failure",
        );
    }
    if d.contains("Credential masking is unavailable") {
        return (
            "credential_masking_unavailable",
            TriageDisposition::Surface,
            "builtin:credential_masking_unavailable",
        );
    }
    if d.contains("Config error") || d.contains("Failed to apply execpolicy") {
        return (
            "config_error",
            TriageDisposition::Surface,
            "builtin:config_error",
        );
    }
    if d.contains("limit remains") && d.contains("/status") {
        return (
            "quota_limit",
            TriageDisposition::Surface,
            "builtin:quota_limit",
        );
    }
    if d.contains("codex migrate-nfs-db") {
        return (
            "nfs_migration",
            TriageDisposition::Surface,
            "builtin:nfs_migration",
        );
    }

    // Known low-signal recurring notices: auto-dismiss at intake (still logged to warnings.jsonl).
    if d.contains("Combined user instructions use ") && d.contains("project_doc_max_bytes") {
        return (
            "instruction_size_notice",
            TriageDisposition::AutoDismiss,
            "builtin:instruction_size_notice",
        );
    }
    if d.contains("Under-development features enabled:") {
        return (
            "unstable_features_notice",
            TriageDisposition::AutoDismiss,
            "builtin:unstable_features_notice",
        );
    }

    // High-volume repetitive classes: collapse multiple instances into a single grouped entry.
    if d.contains("SKILL.md") || (d.starts_with("Skipped loading ") && d.contains("skill")) {
        return (
            "skill_load_error",
            TriageDisposition::Collapse {
                group_key: "skill_load_error".into(),
                title: "Skills".into(),
            },
            "builtin:collapse_skill_load_error",
        );
    }
    if d.starts_with("Falling back from WebSockets to HTTPS transport") {
        return (
            "websocket_fallback",
            TriageDisposition::Collapse {
                group_key: "websocket_fallback".into(),
                title: "Transport fallback".into(),
            },
            "builtin:collapse_websocket_fallback",
        );
    }
    if d.starts_with("Model metadata for `") && d.contains("Defaulting to fallback metadata") {
        return (
            "fallback_model_metadata",
            TriageDisposition::Collapse {
                group_key: "fallback_model_metadata".into(),
                title: "Model metadata".into(),
            },
            "builtin:collapse_fallback_model_metadata",
        );
    }
    if d.starts_with("This session was recorded with model `") {
        return (
            "resume_model_mismatch",
            TriageDisposition::Collapse {
                group_key: "resume_model_mismatch".into(),
                title: "Resume model mismatch".into(),
            },
            "builtin:collapse_resume_model_mismatch",
        );
    }
    if d.starts_with("Ignored invalid status line ")
        || d.starts_with("Ignored invalid terminal title ")
    {
        return (
            "invalid_ui_items",
            TriageDisposition::Collapse {
                group_key: "invalid_ui_items".into(),
                title: "Status/Title items".into(),
            },
            "builtin:collapse_invalid_ui_items",
        );
    }
    if matches!(entry.id, WarningId::StatuslineDiscovery(_)) {
        return (
            "statusline_discovery",
            TriageDisposition::Collapse {
                group_key: "statusline_discovery".into(),
                title: "Status line discovery".into(),
            },
            "builtin:collapse_statusline_discovery",
        );
    }

    let fallback_category = match entry.source.as_str() {
        "Deprecation" => "deprecation",
        "Startup" => "startup",
        _ => "warning",
    };
    (
        fallback_category,
        TriageDisposition::Surface,
        "default:surface",
    )
}

pub(crate) fn normalize_warning_template(details: &str) -> String {
    static RE_UUID: OnceLock<Regex> = OnceLock::new();
    static RE_PATH: OnceLock<Regex> = OnceLock::new();
    static RE_NUM: OnceLock<Regex> = OnceLock::new();
    static RE_WS: OnceLock<Regex> = OnceLock::new();

    let re_uuid = RE_UUID.get_or_init(|| {
        Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
            .expect("valid uuid regex")
    });
    let re_path = RE_PATH.get_or_init(|| {
        Regex::new(r"/(?:[A-Za-z0-9._~-]+/)+[A-Za-z0-9._~-]+").expect("valid path regex")
    });
    let re_num = RE_NUM.get_or_init(|| Regex::new(r"\b\d+\b").expect("valid num regex"));
    let re_ws = RE_WS.get_or_init(|| Regex::new(r"\s+").expect("valid ws regex"));

    let s = re_uuid.replace_all(details.trim(), "<uuid>");
    let s = re_path.replace_all(&s, "<path>");
    let s = re_num.replace_all(&s, "<num>");
    let s = re_ws.replace_all(&s, " ");
    s.chars().take(240).collect()
}

pub(crate) fn pattern_hash(source: &str, template: &str) -> String {
    short_sha256(&format!("{source}\n{template}"))
}

pub(crate) fn group_pattern_id(group_key: &str) -> String {
    format!("group:{group_key}")
}

fn short_sha256(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

fn load_user_rules(path: &Path) -> Vec<CompiledUserRule> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(parsed) = toml::from_str::<TriageRulesFile>(&raw) else {
        tracing::warn!(path = %path.display(), "Failed to parse warning-triage.toml");
        return Vec::new();
    };
    parsed
        .rules
        .into_iter()
        .filter_map(|rule| {
            let regex = match rule.pattern {
                Some(pat) => match Regex::new(&pat) {
                    Ok(re) => Some(re),
                    Err(err) => {
                        tracing::warn!(rule = %rule.name, error = %err, "Ignoring invalid regex in warning-triage.toml");
                        return None;
                    }
                },
                None => None,
            };
            let action = match rule.action.as_str() {
                "auto_dismiss" | "ignore" => UserRuleAction::AutoDismiss,
                "surface" | "keep" => UserRuleAction::Surface,
                "collapse" => {
                    let group_key = rule.group.unwrap_or_else(|| rule.name.clone());
                    let title = rule.title.unwrap_or_else(|| group_key.clone());
                    UserRuleAction::Collapse { group_key, title }
                }
                other => {
                    tracing::warn!(rule = %rule.name, action = other, "Ignoring unknown action in warning-triage.toml");
                    return None;
                }
            };
            Some(CompiledUserRule {
                name: rule.name,
                action,
                source_prefix: rule.source,
                regex,
            })
        })
        .collect()
}

fn load_state_file(path: &Path) -> TriageStateFile {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return TriageStateFile::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

#[cfg(test)]
#[path = "warning_triage_tests.rs"]
mod tests;
