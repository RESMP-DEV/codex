use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use sha1::Digest;
use sha1::Sha1;

use crate::compact::CompactedHistoryMetadata;
use crate::compact_retained_tool_outputs::is_retained_tool_output;
use crate::context::AgentMessageBoardNotification;
use crate::context::ContextualUserFragment;
use crate::context::ModelInstructions;
use crate::context::ModelSwitchInstructions;
use crate::context::RecommendedPluginsInstructions;
use crate::context::UserGoalUpdate;
use crate::context::UserInstructions;
use crate::context::world_state::CommandSessionsState;
use crate::context::world_state::EnvironmentsState;
use crate::context::world_state::WorldState;
use crate::context::world_state::split_prefix_updates;
use crate::context_manager::estimate_item_token_count;
use crate::context_manager::updates::merge_world_state_updates;
use crate::event_mapping::contextual_dev_fragments;
use crate::hook_runtime::PostCompactHookOutcome;
use crate::hook_runtime::PreCompactHookOutcome;
use crate::hook_runtime::run_post_compact_hooks;
use crate::hook_runtime::run_pre_compact_hooks;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use codex_analytics::CompactionTrigger;
use codex_api::CacheEconomicsSnapshot;
use codex_config::types::LocalEpochCompactionConfig;
use codex_history::ResponseItemEnvelope;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::ContextCompactionItem;
use codex_protocol::items::TurnItem;
use codex_protocol::items::parse_hook_prompt_fragment;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ReasoningItemContent;
use codex_protocol::models::ReasoningItemReasoningSummary;
use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::approx_tokens_from_byte_count;

const MAX_PREVIEW_LINE_CHARS: usize = 120;
const GIT_DIFF_PROTECT_MAX_BYTES: usize = 4_096;
const ESTIMATED_POINTER_BYTES: usize = 160;
const LOCAL_COMPACT_POINTER_PREFIX: &str = "[compacted locally:";
const MAX_SPOOL_PREFIX_BYTES: usize = 80;
const MIN_ALPHA: f64 = 1e-6;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AbsorbedTokenBreakdown {
    pub(crate) total_tokens: usize,
    pub(crate) protected_tokens: usize,
    pub(crate) evictable_output_tokens: usize,
    pub(crate) evictable_reasoning_tokens: usize,
    pub(crate) evictable_nudge_tokens: usize,
    pub(crate) evictable_tokens: usize,
    pub(crate) compacted_pointer_tokens: usize,
    pub(crate) evictable_output_count: usize,
    pub(crate) evictable_reasoning_count: usize,
    pub(crate) evictable_nudge_count: usize,
    pub(crate) keep_from_idx: usize,
}

impl AbsorbedTokenBreakdown {
    pub(crate) fn retained_tokens(&self) -> usize {
        self.protected_tokens
            .saturating_add(self.compacted_pointer_tokens)
            .min(self.total_tokens)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LocalEpochDecision {
    pub(crate) alpha: f64,
    pub(crate) beta: f64,
    pub(crate) rho: f64,
    pub(crate) k_star: f64,
    pub(crate) effort_in_cache_key: bool,
    pub(crate) effective_max_prompt_tokens: Option<u64>,
    pub(crate) evictable_tokens: usize,
    pub(crate) retained_tokens: usize,
    pub(crate) total_tokens: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LocalEpochResult {
    pub(crate) compacted_items: Vec<ResponseItemEnvelope>,
    pub(crate) pre_tokens: usize,
    pub(crate) post_tokens: usize,
    pub(crate) evicted_tokens: usize,
    pub(crate) evicted_outputs: usize,
    pub(crate) folded_outputs: usize,
    pub(crate) evicted_reasoning: usize,
    pub(crate) evicted_nudges: usize,
    pub(crate) spooled_outputs: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemClassification {
    Protected,
    StaleOutput,
    StaleReasoning,
    StaleNudgeOrWorldState,
    PartialNudgeMessage,
}

#[derive(Clone, Copy)]
struct CallInfo<'a> {
    tool_name: &'a str,
    args_or_input: Option<&'a str>,
}

/// The kind of call a call id belongs to.
///
/// Call ids are scoped by output kind, not globally, so an id on its own does
/// not identify a call: the same id can name a function call and a custom
/// tool call in one epoch, and a map keyed by the id alone resolves both of
/// them to the same call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CallKind {
    Function,
    Custom,
    LocalShell,
}

type CallInfoMap<'a> = HashMap<(CallKind, &'a str), CallInfo<'a>>;

fn compute_keep_from_idx(items: &[ResponseItemEnvelope], keep_recent_steps: usize) -> usize {
    if keep_recent_steps == 0 {
        return items.len();
    }
    let mut steps_seen = 0usize;
    let mut boundary = 0usize;
    for idx in (0..items.len()).rev() {
        let is_step_anchor = matches!(
            &items[idx].item,
            ResponseItem::FunctionCall { .. }
                | ResponseItem::CustomToolCall { .. }
                | ResponseItem::LocalShellCall { .. }
                | ResponseItem::AgentMessage { .. }
        ) || matches!(
            &items[idx].item,
            ResponseItem::Message { role, .. } if role == "assistant"
        );
        if is_step_anchor {
            steps_seen += 1;
            if steps_seen >= keep_recent_steps {
                boundary = idx;
                while boundary > 0
                    && matches!(items[boundary - 1].item, ResponseItem::Reasoning { .. })
                {
                    boundary -= 1;
                }
                break;
            }
        }
    }
    boundary
}

fn build_call_info_map(items: &[ResponseItemEnvelope]) -> CallInfoMap<'_> {
    let mut map: CallInfoMap<'_> = HashMap::with_capacity(items.len() / 2);
    for envelope in items {
        match &envelope.item {
            ResponseItem::FunctionCall {
                call_id,
                name,
                arguments,
                ..
            } => {
                map.insert(
                    (CallKind::Function, call_id.as_str()),
                    CallInfo {
                        tool_name: name.as_str(),
                        args_or_input: Some(arguments.as_str()),
                    },
                );
            }
            ResponseItem::CustomToolCall {
                call_id,
                name,
                input,
                ..
            } => {
                map.insert(
                    (CallKind::Custom, call_id.as_str()),
                    CallInfo {
                        tool_name: name.as_str(),
                        args_or_input: Some(input.as_str()),
                    },
                );
            }
            ResponseItem::LocalShellCall {
                call_id: Some(call_id),
                ..
            } => {
                map.insert(
                    (CallKind::LocalShell, call_id.as_str()),
                    CallInfo {
                        tool_name: "local_shell",
                        args_or_input: None,
                    },
                );
            }
            _ => {}
        }
    }
    map
}

fn is_protected_metadata(envelope: &ResponseItemEnvelope) -> bool {
    envelope
        .metadata
        .as_ref()
        .is_some_and(|m| m.retain_across_windows.unwrap_or(m.client_authored))
        || is_retained_tool_output(envelope)
}

fn is_protected_tool_name(tool_name: Option<&str>) -> bool {
    let Some(name) = tool_name else {
        return false;
    };
    let base = name.rsplit('.').next().unwrap_or(name);
    matches!(base, "apply_patch" | "update_plan")
}

fn is_local_compact_pointer(body: &FunctionCallOutputBody) -> bool {
    match body {
        FunctionCallOutputBody::Text(text) => text.starts_with(LOCAL_COMPACT_POINTER_PREFIX),
        FunctionCallOutputBody::ContentItems(items) => {
            for item in items {
                match item {
                    FunctionCallOutputContentItem::InputText { text } if text.is_empty() => {
                        continue;
                    }
                    FunctionCallOutputContentItem::InputText { text } => {
                        return text.starts_with(LOCAL_COMPACT_POINTER_PREFIX);
                    }
                    _ => return false,
                }
            }
            false
        }
    }
}

fn extract_evictable_output_text(body: &FunctionCallOutputBody) -> Option<Cow<'_, str>> {
    match body {
        FunctionCallOutputBody::Text(text) => {
            if text.starts_with(LOCAL_COMPACT_POINTER_PREFIX) {
                None
            } else {
                Some(Cow::Borrowed(text.as_str()))
            }
        }
        FunctionCallOutputBody::ContentItems(items) => {
            if items
                .iter()
                .any(|item| !matches!(item, FunctionCallOutputContentItem::InputText { .. }))
            {
                return None;
            }
            let mut out = String::new();
            for item in items {
                if let FunctionCallOutputContentItem::InputText { text } = item {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(text);
                }
            }
            if out.starts_with(LOCAL_COMPACT_POINTER_PREFIX) {
                None
            } else {
                Some(Cow::Owned(out))
            }
        }
    }
}

fn output_byte_len(body: &FunctionCallOutputBody) -> Option<usize> {
    match body {
        FunctionCallOutputBody::Text(text) => Some(text.len()),
        FunctionCallOutputBody::ContentItems(items) => {
            let mut total = 0usize;
            for (idx, item) in items.iter().enumerate() {
                match item {
                    FunctionCallOutputContentItem::InputText { text } => {
                        if idx > 0 {
                            total = total.saturating_add(1);
                        }
                        total = total.saturating_add(text.len());
                    }
                    _ => return None,
                }
            }
            Some(total)
        }
    }
}

fn output_starts_with_git_diff(body: &FunctionCallOutputBody) -> bool {
    match body {
        FunctionCallOutputBody::Text(text) => text.trim_start().starts_with("diff --git"),
        FunctionCallOutputBody::ContentItems(items) => items.iter().any(|item| {
            matches!(
                item,
                FunctionCallOutputContentItem::InputText { text }
                    if text.trim_start().starts_with("diff --git")
            )
        }),
    }
}

fn is_small_git_diff(
    raw_bytes: usize,
    call_args: Option<&str>,
    body: &FunctionCallOutputBody,
) -> bool {
    raw_bytes < GIT_DIFF_PROTECT_MAX_BYTES
        && (call_args.is_some_and(|args| args.contains("git diff"))
            || output_starts_with_git_diff(body))
}

fn is_runtime_hook_nudge_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    if trimmed.starts_with("RECEIPT NUDGE:")
        || trimmed.starts_with("PLAN FIRST:")
        || trimmed.starts_with("TASK LEDGER ANCHOR:")
    {
        return true;
    }
    if parse_hook_prompt_fragment(text).is_some()
        && (text.contains("RECEIPT NUDGE:")
            || text.contains("PLAN FIRST:")
            || text.contains("TASK LEDGER ANCHOR:"))
    {
        return true;
    }
    CommandSessionsState::matches_text(text)
}

fn is_agents_md_text(text: &str) -> bool {
    UserInstructions::matches_text(text)
}

fn find_latest_agents_md_idx(items: &[ResponseItemEnvelope]) -> Option<usize> {
    items.iter().enumerate().rev().find_map(|(idx, envelope)| {
        if is_protected_metadata(envelope) {
            return None;
        }
        let ResponseItem::Message { role, content, .. } = &envelope.item else {
            return None;
        };
        if role != "user" {
            return None;
        }
        content
            .iter()
            .any(|part| matches!(part, ContentItem::InputText { text } if is_agents_md_text(text)))
            .then_some(idx)
    })
}

fn is_superseded_message_part(
    part: &ContentItem,
    item_idx: usize,
    latest_agents_md_idx: Option<usize>,
) -> bool {
    let ContentItem::InputText { text } = part else {
        return false;
    };
    is_runtime_hook_nudge_text(text)
        || (is_agents_md_text(text) && Some(item_idx) != latest_agents_md_idx)
}

fn approx_tokens_usize(bytes: usize) -> usize {
    usize::try_from(approx_tokens_from_byte_count(bytes)).unwrap_or(usize::MAX)
}

fn estimate_envelope_tokens(envelope: &ResponseItemEnvelope) -> usize {
    let est = estimate_item_token_count(&envelope.item);
    if est > 0 {
        return usize::try_from(est).unwrap_or(usize::MAX);
    }
    if let ResponseItem::Reasoning {
        summary,
        content,
        encrypted_content,
        ..
    } = &envelope.item
    {
        let summary_bytes: usize = summary
            .iter()
            .map(|entry| match entry {
                ReasoningItemReasoningSummary::SummaryText { text } => text.len(),
            })
            .sum();
        let content_bytes: usize = content.as_ref().map_or(0, |entries| {
            entries
                .iter()
                .map(|entry| match entry {
                    ReasoningItemContent::ReasoningText { text }
                    | ReasoningItemContent::Text { text } => text.len(),
                })
                .sum()
        });
        let encrypted_bytes = encrypted_content.as_ref().map_or(0, String::len);
        return approx_tokens_usize(
            summary_bytes
                .saturating_add(content_bytes)
                .saturating_add(encrypted_bytes),
        );
    }
    0
}

fn classify_item(
    idx: usize,
    envelope: &ResponseItemEnvelope,
    keep_from_idx: usize,
    call_map: &CallInfoMap<'_>,
    latest_agents_md_idx: Option<usize>,
    cfg: &LocalEpochCompactionConfig,
) -> ItemClassification {
    if idx >= keep_from_idx || is_protected_metadata(envelope) {
        return ItemClassification::Protected;
    }
    match &envelope.item {
        ResponseItem::Reasoning { .. } => ItemClassification::StaleReasoning,
        ResponseItem::FunctionCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::LocalShellCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::WebSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. } => ItemClassification::Protected,
        ResponseItem::FunctionCallOutput {
            call_id,
            name,
            output,
            ..
        } => {
            // Outputs without a call_id (e.g., AdditionalContextState namespace="agent") are
            // unkeyed context items, not evictable tool call outputs.
            let Some(call_id) = call_id.as_deref() else {
                return ItemClassification::Protected;
            };
            if is_local_compact_pointer(&output.body) {
                return ItemClassification::Protected;
            }
            // A local-shell call reports its result through the function
            // output namespace, so its metadata is looked up there too.
            let call_info = call_map
                .get(&(CallKind::Function, call_id))
                .or_else(|| call_map.get(&(CallKind::LocalShell, call_id)))
                .copied();
            let tool_name = name.as_deref().or(call_info.map(|info| info.tool_name));
            if is_protected_tool_name(tool_name) {
                return ItemClassification::Protected;
            }
            let Some(raw_bytes) = output_byte_len(&output.body) else {
                return ItemClassification::Protected;
            };
            if raw_bytes < cfg.min_output_bytes
                || is_small_git_diff(
                    raw_bytes,
                    call_info.and_then(|info| info.args_or_input),
                    &output.body,
                )
            {
                return ItemClassification::Protected;
            }
            ItemClassification::StaleOutput
        }
        ResponseItem::CustomToolCallOutput {
            call_id,
            name,
            output,
            ..
        } => {
            if is_local_compact_pointer(&output.body) {
                return ItemClassification::Protected;
            }
            let call_info = call_map.get(&(CallKind::Custom, call_id.as_str())).copied();
            let tool_name = name.as_deref().or(call_info.map(|info| info.tool_name));
            if is_protected_tool_name(tool_name) {
                return ItemClassification::Protected;
            }
            let Some(raw_bytes) = output_byte_len(&output.body) else {
                return ItemClassification::Protected;
            };
            if raw_bytes < cfg.min_output_bytes
                || is_small_git_diff(
                    raw_bytes,
                    call_info.and_then(|info| info.args_or_input),
                    &output.body,
                )
            {
                return ItemClassification::Protected;
            }
            ItemClassification::StaleOutput
        }
        ResponseItem::Message { role, content, .. } if role == "user" || role == "developer" => {
            if content.is_empty() {
                return ItemClassification::Protected;
            }
            let superseded_count = content
                .iter()
                .filter(|part| is_superseded_message_part(part, idx, latest_agents_md_idx))
                .count();
            if superseded_count == 0 {
                ItemClassification::Protected
            } else if superseded_count == content.len() {
                ItemClassification::StaleNudgeOrWorldState
            } else {
                ItemClassification::PartialNudgeMessage
            }
        }
        _ => ItemClassification::Protected,
    }
}

/// Analyzes an ordered history slice and classifies token mass into protected vs evictable classes.
pub(crate) fn analyze_absorbed_tokens(
    items: &[ResponseItemEnvelope],
    cfg: &LocalEpochCompactionConfig,
) -> AbsorbedTokenBreakdown {
    let keep_from_idx = compute_keep_from_idx(items, cfg.keep_recent_steps);
    let call_map = build_call_info_map(items);
    let latest_agents_md_idx = find_latest_agents_md_idx(items);

    let mut breakdown = AbsorbedTokenBreakdown {
        keep_from_idx,
        ..Default::default()
    };
    let pointer_tokens = approx_tokens_usize(ESTIMATED_POINTER_BYTES);

    for (idx, envelope) in items.iter().enumerate() {
        let tokens = estimate_envelope_tokens(envelope);
        breakdown.total_tokens = breakdown.total_tokens.saturating_add(tokens);
        match classify_item(
            idx,
            envelope,
            keep_from_idx,
            &call_map,
            latest_agents_md_idx,
            cfg,
        ) {
            ItemClassification::Protected => {
                breakdown.protected_tokens = breakdown.protected_tokens.saturating_add(tokens);
            }
            ItemClassification::StaleOutput => {
                breakdown.evictable_output_tokens =
                    breakdown.evictable_output_tokens.saturating_add(tokens);
                breakdown.evictable_output_count += 1;
                breakdown.compacted_pointer_tokens = breakdown
                    .compacted_pointer_tokens
                    .saturating_add(pointer_tokens.min(tokens));
            }
            ItemClassification::StaleReasoning => {
                breakdown.evictable_reasoning_tokens =
                    breakdown.evictable_reasoning_tokens.saturating_add(tokens);
                breakdown.evictable_reasoning_count += 1;
            }
            ItemClassification::StaleNudgeOrWorldState => {
                breakdown.evictable_nudge_tokens =
                    breakdown.evictable_nudge_tokens.saturating_add(tokens);
                breakdown.evictable_nudge_count += 1;
            }
            ItemClassification::PartialNudgeMessage => {
                if let ResponseItem::Message { content, .. } = &envelope.item {
                    let mut dropped_tokens = 0usize;
                    for part in content {
                        if is_superseded_message_part(part, idx, latest_agents_md_idx)
                            && let ContentItem::InputText { text } = part
                        {
                            dropped_tokens =
                                dropped_tokens.saturating_add(approx_tokens_usize(text.len()));
                        }
                    }
                    let dropped = dropped_tokens.min(tokens);
                    breakdown.evictable_nudge_tokens =
                        breakdown.evictable_nudge_tokens.saturating_add(dropped);
                    breakdown.protected_tokens = breakdown
                        .protected_tokens
                        .saturating_add(tokens.saturating_sub(dropped));
                    breakdown.evictable_nudge_count += 1;
                } else {
                    breakdown.protected_tokens = breakdown.protected_tokens.saturating_add(tokens);
                }
            }
        }
    }
    breakdown.evictable_tokens = breakdown
        .evictable_output_tokens
        .saturating_add(breakdown.evictable_reasoning_tokens)
        .saturating_add(breakdown.evictable_nudge_tokens);
    breakdown
}

/// Evaluates whether local epoch compaction passes minimum mass and cache break-even gating.
///
/// `auto_compact_scope_limit` and `auto_compact_scope_tokens` must describe the same
/// `AutoCompactTokenLimitScope` measure: the floor is a share of that scope's window, so
/// under `BodyAfterPrefix` only body tokens count and prefix tokens alone cannot trip it.
pub(crate) fn evaluate_local_epoch_compaction(
    breakdown: &AbsorbedTokenBreakdown,
    economics: Option<&CacheEconomicsSnapshot>,
    cfg: &LocalEpochCompactionConfig,
    auto_compact_scope_limit: Option<i64>,
    auto_compact_scope_tokens: i64,
) -> Option<LocalEpochDecision> {
    if !cfg.enabled || breakdown.evictable_tokens < cfg.min_evictable_tokens {
        return None;
    }

    // A small context never pays back a cache-busting local epoch compaction: require the
    // configured share of the auto-compact scope window to be occupied first.
    if let Some(floor_tokens) = min_occupancy_floor_tokens(cfg, auto_compact_scope_limit) {
        if auto_compact_scope_tokens < floor_tokens as i64 {
            return None;
        }
    }

    let (alpha, beta, effort_in_cache_key, effective_max_prompt_tokens) = match economics {
        Some(econ) if econ.is_valid() => {
            let alpha = econ.alpha.clamp(MIN_ALPHA, 1.0);
            let beta = econ.beta.max(alpha);
            (
                alpha,
                beta,
                econ.effort_in_cache_key,
                econ.effective_max_prompt_tokens,
            )
        }
        _ => {
            let alpha = cfg.default_cache_read_discount.clamp(MIN_ALPHA, 1.0);
            (
                alpha,
                cfg.default_cache_write_multiplier.max(alpha),
                false,
                None,
            )
        }
    };

    let retained_tokens = breakdown.retained_tokens();
    let total_tokens = breakdown.total_tokens;
    let total = total_tokens as f64;
    let retained = retained_tokens as f64;
    let rho = retained / total_tokens.max(1) as f64;
    let k_star =
        ((beta - alpha) * rho) / (alpha.clamp(MIN_ALPHA, 1.0) * (1.0 - rho).max(MIN_ALPHA));

    let triggers = (beta * retained <= alpha * total)
        || (k_star <= cfg.max_break_even_turns + 1e-9
            && k_star < cfg.expected_remaining_turns as f64);

    if !triggers {
        return None;
    }

    Some(LocalEpochDecision {
        alpha,
        beta,
        rho,
        k_star,
        effort_in_cache_key,
        effective_max_prompt_tokens,
        evictable_tokens: breakdown.evictable_tokens,
        retained_tokens,
        total_tokens,
    })
}

/// Occupancy floor in tokens for local epoch compaction, or `None` when the floor is
/// disabled or no usable auto-compact scope limit is known.
pub(crate) fn min_occupancy_floor_tokens(
    cfg: &LocalEpochCompactionConfig,
    auto_compact_scope_limit: Option<i64>,
) -> Option<usize> {
    let limit = auto_compact_scope_limit.filter(|limit| *limit > 0)?;
    if !(cfg.min_occupancy_ratio > 0.0) {
        return None;
    }
    let floor = (limit as f64) * cfg.min_occupancy_ratio;
    if !floor.is_finite() {
        return None;
    }
    Some(floor.ceil().max(0.0) as usize)
}

fn spool_filename(call_id: &str, fallback_idx: usize) -> String {
    let sanitized: String = call_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let prefix = if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "call"
    } else {
        let len = sanitized.len().min(MAX_SPOOL_PREFIX_BYTES);
        &sanitized[..len]
    };
    let digest = Sha1::digest(call_id.as_bytes());
    let short_hash = format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
    );
    format!("{prefix}_{fallback_idx}_{short_hash}.txt")
}

fn write_spool_file(
    spool_dir: &Path,
    call_id: &str,
    fallback_idx: usize,
    raw_text: &str,
) -> std::io::Result<PathBuf> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(spool_dir)?;
    let filename = spool_filename(call_id, fallback_idx);
    let dest = spool_dir.join(&filename);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = spool_dir.join(format!(".{filename}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path)?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(raw_text.as_bytes())?;
        file.flush()?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp_path, &dest)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(dest)
}

fn truncate_single_line(line: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(line.len().min(max_chars));
    let mut last_was_space = false;
    for ch in line.trim().chars() {
        if out.chars().count() >= max_chars {
            break;
        }
        let normalized = match ch {
            '\r' | '\n' | '\t' => ' ',
            other => other,
        };
        if normalized == ' ' {
            if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            out.push(normalized);
            last_was_space = false;
        }
    }
    out
}

fn find_nonzero_exit_code_offset(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    const NEEDLE: &str = "exit code ";
    let mut idx = 0usize;
    while let Some(pos) = text[idx..].find(NEEDLE) {
        let start = idx + pos + NEEDLE.len();
        if let Some(&digit) = bytes.get(start)
            && matches!(digit, b'1'..=b'9')
        {
            return Some(idx + pos);
        }
        idx = start;
    }
    None
}

fn find_first_error_line(raw_text: &str) -> Option<&str> {
    let mut earliest = raw_text.len();
    let mut found = false;
    for needle in ["error:", "ERROR", "FAILED", "panic", "Traceback"] {
        if let Some(pos) = raw_text[..earliest].find(needle) {
            earliest = pos;
            found = true;
        }
    }
    if let Some(pos) = find_nonzero_exit_code_offset(&raw_text[..earliest]) {
        earliest = pos;
        found = true;
    }
    if !found {
        return None;
    }
    let line_start = raw_text[..earliest].rfind('\n').map_or(0, |p| p + 1);
    let line_end = raw_text[earliest..]
        .find('\n')
        .map_or(raw_text.len(), |p| earliest + p);
    Some(raw_text[line_start..line_end].trim_end_matches('\r'))
}

fn count_lines_fast(raw_text: &str) -> usize {
    if raw_text.is_empty() {
        return 0;
    }
    let bytes = raw_text.as_bytes();
    const LO: u128 = 0x0A0A_0A0A_0A0A_0A0A_0A0A_0A0A_0A0A_0A0A;
    const MASK_7F: u128 = 0x7F7F_7F7F_7F7F_7F7F_7F7F_7F7F_7F7F_7F7F;
    let mut lines = 0usize;
    let mut i = 0usize;
    let n = bytes.len();
    while i + 16 <= n {
        let word = u128::from_le_bytes([
            bytes[i],
            bytes[i + 1],
            bytes[i + 2],
            bytes[i + 3],
            bytes[i + 4],
            bytes[i + 5],
            bytes[i + 6],
            bytes[i + 7],
            bytes[i + 8],
            bytes[i + 9],
            bytes[i + 10],
            bytes[i + 11],
            bytes[i + 12],
            bytes[i + 13],
            bytes[i + 14],
            bytes[i + 15],
        ]);
        let x = word ^ LO;
        let nonzero = ((x & MASK_7F).wrapping_add(MASK_7F)) | x | MASK_7F;
        lines += (!nonzero).count_ones() as usize;
        i += 16;
    }
    while i < n {
        if bytes[i] == b'\n' {
            lines += 1;
        }
        i += 1;
    }
    if !bytes.ends_with(b"\n") {
        lines += 1;
    }
    lines
}

fn is_output_wrapper_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty()
        || trimmed.starts_with("Chunk ID:")
        || trimmed.starts_with("Wall time:")
        || trimmed.starts_with("Process exited with code")
        || trimmed.starts_with("Process running with code")
        || trimmed.starts_with("Original token count:")
        || trimmed == "Output:"
        || trimmed == "Final output:"
}

fn first_meaningful_line(raw_text: &str) -> Option<&str> {
    raw_text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .find(|line| !is_output_wrapper_line(line))
}

fn last_meaningful_line(raw_text: &str) -> Option<&str> {
    // The tail preview only needs the last few lines. Scanning backwards with
    // a small bound keeps a 20 KB output from being walked twice in the debug
    // build, where the 350K-token throughput test is intentionally tight.
    raw_text
        .rsplit('\n')
        .take(32)
        .map(|line| line.trim_end_matches('\r'))
        .find(|line| !is_output_wrapper_line(line))
}

fn compact_output_pointer(
    tool_name: &str,
    raw_text: &str,
    spool_path: Option<&Path>,
    epoch: u64,
) -> String {
    let lines = count_lines_fast(raw_text);
    let head = first_meaningful_line(raw_text);
    let tail = last_meaningful_line(raw_text);
    let first_error = find_first_error_line(raw_text);
    let head_str = head
        .map(|line| truncate_single_line(line, MAX_PREVIEW_LINE_CHARS))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "empty".to_string());
    let tail_str = tail
        .map(|line| truncate_single_line(line, MAX_PREVIEW_LINE_CHARS))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "empty".to_string());
    let error_str = first_error
        .map(|line| truncate_single_line(line, MAX_PREVIEW_LINE_CHARS))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "none".to_string());
    let spool_str = spool_path
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "none".to_string());
    format!(
        "{LOCAL_COMPACT_POINTER_PREFIX} tool={} lines={lines} bytes={} spool={}; head={}; tail={}; epoch={epoch}; error={}]",
        escape_pointer_value(tool_name),
        raw_text.len(),
        escape_pointer_value(&spool_str),
        escape_pointer_value(&head_str),
        escape_pointer_value(&tail_str),
        escape_pointer_value(&error_str),
    )
}

/// The epoch of a local compaction pointer.
///
/// The pointer is `[compacted locally: tool=..; head=..; tail=..; epoch=N;
/// error=..]`, and the preview fields carry arbitrary text that can contain
/// `epoch=` itself. The metadata fields are written after the previews, so
/// the epoch is read from the end of the pointer: the trailing error field is
/// skipped first, and the last `epoch=` before it is the field.
fn pointer_epoch(pointer: &str) -> u64 {
    let body = pointer.strip_suffix(']').unwrap_or(pointer);
    let body = match body.rfind("; error=") {
        Some(index) => &body[..index],
        None => body,
    };
    let Some((_, value)) = body.rsplit_once("epoch=") else {
        return 0;
    };
    let digits: String = value.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap_or(0)
}

fn next_compaction_epoch(items: &[ResponseItemEnvelope]) -> u64 {
    items
        .iter()
        .filter_map(|envelope| match &envelope.item {
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => output.text_content(),
            _ => None,
        })
        .filter(|text| text.starts_with(LOCAL_COMPACT_POINTER_PREFIX))
        .map(pointer_epoch)
        .max()
        .unwrap_or(0)
        .saturating_add(1)
}

/// Escape the metadata delimiters in a value written into the pointer.
///
/// The preview and error fields carry arbitrary text, and the metadata fields
/// are separated by a semicolon and an equals sign, so a value that contains
/// one of them would be read as metadata. The delimiters are escaped instead.
fn escape_pointer_value(value: &str) -> String {
    value.replace(';', "%3B").replace('=', "%3D")
}

fn fold_pointer(pointer: &str, folded: usize) -> String {
    let Some(body) = pointer.strip_suffix(']') else {
        return pointer.to_string();
    };
    // A representative can itself be an earlier fold; replace its old count
    // instead of appending a second `folded=` field. The fold field is
    // written after the metadata fields, so a preview that happens to contain
    // `; folded=` must not be read as fold metadata and truncate the
    // pointer.
    let body = body.trim_end();
    let metadata_start = body.rfind("; epoch=").unwrap_or(0);
    let body = body[metadata_start..]
        .rfind("; folded=")
        .map_or(body, |at| body[..metadata_start + at].trim_end());
    format!("{body}; folded={folded}]")
}

#[derive(Default)]
struct EpochFoldPlan {
    drop_indices: std::collections::HashSet<usize>,
    replacements: HashMap<usize, ResponseItemEnvelope>,
    folded_outputs: usize,
}

impl EpochFoldPlan {
    fn build(items: &[ResponseItemEnvelope], keep_from_idx: usize) -> Self {
        let mut calls: HashMap<(CallKind, &str), usize> = HashMap::new();
        for (idx, envelope) in items.iter().enumerate() {
            match &envelope.item {
                ResponseItem::FunctionCall { call_id, .. } => {
                    calls.insert((CallKind::Function, call_id.as_str()), idx);
                }
                ResponseItem::CustomToolCall { call_id, .. } => {
                    calls.insert((CallKind::Custom, call_id.as_str()), idx);
                }
                ResponseItem::LocalShellCall {
                    call_id: Some(call_id),
                    ..
                } => {
                    calls.insert((CallKind::LocalShell, call_id.as_str()), idx);
                }
                _ => {}
            }
        }

        let mut groups: BTreeMap<u64, Vec<(usize, usize, String)>> = BTreeMap::new();
        for (idx, envelope) in items.iter().enumerate() {
            if idx >= keep_from_idx {
                continue;
            }
            // A protected item is not folded: an injected pair with a
            // pointer-shaped output must not take its call and its result
            // with it.
            if is_protected_metadata(envelope) {
                continue;
            }
            let (call_id, kind, pointer) = match &envelope.item {
                ResponseItem::FunctionCallOutput {
                    call_id: Some(call_id),
                    output,
                    ..
                } => (call_id.as_str(), CallKind::Function, output.text_content()),
                ResponseItem::CustomToolCallOutput {
                    call_id, output, ..
                } => (call_id.as_str(), CallKind::Custom, output.text_content()),
                _ => continue,
            };
            let Some(pointer) =
                pointer.filter(|text| text.starts_with(LOCAL_COMPACT_POINTER_PREFIX))
            else {
                continue;
            };
            // A local shell call reports its result through the function
            // output namespace, so its call is found under that kind too.
            let Some(&call_idx) = calls
                .get(&(kind, call_id))
                .or_else(|| calls.get(&(CallKind::LocalShell, call_id)))
            else {
                continue;
            };
            if call_idx >= keep_from_idx {
                continue;
            }
            groups.entry(pointer_epoch(pointer)).or_default().push((
                call_idx,
                idx,
                pointer.to_string(),
            ));
        }

        let mut plan = Self::default();
        for (_, mut group) in groups {
            if group.len() < 2 {
                continue;
            }
            group.sort_by_key(|(call_idx, output_idx, _)| (*call_idx, *output_idx));
            let representative_at = group.len() - 1;
            for (position, (call_idx, output_idx, _)) in group.iter().enumerate() {
                if position != representative_at {
                    plan.drop_indices.insert(*call_idx);
                    plan.drop_indices.insert(*output_idx);
                }
            }
            let (call_idx, output_idx, pointer) = group[representative_at].clone();
            if let Some(envelope) = items.get(output_idx) {
                let folded = fold_pointer(&pointer, group.len());
                plan.replacements
                    .insert(output_idx, replace_output_text(envelope, folded));
            }
            // The representative call stays paired with the folded output.
            plan.drop_indices.remove(&call_idx);
            plan.folded_outputs += group.len() - 1;
        }
        plan
    }
}

fn replace_output_text(envelope: &ResponseItemEnvelope, text: String) -> ResponseItemEnvelope {
    match &envelope.item {
        ResponseItem::FunctionCallOutput {
            id,
            call_id,
            name,
            namespace,
            output,
            internal_chat_message_metadata_passthrough,
        } => ResponseItemEnvelope {
            item: ResponseItem::FunctionCallOutput {
                id: id.clone(),
                call_id: call_id.clone(),
                name: name.clone(),
                namespace: namespace.clone(),
                output: FunctionCallOutputPayload {
                    body: FunctionCallOutputBody::Text(text),
                    success: output.success,
                },
                internal_chat_message_metadata_passthrough:
                    internal_chat_message_metadata_passthrough.clone(),
            },
            metadata: envelope.metadata.clone(),
        },
        ResponseItem::CustomToolCallOutput {
            id,
            call_id,
            name,
            output,
            internal_chat_message_metadata_passthrough,
        } => ResponseItemEnvelope {
            item: ResponseItem::CustomToolCallOutput {
                id: id.clone(),
                call_id: call_id.clone(),
                name: name.clone(),
                output: FunctionCallOutputPayload {
                    body: FunctionCallOutputBody::Text(text),
                    success: output.success,
                },
                internal_chat_message_metadata_passthrough:
                    internal_chat_message_metadata_passthrough.clone(),
            },
            metadata: envelope.metadata.clone(),
        },
        _ => envelope.clone(),
    }
}

fn strip_superseded_message_parts(
    envelope: &ResponseItemEnvelope,
    idx: usize,
    latest_agents_md_idx: Option<usize>,
) -> Option<ResponseItemEnvelope> {
    let ResponseItem::Message {
        encrypted_content,
        status,
        id,
        role,
        content,
        phase,
        internal_chat_message_metadata_passthrough,
    } = &envelope.item
    else {
        return Some(envelope.clone());
    };

    let mut new_content = Vec::with_capacity(content.len());
    let mut kept_indices = Vec::with_capacity(content.len());
    for (part_idx, part) in content.iter().enumerate() {
        if !is_superseded_message_part(part, idx, latest_agents_md_idx) {
            new_content.push(part.clone());
            kept_indices.push(part_idx);
        }
    }
    if new_content.is_empty() {
        return None;
    }

    let mut passthrough = internal_chat_message_metadata_passthrough.clone();
    if let Some(meta) = &mut passthrough {
        if let Some(kinds) = &mut meta.content_item_kinds
            && kinds.len() == content.len()
        {
            *kinds = kept_indices.iter().map(|&i| kinds[i].clone()).collect();
        }
        if let Some(sources) = &mut meta.content_item_metadata
            && sources.len() == content.len()
        {
            *sources = kept_indices.iter().map(|&i| sources[i].clone()).collect();
        }
    }

    Some(ResponseItemEnvelope {
        item: ResponseItem::Message {
            encrypted_content: encrypted_content.clone(),
            status: status.clone(),
            id: id.clone(),
            role: role.clone(),
            content: new_content,
            phase: phase.clone(),
            internal_chat_message_metadata_passthrough: passthrough,
        },
        metadata: envelope.metadata.clone(),
    })
}

enum OutputCompactionOutcome {
    Compacted { pointer: String, spooled: bool },
    PreserveVerbatim,
}

fn try_compact_output_text(
    tool_name: &str,
    call_id: &str,
    idx: usize,
    raw_text: &str,
    cfg: &LocalEpochCompactionConfig,
    spool_dir: Option<&Path>,
    epoch: u64,
) -> OutputCompactionOutcome {
    let spool_path = if cfg.spool_outputs {
        if let Some(dir) = spool_dir {
            match write_spool_file(dir, call_id, idx, raw_text) {
                Ok(path) => Some(path),
                Err(err) => {
                    tracing::warn!(
                        dir = %dir.display(),
                        call_id,
                        idx,
                        error = %err,
                        "preserving output verbatim after local epoch spool write failure"
                    );
                    return OutputCompactionOutcome::PreserveVerbatim;
                }
            }
        } else {
            None
        }
    } else {
        None
    };
    let spooled = spool_path.is_some();
    let pointer = compact_output_pointer(tool_name, raw_text, spool_path.as_deref(), epoch);
    OutputCompactionOutcome::Compacted { pointer, spooled }
}

/// Performs deterministic, zero-LLM local epoch compaction on a history slice.
pub(crate) fn compact_history_locally(
    items: &[ResponseItemEnvelope],
    cfg: &LocalEpochCompactionConfig,
    spool_dir: Option<&Path>,
) -> LocalEpochResult {
    let keep_from_idx = compute_keep_from_idx(items, cfg.keep_recent_steps);
    let call_map = build_call_info_map(items);
    let latest_agents_md_idx = find_latest_agents_md_idx(items);
    let epoch = next_compaction_epoch(items);
    let fold_plan = EpochFoldPlan::build(items, keep_from_idx);

    let mut compacted_items = Vec::with_capacity(items.len());
    let mut pre_tokens = 0usize;
    let mut post_tokens = 0usize;
    let mut evicted_outputs = 0usize;
    let mut evicted_reasoning = 0usize;
    let mut evicted_nudges = 0usize;
    let mut spooled_outputs = 0usize;

    for (idx, envelope) in items.iter().enumerate() {
        let item_tokens = estimate_envelope_tokens(envelope);
        pre_tokens = pre_tokens.saturating_add(item_tokens);
        if let Some(folded) = fold_plan.replacements.get(&idx) {
            post_tokens = post_tokens.saturating_add(estimate_envelope_tokens(folded));
            compacted_items.push(folded.clone());
            continue;
        }
        if fold_plan.drop_indices.contains(&idx) {
            continue;
        }

        match classify_item(
            idx,
            envelope,
            keep_from_idx,
            &call_map,
            latest_agents_md_idx,
            cfg,
        ) {
            ItemClassification::Protected => {
                post_tokens = post_tokens.saturating_add(item_tokens);
                compacted_items.push(envelope.clone());
            }
            ItemClassification::StaleReasoning => {
                evicted_reasoning += 1;
            }
            ItemClassification::StaleNudgeOrWorldState => {
                evicted_nudges += 1;
            }
            ItemClassification::PartialNudgeMessage => {
                evicted_nudges += 1;
                if let Some(updated) =
                    strip_superseded_message_parts(envelope, idx, latest_agents_md_idx)
                {
                    post_tokens = post_tokens.saturating_add(estimate_envelope_tokens(&updated));
                    compacted_items.push(updated);
                }
            }
            ItemClassification::StaleOutput => match &envelope.item {
                ResponseItem::FunctionCallOutput {
                    id,
                    call_id,
                    name,
                    namespace,
                    output,
                    internal_chat_message_metadata_passthrough,
                } => {
                    let Some(raw_text) = extract_evictable_output_text(&output.body) else {
                        post_tokens = post_tokens.saturating_add(item_tokens);
                        compacted_items.push(envelope.clone());
                        continue;
                    };
                    let tool_name = name
                        .as_deref()
                        .or_else(|| {
                            call_id.as_deref().and_then(|cid| {
                                call_map
                                    .get(&(CallKind::Function, cid))
                                    .map(|info| info.tool_name)
                            })
                        })
                        .unwrap_or("tool");
                    let cid = call_id.as_deref().unwrap_or("unknown");
                    let OutputCompactionOutcome::Compacted { pointer, spooled } =
                        try_compact_output_text(
                            tool_name, cid, idx, &raw_text, cfg, spool_dir, epoch,
                        )
                    else {
                        post_tokens = post_tokens.saturating_add(item_tokens);
                        compacted_items.push(envelope.clone());
                        continue;
                    };
                    if spooled {
                        spooled_outputs += 1;
                    }
                    let compacted = ResponseItemEnvelope {
                        item: ResponseItem::FunctionCallOutput {
                            id: id.clone(),
                            call_id: call_id.clone(),
                            name: name.clone(),
                            namespace: namespace.clone(),
                            output: FunctionCallOutputPayload {
                                body: FunctionCallOutputBody::Text(pointer),
                                success: output.success,
                            },
                            internal_chat_message_metadata_passthrough:
                                internal_chat_message_metadata_passthrough.clone(),
                        },
                        metadata: envelope.metadata.clone(),
                    };
                    post_tokens = post_tokens.saturating_add(estimate_envelope_tokens(&compacted));
                    compacted_items.push(compacted);
                    evicted_outputs += 1;
                }
                ResponseItem::CustomToolCallOutput {
                    id,
                    call_id,
                    name,
                    output,
                    internal_chat_message_metadata_passthrough,
                } => {
                    let Some(raw_text) = extract_evictable_output_text(&output.body) else {
                        post_tokens = post_tokens.saturating_add(item_tokens);
                        compacted_items.push(envelope.clone());
                        continue;
                    };
                    let tool_name = name
                        .as_deref()
                        .or_else(|| {
                            call_map
                                .get(&(CallKind::Custom, call_id.as_str()))
                                .map(|info| info.tool_name)
                        })
                        .unwrap_or("custom_tool");
                    let OutputCompactionOutcome::Compacted { pointer, spooled } =
                        try_compact_output_text(
                            tool_name, call_id, idx, &raw_text, cfg, spool_dir, epoch,
                        )
                    else {
                        post_tokens = post_tokens.saturating_add(item_tokens);
                        compacted_items.push(envelope.clone());
                        continue;
                    };
                    if spooled {
                        spooled_outputs += 1;
                    }
                    let compacted = ResponseItemEnvelope {
                        item: ResponseItem::CustomToolCallOutput {
                            id: id.clone(),
                            call_id: call_id.clone(),
                            name: name.clone(),
                            output: FunctionCallOutputPayload {
                                body: FunctionCallOutputBody::Text(pointer),
                                success: output.success,
                            },
                            internal_chat_message_metadata_passthrough:
                                internal_chat_message_metadata_passthrough.clone(),
                        },
                        metadata: envelope.metadata.clone(),
                    };
                    post_tokens = post_tokens.saturating_add(estimate_envelope_tokens(&compacted));
                    compacted_items.push(compacted);
                    evicted_outputs += 1;
                }
                _ => {
                    post_tokens = post_tokens.saturating_add(item_tokens);
                    compacted_items.push(envelope.clone());
                }
            },
        }
    }

    LocalEpochResult {
        compacted_items,
        pre_tokens,
        post_tokens,
        evicted_tokens: pre_tokens.saturating_sub(post_tokens),
        evicted_outputs,
        folded_outputs: fold_plan.folded_outputs,
        evicted_reasoning,
        evicted_nudges,
        spooled_outputs,
    }
}

fn is_world_state_developer_kind(kind: &ContentItemKind) -> bool {
    matches!(
        kind.0.as_str(),
        "model.base_instructions"
            | "model.instructions"
            | "tools.incremental_update"
            | "tools.deferred_namespaces"
            | "tools.removed_definition"
            | "multi_agent.model_catalog"
            | "multi_agent.model_catalog_change"
            | "multi_agent.mode_instructions"
            | "multi_agent.usage_hint"
            | "managed_config.developer_instructions"
            | "plugins.recommendations"
            | "plugins.usage_instructions"
            | "token_budget.context_window"
            | "token_budget.context_window_guidance"
            | "notes.thread_hint"
            | "guardian.policy"
            | "generic.developer_policy"
            | "generic.developer_instructions"
            | "exec.command_sessions"
            | "generic.turn_aborted"
            | "persistent_mode.turn_budget"
            | "permissions.approved_command_prefix_saved"
            | "skills.catalog"
            | "memories.instructions"
            | "plan.context"
            | "intent.operator_anchor"
    ) || kind.0.ends_with(".instructions")
}

fn is_world_state_developer_part(
    part: &ContentItem,
    maybe_kind: Option<&ContentItemKind>,
    is_contextual_dev: bool,
) -> bool {
    maybe_kind.is_some_and(is_world_state_developer_kind)
        || is_contextual_dev
        || matches!(
            part,
            ContentItem::InputText { text }
                if CommandSessionsState::matches_text(text)
                    || ModelInstructions::matches_text(text)
                    || ModelSwitchInstructions::matches_text(text)
                    || RecommendedPluginsInstructions::matches_text(text)
        )
}

fn is_world_state_user_part(part: &ContentItem) -> bool {
    let ContentItem::InputText { text } = part else {
        return false;
    };
    UserInstructions::matches_text(text)
        || EnvironmentsState::matches_text(text)
        || AgentMessageBoardNotification::matches_text(text)
}

/// Strips stale non-pinned `WorldState` prefix and initial-context bundles so
/// `assemble_initial_context` can inject a single fresh `WorldStateSection` prefix.
fn strip_superseded_world_state_prefix_items(
    items: Vec<ResponseItemEnvelope>,
) -> Vec<ResponseItemEnvelope> {
    let empty_kinds: &[ContentItemKind] = &[];
    items
        .into_iter()
        .filter_map(|envelope| {
            if is_protected_metadata(&envelope) {
                return Some(envelope);
            }
            match &envelope.item {
                // `build_initial_context_with_world_state` (`render_full_with_host_roster`) runs
                // `TopLevelToolsState` with `PreviousSectionState::Absent`, re-emitting
                // `ResponseItem::AdditionalTools` as a `Prefix` item.
                ResponseItem::AdditionalTools { .. } => None,
                ResponseItem::Message {
                    encrypted_content,
                    status,
                    id,
                    role,
                    content,
                    phase,
                    internal_chat_message_metadata_passthrough,
                } if role == "developer" => {
                    if content.is_empty() {
                        return Some(envelope);
                    }
                    let kinds = internal_chat_message_metadata_passthrough
                        .as_ref()
                        .and_then(|m| m.content_item_kinds.as_deref())
                        .unwrap_or(empty_kinds);
                    let aligned_kinds = if kinds.len() == content.len() {
                        kinds
                    } else {
                        empty_kinds
                    };
                    let kept_indices: Vec<usize> = content
                        .iter()
                        .zip(contextual_dev_fragments(content, aligned_kinds))
                        .enumerate()
                        .filter_map(|(part_idx, (part, is_contextual_dev))| {
                            let maybe_kind = aligned_kinds.get(part_idx);
                            (!is_world_state_developer_part(part, maybe_kind, is_contextual_dev))
                                .then_some(part_idx)
                        })
                        .collect();
                    if kept_indices.is_empty() {
                        return None;
                    }
                    if kept_indices.len() == content.len() {
                        return Some(envelope);
                    }
                    let new_content = kept_indices
                        .iter()
                        .map(|&part_idx| content[part_idx].clone())
                        .collect();
                    let mut passthrough = internal_chat_message_metadata_passthrough.clone();
                    if let Some(meta) = &mut passthrough {
                        if let Some(meta_kinds) = &mut meta.content_item_kinds
                            && meta_kinds.len() == content.len()
                        {
                            *meta_kinds = kept_indices
                                .iter()
                                .map(|&part_idx| meta_kinds[part_idx].clone())
                                .collect();
                        }
                        if let Some(sources) = &mut meta.content_item_metadata
                            && sources.len() == content.len()
                        {
                            *sources = kept_indices
                                .iter()
                                .map(|&part_idx| sources[part_idx].clone())
                                .collect();
                        }
                    }
                    Some(ResponseItemEnvelope {
                        item: ResponseItem::Message {
                            encrypted_content: encrypted_content.clone(),
                            status: status.clone(),
                            id: id.clone(),
                            role: role.clone(),
                            content: new_content,
                            phase: phase.clone(),
                            internal_chat_message_metadata_passthrough: passthrough,
                        },
                        metadata: envelope.metadata,
                    })
                }
                ResponseItem::Message { role, content, .. } if role == "user" => {
                    if UserGoalUpdate::message_text(&envelope.item).is_some() || content.is_empty()
                    {
                        return Some(envelope);
                    }
                    (!content.iter().all(is_world_state_user_part)).then_some(envelope)
                }
                _ => Some(envelope),
            }
        })
        .collect()
}

/// Runs zero-LLM local epoch compaction as a first-class compaction lifecycle.
pub(crate) async fn run_local_epoch_compact_task(
    sess: Arc<Session>,
    step_context: Arc<StepContext>,
    world_state: Arc<WorldState>,
    trigger: CompactionTrigger,
    decision: &LocalEpochDecision,
) -> CodexResult<bool> {
    let turn_context = &step_context.turn;
    if !sess.inline_compaction_allowed(turn_context)? {
        return Ok(false);
    }

    let pre_compact_outcome = run_pre_compact_hooks(&sess, turn_context, trigger).await;
    if let PreCompactHookOutcome::Stopped = pre_compact_outcome {
        return Err(CodexErr::TurnAborted);
    }

    let compaction_item = TurnItem::ContextCompaction(ContextCompactionItem::new());
    sess.emit_turn_item_started(turn_context, &compaction_item)
        .await;

    let started = Instant::now();
    let history = sess.clone_history().await;
    let input_goal_ids = UserGoalUpdate::message_ids(history.raw_items());
    let cfg = &turn_context.config.local_epoch_compaction;
    let spool_dir = cfg.spool_outputs.then(|| {
        turn_context
            .config
            .codex_home
            .as_path()
            .join("local-epoch-spool")
            .join(sess.thread_id.to_string())
    });

    let result = compact_history_locally(history.annotated_items(), cfg, spool_dir.as_deref());
    let stripped = strip_superseded_world_state_prefix_items(result.compacted_items);

    let (window_number, window_ids) = sess.advance_auto_compact_window().await;
    let (updates, world_state_baseline) = sess
        .build_initial_context_with_world_state(&step_context, &world_state)
        .await;
    let (prefix, context) = split_prefix_updates(updates);
    let context = merge_world_state_updates(context);
    let new_history: Vec<ResponseItemEnvelope> = prefix
        .into_iter()
        .chain(context)
        .map(ResponseItemEnvelope::new)
        .chain(stripped)
        .collect();

    let installation = CompactedHistoryMetadata {
        input_goal_ids,
        message: format!(
            "Local epoch compaction evicted {} tokens (rho={:.3}, k*={:.2}, spooled={}, folded={})",
            result.evicted_tokens,
            decision.rho,
            decision.k_star,
            result.spooled_outputs,
            result.folded_outputs
        ),
        window_number,
        window_ids,
        compaction_response_id: None,
        compaction_model_hash: turn_context.model_info().comp_hash.clone(),
        reviewer_compaction_hash: None,
    };

    sess.replace_compacted_history(
        new_history,
        step_context.to_turn_context_item(),
        world_state_baseline,
        Default::default(),
        installation,
    )
    .await;
    sess.recompute_token_usage(turn_context).await;
    sess.emit_turn_item_completed(turn_context, compaction_item)
        .await;

    let post_compact_outcome = run_post_compact_hooks(&sess, turn_context, trigger).await;
    if let PostCompactHookOutcome::Stopped = post_compact_outcome {
        return Err(CodexErr::TurnAborted);
    }

    let elapsed_ms = started.elapsed().as_millis();
    tracing::info!(
        thread_id = %sess.thread_id,
        turn_id = %turn_context.sub_id,
        pre_tokens = result.pre_tokens,
        post_tokens = result.post_tokens,
        evictable_tokens = decision.evictable_tokens,
        evicted_tokens = result.evicted_tokens,
        evicted_outputs = result.evicted_outputs,
        folded_outputs = result.folded_outputs,
        evicted_reasoning = result.evicted_reasoning,
        evicted_nudges = result.evicted_nudges,
        rho = decision.rho,
        k_star = decision.k_star,
        alpha = decision.alpha,
        beta = decision.beta,
        effort_in_cache_key = decision.effort_in_cache_key,
        effective_max_prompt_tokens = ?decision.effective_max_prompt_tokens,
        spooled_outputs = result.spooled_outputs,
        elapsed_ms = %elapsed_ms,
        "local epoch compaction completed"
    );

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_history::CodexHarnessMetadata;
    use codex_protocol::models::ContentItem;
    use codex_protocol::models::InternalChatMessageMetadataPassthrough;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    fn user_msg(text: &str) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: text.to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        })
    }

    fn dev_msg(text: &str) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "developer".to_string(),
            content: vec![ContentItem::InputText {
                text: text.to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        })
    }

    fn assistant_msg(text: &str) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "assistant".to_string(),
            content: vec![ContentItem::OutputText {
                text: text.to_string(),
                annotations: None,
                logprobs: None,
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        })
    }

    fn fn_call(call_id: &str, name: &str, args: &str) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::FunctionCall {
            encrypted_content: None,
            status: None,
            id: None,
            name: name.to_string(),
            namespace: None,
            arguments: args.to_string(),
            encrypted_function_args: None,
            call_id: call_id.to_string(),
            internal_chat_message_metadata_passthrough: None,
        })
    }

    fn fn_output(call_id: &str, name: Option<&str>, text: &str) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::FunctionCallOutput {
            id: None,
            call_id: Some(call_id.to_string()),
            name: name.map(str::to_string),
            namespace: None,
            output: FunctionCallOutputPayload::from_text(text.to_string()),
            internal_chat_message_metadata_passthrough: None,
        })
    }

    fn custom_call(call_id: &str, name: &str, input: &str) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::CustomToolCall {
            encrypted_content: None,
            status: None,
            id: None,
            call_id: call_id.to_string(),
            name: name.to_string(),
            namespace: None,
            input: input.to_string(),
            internal_chat_message_metadata_passthrough: None,
        })
    }

    fn custom_output(call_id: &str, name: Option<&str>, text: &str) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::CustomToolCallOutput {
            id: None,
            call_id: call_id.to_string(),
            name: name.map(str::to_string),
            output: FunctionCallOutputPayload::from_text(text.to_string()),
            internal_chat_message_metadata_passthrough: None,
        })
    }

    fn reasoning_item(encrypted: Option<&str>, text: Option<&str>) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::Reasoning {
            id: None,
            summary: Vec::new(),
            content: text.map(|t| {
                vec![ReasoningItemContent::ReasoningText {
                    text: t.to_string(),
                }]
            }),
            encrypted_content: encrypted.map(str::to_string),
            internal_chat_message_metadata_passthrough: None,
        })
    }

    #[test]
    fn analyzes_absorbed_token_breakdown_across_classes() {
        let cfg = LocalEpochCompactionConfig {
            enabled: true,
            keep_recent_steps: 1,
            min_output_bytes: 512,
            ..Default::default()
        };
        let big_output = "x".repeat(4_000);
        let items = vec![
            user_msg("Fix the build"),
            reasoning_item(None, Some(&"r".repeat(800))),
            fn_call("c1", "shell", r#"{"command":"cargo test"}"#),
            fn_output("c1", None, &big_output),
            user_msg("RECEIPT NUDGE: update receipt"),
            fn_call("c2", "update_plan", "{}"),
            fn_output("c2", Some("update_plan"), &big_output),
            // Recent step (kept verbatim)
            fn_call("c3", "shell", r#"{"command":"ls"}"#),
            fn_output("c3", None, &big_output),
        ];

        let breakdown = analyze_absorbed_tokens(&items, &cfg);
        assert_eq!(breakdown.evictable_output_count, 1);
        assert_eq!(breakdown.evictable_reasoning_count, 1);
        assert_eq!(breakdown.evictable_nudge_count, 1);
        assert_eq!(breakdown.evictable_output_tokens, 1001);
        assert_eq!(breakdown.evictable_reasoning_tokens, 200);
        assert!(breakdown.evictable_nudge_tokens > 0);
        assert!(breakdown.protected_tokens > 1000);
        assert_eq!(
            breakdown.evictable_tokens,
            breakdown.evictable_output_tokens
                + breakdown.evictable_reasoning_tokens
                + breakdown.evictable_nudge_tokens
        );
    }

    #[test]
    fn break_even_k_star_gates_properly() {
        let mut cfg = LocalEpochCompactionConfig {
            enabled: true,
            min_evictable_tokens: 90_000,
            expected_remaining_turns: 20,
            max_break_even_turns: 6.0,
            default_cache_read_discount: 0.10,
            default_cache_write_multiplier: 1.0,
            ..Default::default()
        };

        // Case 1: evictable below minimum threshold -> None
        let too_small = AbsorbedTokenBreakdown {
            total_tokens: 200_000,
            protected_tokens: 120_000,
            evictable_tokens: 80_000,
            ..Default::default()
        };
        assert!(evaluate_local_epoch_compaction(&too_small, None, &cfg, None, 0).is_none());

        // Case 2: rho = 0.40, alpha = 0.10, beta = 1.0 -> k* = (0.9 * 0.4) / (0.1 * 0.6) = 6.0 <= 6.0 -> triggers
        let triggers = AbsorbedTokenBreakdown {
            total_tokens: 200_000,
            protected_tokens: 80_000,
            evictable_tokens: 120_000,
            ..Default::default()
        };
        let decision = evaluate_local_epoch_compaction(&triggers, None, &cfg, None, 0)
            .expect("should trigger at k*=6");
        assert!((decision.rho - 0.4).abs() < 1e-6);
        assert!((decision.k_star - 6.0).abs() < 1e-6);

        // Case 3: high retained ratio rho = 0.625 -> k* = 15.0 > max_break_even_turns (6.0) -> None
        let too_expensive = AbsorbedTokenBreakdown {
            total_tokens: 240_000,
            protected_tokens: 150_000,
            evictable_tokens: 90_000,
            ..Default::default()
        };
        assert!(evaluate_local_epoch_compaction(&too_expensive, None, &cfg, None, 0).is_none());

        // Case 4: live header with higher alpha=0.25, beta=1.0 lowers k* for rho=0.625:
        // k* = (0.75 * 0.625) / (0.25 * 0.375) = 5.0 <= 6.0 -> triggers!
        let live_econ = CacheEconomicsSnapshot {
            tier: Some("zai,glm-5.4".to_string()),
            provider: Some("zai".to_string()),
            alpha: 0.25,
            beta: 1.0,
            effort_in_cache_key: true,
            effective_max_prompt_tokens: Some(135_000),
            interval_remaining_pct: Some(58.0),
            weekly_remaining_pct: Some(89.0),
        };
        let decision_live =
            evaluate_local_epoch_compaction(&too_expensive, Some(&live_econ), &cfg, None, 0)
                .expect("live economics should unlock compaction");
        assert!(decision_live.effort_in_cache_key);
        assert_eq!(decision_live.effective_max_prompt_tokens, Some(135_000));
        assert!((decision_live.k_star - 5.0).abs() < 1e-6);

        // Case 5: disabled in config -> None
        cfg.enabled = false;
        assert!(
            evaluate_local_epoch_compaction(&triggers, Some(&live_econ), &cfg, None, 0).is_none()
        );
    }

    #[test]
    fn preserves_call_id_pairing_and_protected_items_verbatim() {
        let cfg = LocalEpochCompactionConfig {
            enabled: true,
            keep_recent_steps: 1,
            min_output_bytes: 512,
            spool_outputs: true,
            ..Default::default()
        };
        let tmp = TempDir::new().expect("temp dir");
        let patch_text = format!(
            "Success. Updated the following files:\n{}",
            "+line\n".repeat(200)
        );
        let plan_text = format!("Plan updated:\n{}", "step\n".repeat(200));
        let small_diff = format!("diff --git a/foo.rs b/foo.rs\n{}", "+a\n".repeat(100));
        let tiny_out = "ok\n".repeat(20);
        let big_log = format!(
            "running cargo test...\n{}\nerror: assertion failed at src/lib.rs:42\ntail line\n",
            "compiling crate...\n".repeat(200)
        );
        let recent_big = "recent output\n".repeat(300);

        let mut pinned_output = fn_output("c_pinned", Some("shell"), &big_log);
        pinned_output.metadata = Some(CodexHarnessMetadata {
            retain_across_windows: Some(true),
            ..Default::default()
        });

        let mut client_dev = dev_msg("Client pinned developer rule");
        client_dev.metadata = Some(CodexHarnessMetadata {
            client_authored: true,
            ..Default::default()
        });

        let items = vec![
            client_dev.clone(),
            user_msg("Please patch and test"),
            assistant_msg("Working on it"),
            custom_call("c_patch", "apply_patch", "*** Begin Patch"),
            custom_output("c_patch", None, &patch_text),
            fn_call("c_plan", "update_plan", "{}"),
            fn_output("c_plan", None, &plan_text),
            fn_call("c_diff", "shell", r#"{"command":"git diff"}"#),
            fn_output("c_diff", None, &small_diff),
            fn_call("c_tiny", "shell", r#"{"command":"pwd"}"#),
            fn_output("c_tiny", None, &tiny_out),
            fn_call("c_pinned", "shell", r#"{"command":"cat important.log"}"#),
            pinned_output.clone(),
            fn_call("c_evict", "shell", r#"{"command":"cargo test"}"#),
            fn_output("c_evict", None, &big_log),
            // Recent step (verbatim)
            fn_call("c_recent", "shell", r#"{"command":"git status"}"#),
            fn_output("c_recent", None, &recent_big),
        ];

        let result = compact_history_locally(&items, &cfg, Some(tmp.path()));
        assert_eq!(result.evicted_outputs, 1);
        assert_eq!(result.spooled_outputs, 1);

        // Verify 1:1 call_id pairing for every FunctionCall and CustomToolCall.
        let mut call_ids: Vec<String> = Vec::new();
        let mut output_ids: Vec<String> = Vec::new();
        for env in &result.compacted_items {
            match &env.item {
                ResponseItem::FunctionCall { call_id, .. }
                | ResponseItem::CustomToolCall { call_id, .. } => call_ids.push(call_id.clone()),
                ResponseItem::FunctionCallOutput {
                    call_id: Some(call_id),
                    ..
                }
                | ResponseItem::CustomToolCallOutput { call_id, .. } => {
                    output_ids.push(call_id.clone())
                }
                _ => {}
            }
        }
        assert_eq!(call_ids, output_ids);

        // Verify protected items stayed verbatim.
        assert_eq!(result.compacted_items[0], client_dev);
        assert_eq!(
            result.compacted_items[4],
            custom_output("c_patch", None, &patch_text)
        );
        assert_eq!(
            result.compacted_items[6],
            fn_output("c_plan", None, &plan_text)
        );
        assert_eq!(
            result.compacted_items[8],
            fn_output("c_diff", None, &small_diff)
        );
        assert_eq!(
            result.compacted_items[10],
            fn_output("c_tiny", None, &tiny_out)
        );
        assert_eq!(result.compacted_items[12], pinned_output);
        assert_eq!(
            result.compacted_items[16],
            fn_output("c_recent", None, &recent_big)
        );

        // Verify compacted pointer format, error evidence, and spool file.
        let ResponseItem::FunctionCallOutput { output, .. } = &result.compacted_items[14].item
        else {
            panic!("expected compacted FunctionCallOutput");
        };
        let pointer = output.text_content().expect("pointer text");
        assert!(pointer.starts_with("[compacted locally: tool=shell lines="));
        assert!(pointer.contains("head=running cargo test...;"));
        assert!(pointer.contains("error=error: assertion failed at src/lib.rs:42]"));
        assert!(!pointer.contains('\n'));

        let spool_str = pointer
            .split("spool=")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .expect("spool path in pointer");
        let spool_file = PathBuf::from(spool_str);
        assert_eq!(spool_file.parent(), Some(tmp.path()));
        let fname = spool_file
            .file_name()
            .and_then(|s| s.to_str())
            .expect("utf8 filename");
        assert!(fname.starts_with("c_evict_14_"));
        assert!(fname.ends_with(".txt"));
        assert_eq!(
            std::fs::read_to_string(&spool_file).expect("read spool file"),
            big_log
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&spool_file)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn evicts_stale_reasoning_and_collapses_world_state_nudges() {
        let cfg = LocalEpochCompactionConfig {
            enabled: true,
            keep_recent_steps: 1,
            ..Default::default()
        };
        let agents_md_1 =
            user_msg("# AGENTS.md instructions for /repo\n\n<INSTRUCTIONS>\nv1\n</INSTRUCTIONS>");
        let agents_md_2 =
            user_msg("# AGENTS.md instructions for /repo\n\n<INSTRUCTIONS>\nv2\n</INSTRUCTIONS>");
        let items = vec![
            agents_md_1,
            user_msg("Do the task"),
            reasoning_item(Some("enc_old"), Some("stale thought")),
            user_msg("RECEIPT NUDGE: write receipt"),
            user_msg("PLAN FIRST: call update_plan"),
            user_msg("TASK LEDGER ANCHOR: keep ledger"),
            dev_msg("<command_sessions>\nrunning: 1\n</command_sessions>"),
            agents_md_2.clone(),
            // Recent step
            reasoning_item(Some("enc_recent"), Some("fresh thought")),
            assistant_msg("All done"),
        ];

        let result = compact_history_locally(&items, &cfg, None);
        assert_eq!(result.evicted_reasoning, 1);
        assert_eq!(result.evicted_nudges, 5);
        assert_eq!(
            result.compacted_items,
            vec![
                user_msg("Do the task"),
                agents_md_2,
                reasoning_item(Some("enc_recent"), Some("fresh thought")),
                assistant_msg("All done"),
            ]
        );
    }

    #[test]
    fn compacts_350k_token_synthetic_transcript_under_10ms() {
        let cfg = LocalEpochCompactionConfig {
            enabled: true,
            min_evictable_tokens: 90_000,
            keep_recent_steps: 6,
            min_output_bytes: 1_024,
            spool_outputs: false,
            ..Default::default()
        };

        // ~350K tokens (~1.4 MB) across 70 tool steps (5,000 tokens per output = 20,000 bytes).
        let payload = "compiling module alpha...\n".repeat(769); // ~19,994 bytes (~5K tokens)
        let mut items = Vec::with_capacity(220);
        items.push(user_msg("Run full workspace verification"));
        for step in 0..70 {
            let cid = format!("call_{step}");
            items.push(reasoning_item(None, Some("thinking about next step")));
            items.push(fn_call(&cid, "exec_command", r#"{"cmd":"cargo test"}"#));
            items.push(fn_output(&cid, None, &payload));
        }

        // Warm instruction/symbol pages on a 1-step slice before timing the 350K transcript.
        let _ = analyze_absorbed_tokens(&items[..4], &cfg);
        let _ = compact_history_locally(&items[..4], &cfg, None);

        let started = Instant::now();
        let breakdown = analyze_absorbed_tokens(&items, &cfg);
        let t_analyze = started.elapsed();
        let decision = evaluate_local_epoch_compaction(&breakdown, None, &cfg, None, 0)
            .expect("350K transcript should trigger compaction");
        let t_compact_start = Instant::now();
        let result = compact_history_locally(&items, &cfg, None);
        let t_compact = t_compact_start.elapsed();
        let elapsed = started.elapsed();

        assert!(breakdown.total_tokens >= 340_000);
        assert!(decision.evictable_tokens >= 300_000);
        assert_eq!(result.evicted_outputs, 64);
        assert_eq!(result.evicted_reasoning, 64);
        assert!(result.post_tokens < 60_000);
        assert!(
            elapsed.as_millis() < 10,
            "expected <10ms runtime on 350K transcript, got {elapsed:?} (analyze={t_analyze:?}, compact={t_compact:?})"
        );
    }

    #[tokio::test]
    async fn run_local_epoch_compact_task_refreshes_world_state_and_recomputes_usage() {
        let (sess, mut turn) = crate::session::tests::make_session_and_context().await;
        let sess = Arc::new(sess);
        let mut config = (*turn.config).clone();
        config.local_epoch_compaction = LocalEpochCompactionConfig {
            enabled: true,
            min_evictable_tokens: 1_000,
            keep_recent_steps: 1,
            min_output_bytes: 512,
            spool_outputs: true,
            ..Default::default()
        };
        turn.config = Arc::new(config);
        let turn = Arc::new(turn);

        // Record a live cache economics snapshot on SessionState.
        let econ = CacheEconomicsSnapshot {
            tier: Some("zai,glm-5.4".to_string()),
            provider: Some("zai".to_string()),
            alpha: 0.1,
            beta: 1.0,
            effort_in_cache_key: true,
            effective_max_prompt_tokens: Some(135_000),
            interval_remaining_pct: Some(58.0),
            weekly_remaining_pct: Some(89.0),
        };
        sess.set_last_cache_economics(econ.clone()).await;
        assert_eq!(sess.last_cache_economics().await, Some(econ.clone()));

        let big_output = "log line\n".repeat(1_000);
        let recent_output = "recent\n".repeat(10);
        let initial_items = vec![
            ResponseItem::Message {
                encrypted_content: None,
                status: None,
                id: None,
                role: "developer".to_string(),
                content: vec![ContentItem::InputText {
                    text: "<permissions instructions>old permissions</permissions instructions>"
                        .to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            },
            user_msg("Initial task").item,
            fn_call("c1", "shell", r#"{"command":"cargo test"}"#).item,
            fn_output("c1", None, &big_output).item,
            user_msg("RECEIPT NUDGE: update receipt").item,
            fn_call("c2", "shell", r#"{"command":"pwd"}"#).item,
            fn_output("c2", None, &recent_output).item,
        ];
        sess.replace_history(initial_items, None).await;
        sess.recompute_token_usage(&turn).await;
        let tokens_before = sess.get_total_token_usage().await;

        let history = sess.clone_history().await;
        let breakdown = analyze_absorbed_tokens(
            history.annotated_items(),
            &turn.config.local_epoch_compaction,
        );
        let decision = evaluate_local_epoch_compaction(
            &breakdown,
            Some(&econ),
            &turn.config.local_epoch_compaction,
            None,
            0,
        )
        .expect("should trigger local epoch compaction");

        let cancellation = tokio_util::sync::CancellationToken::new();
        let step_context = sess
            .capture_step_context(Arc::clone(&turn), &cancellation)
            .await
            .expect("step context");
        let world_state = Arc::new(
            sess.build_world_state_for_step(&step_context, /*new_window*/ true)
                .await
                .expect("world state"),
        );

        let ran = run_local_epoch_compact_task(
            Arc::clone(&sess),
            step_context,
            world_state,
            CompactionTrigger::Auto,
            &decision,
        )
        .await
        .expect("local epoch compaction should succeed");
        assert!(ran);

        let tokens_after = sess.get_total_token_usage().await;
        assert!(tokens_after < tokens_before);

        let post_history = sess.clone_history().await;
        let raw_items: Vec<_> = post_history.raw_items().cloned().collect();
        // Old nudge and old permissions stub were removed; c1 output is compacted; c2 is verbatim.
        assert!(!raw_items.iter().any(|item| matches!(
            item,
            ResponseItem::Message { content, .. }
                if content.iter().any(|c| matches!(
                    c,
                    ContentItem::InputText { text }
                        if text.contains("RECEIPT NUDGE:") || text.contains("old permissions")
                ))
        )));
        assert!(raw_items.iter().any(|item| matches!(
            item,
            ResponseItem::FunctionCallOutput {
                call_id: Some(cid),
                output,
                ..
            } if cid == "c1" && output.text_content().is_some_and(|t| t.starts_with("[compacted locally:"))
        )));
        assert!(raw_items.iter().any(|item| matches!(
            item,
            ResponseItem::FunctionCallOutput {
                call_id: Some(cid),
                output,
                ..
            } if cid == "c2" && output.text_content() == Some(recent_output.as_str())
        )));
    }

    #[test]
    fn config_toml_deserializes_local_epoch_compaction_defaults_and_overrides() {
        let default_toml: codex_config::config_toml::ConfigToml =
            toml::from_str("").expect("empty config");
        assert_eq!(default_toml.local_epoch_compaction, None);
        let default_cfg = LocalEpochCompactionConfig::default();
        assert!(!default_cfg.enabled);
        assert_eq!(default_cfg.min_evictable_tokens, 90_000);
        assert_eq!(default_cfg.keep_recent_steps, 6);
        assert_eq!(default_cfg.min_output_bytes, 1_024);
        assert_eq!(default_cfg.expected_remaining_turns, 20);
        assert_eq!(default_cfg.max_break_even_turns, 6.0);
        assert_eq!(default_cfg.default_cache_read_discount, 0.10);
        assert_eq!(default_cfg.default_cache_write_multiplier, 1.0);
        assert!(default_cfg.spool_outputs);

        let parsed: codex_config::config_toml::ConfigToml = toml::from_str(
            r#"
[local_epoch_compaction]
enabled = true
min_evictable_tokens = 120000
keep_recent_steps = 4
spool_outputs = false
"#,
        )
        .expect("parse local_epoch_compaction");
        let resolved: LocalEpochCompactionConfig =
            parsed.local_epoch_compaction.expect("table present").into();
        assert!(resolved.enabled);
        assert_eq!(resolved.min_evictable_tokens, 120_000);
        assert_eq!(resolved.keep_recent_steps, 4);
        assert!(!resolved.spool_outputs);
        assert_eq!(resolved.min_output_bytes, 1_024);
    }

    #[test]
    fn min_occupancy_ratio_deserializes_with_default_and_clamps() {
        let defaults = LocalEpochCompactionConfig::default();
        assert_eq!(defaults.min_occupancy_ratio, 0.40);

        let parse = |table: &str| -> LocalEpochCompactionConfig {
            let parsed: codex_config::config_toml::ConfigToml =
                toml::from_str(&format!("[local_epoch_compaction]\n{table}"))
                    .expect("parse local_epoch_compaction");
            parsed.local_epoch_compaction.expect("table present").into()
        };

        // Unset inherits the default; an explicit 0.0 disables the floor.
        assert_eq!(parse("enabled = true").min_occupancy_ratio, 0.40);
        assert_eq!(
            parse("enabled = true\nmin_occupancy_ratio = 0.25").min_occupancy_ratio,
            0.25
        );
        assert_eq!(
            parse("enabled = true\nmin_occupancy_ratio = 0.0").min_occupancy_ratio,
            0.0
        );
        // Out-of-range and non-finite values are clamped or fall back to the default.
        assert_eq!(
            parse("enabled = true\nmin_occupancy_ratio = 1.5").min_occupancy_ratio,
            1.0
        );
        assert_eq!(
            parse("enabled = true\nmin_occupancy_ratio = -0.5").min_occupancy_ratio,
            0.0
        );
        assert_eq!(
            parse("enabled = true\nmin_occupancy_ratio = nan").min_occupancy_ratio,
            0.40
        );
    }

    #[test]
    fn occupancy_floor_skips_local_epoch_below_min_ratio_and_permits_at_or_above() {
        let cfg = LocalEpochCompactionConfig {
            enabled: true,
            ..Default::default()
        };
        let scope_limit = Some(1_000_000_i64);
        assert_eq!(
            min_occupancy_floor_tokens(&cfg, scope_limit),
            Some(400_000),
            "40% of a 1M scope limit"
        );
        assert_eq!(min_occupancy_floor_tokens(&cfg, None), None);
        assert_eq!(min_occupancy_floor_tokens(&cfg, Some(0)), None);
        assert_eq!(
            min_occupancy_floor_tokens(
                &LocalEpochCompactionConfig {
                    min_occupancy_ratio: 0.0,
                    ..cfg.clone()
                },
                scope_limit
            ),
            None,
            "0.0 disables the floor"
        );

        // 149K / 1M: passes mass and break-even gating but sits below the 400K floor.
        // These cases model the `Total` scope, where scope tokens equal the whole history.
        let below_floor = AbsorbedTokenBreakdown {
            total_tokens: 149_000,
            protected_tokens: 49_000,
            evictable_tokens: 100_000,
            ..Default::default()
        };
        let below_scope = below_floor.total_tokens as i64;
        assert!(
            evaluate_local_epoch_compaction(&below_floor, None, &cfg, scope_limit, below_scope)
                .is_none()
        );
        // Without a known scope limit the floor cannot apply.
        assert!(evaluate_local_epoch_compaction(&below_floor, None, &cfg, None, 0).is_some());
        assert!(
            evaluate_local_epoch_compaction(
                &below_floor,
                None,
                &LocalEpochCompactionConfig {
                    min_occupancy_ratio: 0.0,
                    ..cfg.clone()
                },
                scope_limit,
                below_scope
            )
            .is_some()
        );

        // Exactly at the floor (400K / 1M) and above it: permitted.
        let at_floor = AbsorbedTokenBreakdown {
            total_tokens: 400_000,
            protected_tokens: 160_000,
            evictable_tokens: 240_000,
            ..Default::default()
        };
        let decision = evaluate_local_epoch_compaction(
            &at_floor,
            None,
            &cfg,
            scope_limit,
            at_floor.total_tokens as i64,
        )
        .expect("occupancy at the floor is permitted");
        assert_eq!(decision.total_tokens, 400_000);
        let above_floor = AbsorbedTokenBreakdown {
            total_tokens: 600_000,
            protected_tokens: 240_000,
            evictable_tokens: 360_000,
            ..Default::default()
        };
        assert!(
            evaluate_local_epoch_compaction(
                &above_floor,
                None,
                &cfg,
                scope_limit,
                above_floor.total_tokens as i64
            )
            .is_some()
        );
    }

    #[test]
    fn occupancy_floor_uses_scope_matched_tokens_under_body_after_prefix() {
        let cfg = LocalEpochCompactionConfig {
            enabled: true,
            ..Default::default()
        };
        let scope_limit = Some(1_000_000_i64);
        assert_eq!(min_occupancy_floor_tokens(&cfg, scope_limit), Some(400_000));

        // A large prefix (base instructions + prefilled items) plus a 100K body: the whole
        // history (600K) exceeds the 400K floor, but only the 100K body is measured against
        // the BodyAfterPrefix limit, so the floor must not trip. The retained ratio (0.4)
        // passes break-even gating, isolating the floor as the only gate in play.
        let prefix_heavy = AbsorbedTokenBreakdown {
            total_tokens: 600_000,
            protected_tokens: 240_000,
            evictable_output_tokens: 360_000,
            evictable_tokens: 360_000,
            ..Default::default()
        };
        assert!(
            evaluate_local_epoch_compaction(&prefix_heavy, None, &cfg, scope_limit, 100_000)
                .is_none(),
            "prefix tokens alone must not satisfy the occupancy floor"
        );
        // Control: the same breakdown with Total-scope accounting (whole history) trips it,
        // which is the behavior the old total_tokens comparison produced for every scope.
        assert!(
            evaluate_local_epoch_compaction(&prefix_heavy, None, &cfg, scope_limit, 600_000)
                .is_some()
        );

        // Body tokens at or above the floor are measured against the body limit and pass.
        let body_at_floor = AbsorbedTokenBreakdown {
            total_tokens: 900_000,
            protected_tokens: 360_000,
            evictable_output_tokens: 540_000,
            evictable_tokens: 540_000,
            ..Default::default()
        };
        let decision =
            evaluate_local_epoch_compaction(&body_at_floor, None, &cfg, scope_limit, 400_000)
                .expect("body at the floor is permitted");
        assert_eq!(decision.total_tokens, 900_000);
    }

    #[test]
    fn count_lines_fast_matches_std_lines() {
        for sample in [
            "",
            "single line",
            "single line\n",
            "\n\n\n",
            "a\nb\nc",
            "line1\nline2\n\nline4 — UTF-8 🚀\nend",
            &"compiling module alpha...\n".repeat(769),
        ] {
            assert_eq!(
                count_lines_fast(sample),
                sample.lines().count(),
                "sample={sample:?}"
            );
        }
    }

    #[test]
    fn protects_function_call_output_with_none_call_id() {
        let cfg = LocalEpochCompactionConfig {
            enabled: true,
            keep_recent_steps: 1,
            min_output_bytes: 512,
            spool_outputs: true,
            ..Default::default()
        };
        let tmp = TempDir::new().expect("temp dir");
        let big_ctx = "context line\n".repeat(300); // > 2 KiB
        assert!(big_ctx.len() >= 2_048);

        let unkeyed_ctx = ResponseItemEnvelope::new(ResponseItem::FunctionCallOutput {
            id: None,
            call_id: None,
            name: Some("ctx".to_string()),
            namespace: Some("agent".to_string()),
            output: FunctionCallOutputPayload::from_text(big_ctx),
            internal_chat_message_metadata_passthrough: None,
        });
        let items = vec![
            unkeyed_ctx.clone(),
            user_msg("Keep going"),
            fn_call("c_recent", "shell", r#"{"command":"ls"}"#),
            fn_output("c_recent", None, "ok"),
        ];

        let breakdown = analyze_absorbed_tokens(&items, &cfg);
        assert_eq!(breakdown.evictable_output_count, 0);
        assert_eq!(breakdown.evictable_output_tokens, 0);

        let result = compact_history_locally(&items, &cfg, Some(tmp.path()));
        assert_eq!(result.evicted_outputs, 0);
        assert_eq!(result.spooled_outputs, 0);
        assert_eq!(result.compacted_items[0], unkeyed_ctx);
        assert!(
            std::fs::read_dir(tmp.path())
                .expect("read spool dir")
                .next()
                .is_none()
        );
    }

    #[test]
    fn second_compaction_pass_does_not_recompact_pointer_or_overwrite_spool() {
        let cfg = LocalEpochCompactionConfig {
            enabled: true,
            keep_recent_steps: 1,
            min_output_bytes: 16,
            spool_outputs: true,
            ..Default::default()
        };
        let tmp = TempDir::new().expect("temp dir");
        let big_log = "line of output\n".repeat(40);
        let items = vec![
            user_msg("Run tests"),
            fn_call("c1", "shell", r#"{"command":"cargo test"}"#),
            fn_output("c1", None, &big_log),
            fn_call("c2", "shell", r#"{"command":"ls"}"#),
            fn_output("c2", None, "small"),
        ];

        let first = compact_history_locally(&items, &cfg, Some(tmp.path()));
        assert_eq!(first.evicted_outputs, 1);
        assert_eq!(first.spooled_outputs, 1);
        let ResponseItem::FunctionCallOutput { output, .. } = &first.compacted_items[2].item else {
            panic!("expected compacted FunctionCallOutput");
        };
        let pointer = output.text_content().expect("pointer").to_string();
        assert!(pointer.starts_with(LOCAL_COMPACT_POINTER_PREFIX));
        assert!(pointer.len() >= cfg.min_output_bytes);

        let spool_path = PathBuf::from(
            pointer
                .split("spool=")
                .nth(1)
                .and_then(|rest| rest.split(';').next())
                .expect("spool path"),
        );
        assert_eq!(
            std::fs::read_to_string(&spool_path).expect("read original spool"),
            big_log
        );

        // Mutate the spool file with a sentinel to prove a second pass never overwrites it.
        std::fs::write(&spool_path, "sentinel-original-spool").expect("write sentinel");

        let second_breakdown = analyze_absorbed_tokens(&first.compacted_items, &cfg);
        assert_eq!(second_breakdown.evictable_output_count, 0);

        let second = compact_history_locally(&first.compacted_items, &cfg, Some(tmp.path()));
        assert_eq!(second.evicted_outputs, 0);
        assert_eq!(second.spooled_outputs, 0);
        assert_eq!(second.compacted_items, first.compacted_items);
        assert_eq!(
            std::fs::read_to_string(&spool_path).expect("read sentinel"),
            "sentinel-original-spool"
        );
    }

    #[test]
    fn guards_subnormal_alpha_in_break_even_evaluation() {
        let cfg = LocalEpochCompactionConfig {
            enabled: true,
            min_evictable_tokens: 1_000,
            expected_remaining_turns: 20,
            max_break_even_turns: 6.0,
            default_cache_read_discount: 0.10,
            default_cache_write_multiplier: 1.0,
            ..Default::default()
        };
        let breakdown = AbsorbedTokenBreakdown {
            total_tokens: 200_000,
            protected_tokens: 80_000,
            evictable_tokens: 120_000,
            ..Default::default()
        };
        let subnormal = CacheEconomicsSnapshot {
            tier: None,
            provider: None,
            alpha: 5e-324,
            beta: 1.0,
            effort_in_cache_key: false,
            effective_max_prompt_tokens: None,
            interval_remaining_pct: None,
            weekly_remaining_pct: None,
        };
        assert!(!subnormal.is_valid());
        let decision = evaluate_local_epoch_compaction(&breakdown, Some(&subnormal), &cfg, None, 0)
            .expect("falls back to clamped default alpha");
        assert!(decision.alpha >= MIN_ALPHA);
        assert!(decision.k_star.is_finite());
        assert!(!decision.k_star.is_nan());
    }

    #[test]
    fn spool_filenames_avoid_collisions_and_length_limits() {
        let f_slash = spool_filename("a/b", 3);
        let f_colon = spool_filename("a:b", 3);
        assert_ne!(f_slash, f_colon);
        assert!(f_slash.starts_with("a_b_3_"));
        assert!(f_colon.starts_with("a_b_3_"));

        let long_id = "x".repeat(300);
        let f_long = spool_filename(&long_id, 42);
        assert!(f_long.len() <= 255);
        assert!(f_long.starts_with(&format!("{}_42_", "x".repeat(80))));
    }

    #[test]
    fn pointer_previews_skip_exec_wrapper_lines() {
        let raw = "Chunk ID: 37ef3d\n\
                   Wall time: 0.1 seconds\n\
                   Process exited with code 0\n\
                   Output:\n\
                   meaningful first line\n\
                   middle line\n\
                   meaningful last line\n";
        let pointer = compact_output_pointer("exec_command", raw, None, 3);
        assert!(pointer.contains("head=meaningful first line;"), "{pointer}");
        assert!(pointer.contains("tail=meaningful last line;"), "{pointer}");
        assert!(pointer.contains("epoch=3;"), "{pointer}");
        assert!(!pointer.contains("Chunk ID"), "{pointer}");
        assert!(!pointer.contains("Wall time"), "{pointer}");
    }

    #[test]
    fn pointer_epoch_ignores_a_preview_that_mentions_the_epoch() {
        // The preview fields carry arbitrary text, so a preview that mentions
        // "epoch=" must not be read as the metadata field.
        let pointer = format!(
            "{LOCAL_COMPACT_POINTER_PREFIX} tool=exec_command lines=1 bytes=10 spool=none; head=epoch=99; tail=none; epoch=7; error=none]"
        );
        assert_eq!(pointer_epoch(&pointer), 7);
    }

    #[test]
    fn prior_epoch_pointers_fold_into_one_representative() {
        let cfg = LocalEpochCompactionConfig {
            enabled: true,
            keep_recent_steps: 1,
            min_output_bytes: 16,
            spool_outputs: false,
            ..Default::default()
        };
        let old_pointer = |text: &str| compact_output_pointer("exec_command", text, None, 1);
        let items = vec![
            fn_call("old-1", "exec_command", r#"{"cmd":"one"}"#),
            fn_output("old-1", None, &old_pointer("first output")),
            fn_call("old-2", "exec_command", r#"{"cmd":"two"}"#),
            fn_output("old-2", None, &old_pointer("second output")),
            fn_call("old-3", "exec_command", r#"{"cmd":"three"}"#),
            fn_output("old-3", None, &old_pointer("third output")),
            fn_call("recent", "exec_command", r#"{"cmd":"recent"}"#),
            fn_output("recent", None, "recent output"),
        ];

        let result = compact_history_locally(&items, &cfg, None);
        assert_eq!(result.folded_outputs, 2);
        assert_eq!(result.evicted_outputs, 0);
        assert_eq!(result.compacted_items.len(), 4);
        let mut call_ids = Vec::new();
        let mut output_ids = Vec::new();
        for envelope in &result.compacted_items {
            match &envelope.item {
                ResponseItem::FunctionCall { call_id, .. } => call_ids.push(call_id.clone()),
                ResponseItem::FunctionCallOutput {
                    call_id: Some(call_id),
                    output,
                    ..
                } => {
                    output_ids.push(call_id.clone());
                    if call_id == "old-3" {
                        let pointer = output.text_content().expect("folded pointer");
                        assert!(pointer.contains("folded=3"), "{pointer}");
                    }
                }
                _ => {}
            }
        }
        assert_eq!(call_ids, output_ids);
        assert!(!call_ids.iter().any(|call_id| call_id == "old-1"));
        assert!(!call_ids.iter().any(|call_id| call_id == "old-2"));
    }

    #[test]
    fn preserves_output_verbatim_when_spool_dir_is_unwritable() {
        let cfg = LocalEpochCompactionConfig {
            enabled: true,
            keep_recent_steps: 1,
            min_output_bytes: 64,
            spool_outputs: true,
            ..Default::default()
        };
        let tmp = TempDir::new().expect("temp dir");
        // Point spool_dir at an existing regular file so create_dir_all fails deterministically.
        let blocked_spool_dir = tmp.path().join("not_a_directory");
        std::fs::write(&blocked_spool_dir, "occupied").expect("create regular file");

        let big_log = "important output line\n".repeat(40);
        let original_fn = fn_output("c1", Some("shell"), &big_log);
        let original_custom = custom_output("c2", Some("exec"), &big_log);
        let items = vec![
            fn_call("c1", "shell", r#"{"command":"cat"}"#),
            original_fn.clone(),
            custom_call("c2", "exec", "run"),
            original_custom.clone(),
            fn_call("c3", "shell", r#"{"command":"ls"}"#),
            fn_output("c3", None, "ok"),
        ];

        let result = compact_history_locally(&items, &cfg, Some(&blocked_spool_dir));
        assert_eq!(result.evicted_outputs, 0);
        assert_eq!(result.spooled_outputs, 0);
        assert_eq!(result.compacted_items[1], original_fn);
        assert_eq!(result.compacted_items[3], original_custom);
    }

    #[test]
    fn strip_superseded_filters_bundled_developer_parts_per_part() {
        let mixed_dev = ResponseItemEnvelope::new(ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "developer".to_string(),
            content: vec![
                ContentItem::InputText {
                    text: "old permissions".to_string(),
                },
                ContentItem::InputText {
                    text: "old model catalog".to_string(),
                },
                ContentItem::InputText {
                    text: "keep this custom developer note".to_string(),
                },
                ContentItem::InputText {
                    text: "old plugin recommendations".to_string(),
                },
                ContentItem::InputText {
                    text: "old managed instructions".to_string(),
                },
            ],
            phase: None,
            internal_chat_message_metadata_passthrough: Some(
                InternalChatMessageMetadataPassthrough {
                    content_item_kinds: Some(vec![
                        ContentItemKind("permissions.instructions".to_string()),
                        ContentItemKind("multi_agent.model_catalog".to_string()),
                        ContentItemKind("custom.note".to_string()),
                        ContentItemKind("plugins.recommendations".to_string()),
                        ContentItemKind("managed_config.developer_instructions".to_string()),
                    ]),
                    ..Default::default()
                },
            ),
        });
        let base_prefix = ResponseItemEnvelope::new(ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "developer".to_string(),
            content: vec![ContentItem::InputText {
                text: "old base instructions".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: Some(
                InternalChatMessageMetadataPassthrough {
                    content_item_kinds: Some(vec![ContentItemKind(
                        "model.base_instructions".to_string(),
                    )]),
                    ..Default::default()
                },
            ),
        });
        let pure_ws_dev = ResponseItemEnvelope::new(ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "developer".to_string(),
            content: vec![
                ContentItem::InputText {
                    text: "old context window".to_string(),
                },
                ContentItem::InputText {
                    text: "<recommended_plugins>old plugins</recommended_plugins>".to_string(),
                },
            ],
            phase: None,
            internal_chat_message_metadata_passthrough: Some(
                InternalChatMessageMetadataPassthrough {
                    content_item_kinds: Some(vec![
                        ContentItemKind("token_budget.context_window".to_string()),
                        ContentItemKind("plugins.recommendations".to_string()),
                    ]),
                    ..Default::default()
                },
            ),
        });

        let stripped = strip_superseded_world_state_prefix_items(vec![
            base_prefix,
            mixed_dev,
            pure_ws_dev,
            user_msg("Keep user prompt"),
        ]);
        assert_eq!(stripped.len(), 2);
        let ResponseItem::Message {
            role,
            content,
            internal_chat_message_metadata_passthrough,
            ..
        } = &stripped[0].item
        else {
            panic!("expected filtered developer message");
        };
        assert_eq!(role, "developer");
        assert_eq!(
            content,
            &vec![ContentItem::InputText {
                text: "keep this custom developer note".to_string(),
            }]
        );
        assert_eq!(
            internal_chat_message_metadata_passthrough
                .as_ref()
                .and_then(|m| m.content_item_kinds.as_ref()),
            Some(&vec![ContentItemKind("custom.note".to_string())])
        );
    }

    #[tokio::test]
    async fn run_local_epoch_compact_task_strips_bundled_world_state_without_duplication() {
        let (sess, mut turn) = crate::session::tests::make_session_and_context().await;
        let sess = Arc::new(sess);
        let mut config = (*turn.config).clone();
        config.local_epoch_compaction = LocalEpochCompactionConfig {
            enabled: true,
            min_evictable_tokens: 1_000,
            keep_recent_steps: 1,
            min_output_bytes: 512,
            spool_outputs: true,
            ..Default::default()
        };
        turn.config = Arc::new(config);
        let turn = Arc::new(turn);

        let econ = CacheEconomicsSnapshot {
            tier: None,
            provider: None,
            alpha: 0.1,
            beta: 1.0,
            effort_in_cache_key: false,
            effective_max_prompt_tokens: None,
            interval_remaining_pct: None,
            weekly_remaining_pct: None,
        };
        let big_output = "log line\n".repeat(1_000);
        let initial_items = vec![
            ResponseItem::Message {
                encrypted_content: None,
                status: None,
                id: None,
                role: "developer".to_string(),
                content: vec![ContentItem::InputText {
                    text: "old base instructions".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: Some(
                    InternalChatMessageMetadataPassthrough {
                        content_item_kinds: Some(vec![ContentItemKind(
                            "model.base_instructions".to_string(),
                        )]),
                        ..Default::default()
                    },
                ),
            },
            ResponseItem::Message {
                encrypted_content: None,
                status: None,
                id: None,
                role: "developer".to_string(),
                content: vec![
                    ContentItem::InputText {
                        text: "old permissions bundle".to_string(),
                    },
                    ContentItem::InputText {
                        text: "old model catalog".to_string(),
                    },
                    ContentItem::InputText {
                        text: "old plugin recommendations".to_string(),
                    },
                    ContentItem::InputText {
                        text: "old managed dev".to_string(),
                    },
                ],
                phase: None,
                internal_chat_message_metadata_passthrough: Some(
                    InternalChatMessageMetadataPassthrough {
                        content_item_kinds: Some(vec![
                            ContentItemKind("permissions.instructions".to_string()),
                            ContentItemKind("multi_agent.model_catalog".to_string()),
                            ContentItemKind("plugins.recommendations".to_string()),
                            ContentItemKind("managed_config.developer_instructions".to_string()),
                        ]),
                        ..Default::default()
                    },
                ),
            },
            user_msg("Initial task").item,
            fn_call("c1", "shell", r#"{"command":"cargo test"}"#).item,
            fn_output("c1", None, &big_output).item,
            fn_call("c2", "shell", r#"{"command":"pwd"}"#).item,
            fn_output("c2", None, "recent").item,
        ];
        sess.replace_history(initial_items, None).await;

        let history = sess.clone_history().await;
        let breakdown = analyze_absorbed_tokens(
            history.annotated_items(),
            &turn.config.local_epoch_compaction,
        );
        let decision = evaluate_local_epoch_compaction(
            &breakdown,
            Some(&econ),
            &turn.config.local_epoch_compaction,
            None,
            0,
        )
        .expect("should trigger local epoch compaction");

        let cancellation = tokio_util::sync::CancellationToken::new();
        let step_context = sess
            .capture_step_context(Arc::clone(&turn), &cancellation)
            .await
            .expect("step context");
        let world_state = Arc::new(
            sess.build_world_state_for_step(&step_context, /*new_window*/ true)
                .await
                .expect("world state"),
        );

        let ran = run_local_epoch_compact_task(
            Arc::clone(&sess),
            step_context,
            world_state,
            CompactionTrigger::Auto,
            &decision,
        )
        .await
        .expect("local epoch compaction should succeed");
        assert!(ran);

        let post_history = sess.clone_history().await;
        let raw_items: Vec<_> = post_history.raw_items().cloned().collect();
        for old_marker in [
            "old base instructions",
            "old permissions bundle",
            "old model catalog",
            "old plugin recommendations",
            "old managed dev",
        ] {
            assert!(
                !raw_items.iter().any(|item| matches!(
                    item,
                    ResponseItem::Message { content, .. }
                        if content.iter().any(|c| matches!(
                            c,
                            ContentItem::InputText { text } if text.contains(old_marker)
                        ))
                )),
                "stale world-state marker remained: {old_marker}"
            );
        }
        let permissions_kind_count = raw_items
            .iter()
            .filter_map(|item| match item {
                ResponseItem::Message {
                    internal_chat_message_metadata_passthrough: Some(meta),
                    ..
                } => meta.content_item_kinds.as_ref(),
                _ => None,
            })
            .flatten()
            .filter(|kind| kind.0 == "permissions.instructions")
            .count();
        assert!(
            permissions_kind_count <= 1,
            "expected at most 1 permissions.instructions part, got {permissions_kind_count}"
        );
    }

    #[test]
    fn plan_update_survives_local_compaction() {
        let big_output = "x".repeat(5_000);
        let plan_document = crate::plan_store::PlanDocument {
            explanation: None,
            updated_at: "2026-12-14T00:00:00Z".to_string(),
            steps: vec![],
        };
        // The plan block as history holds it: a developer message that
        // carries the plan context kind, which is how world state is found.
        let plan_block = ResponseItem::Message {
            id: None,
            role: "developer".to_string(),
            content: vec![crate::context::ContextualUserFragment::render(
                &crate::context::PlanContext::new("thread", &plan_document, true),
            )],
            encrypted_content: None,
            status: None,
            phase: None,
            internal_chat_message_metadata_passthrough: Some(
                codex_protocol::models::InternalChatMessageMetadataPassthrough {
                    content_item_kinds: Some(vec![codex_protocol::models::ContentItemKind(
                        crate::context::PlanContext::KIND.to_string(),
                    )]),
                    ..Default::default()
                },
            ),
        };
        let mut items = vec![
            user_msg("start"),
            ResponseItemEnvelope::new(plan_block),
            fn_call("call_plan", "update_plan", "{}"),
            fn_output("call_plan", Some("update_plan"), "Plan updated"),
        ];
        for i in 0..10 {
            let call_id = format!("call_shell_{i}");
            items.push(fn_call(&call_id, "shell", r#"{"command":"cargo test"}"#));
            items.push(fn_output(&call_id, None, &big_output));
        }
        let cfg = LocalEpochCompactionConfig {
            keep_recent_steps: 2,
            min_output_bytes: 1_024,
            ..LocalEpochCompactionConfig::default()
        };
        let result = compact_history_locally(&items, &cfg, None);
        assert!(result.evicted_outputs > 0);
        assert!(result.compacted_items.iter().any(|env| matches!(
            &env.item,
            ResponseItem::FunctionCall { call_id, .. } if call_id == "call_plan"
        )));
        assert!(result.compacted_items.iter().any(|env| matches!(
            &env.item,
            ResponseItem::FunctionCallOutput { call_id: Some(cid), .. } if cid == "call_plan"
        )));
        // The block is still there after the compaction. That alone does not
        // pin why: a mutation that removes the kind from the world-state list
        // leaves this passing, so the rule itself is asserted directly below.
        assert!(
            result.compacted_items.iter().any(|env| {
                matches!(
                    &env.item,
                    ResponseItem::Message {
                        internal_chat_message_metadata_passthrough: Some(metadata),
                        ..
                    } if metadata.content_item_kinds.as_ref().is_some_and(|kinds| {
                        kinds.iter().any(|kind| kind.0 == crate::context::PlanContext::KIND)
                    })
                )
            }),
            "the plan context block should survive local compaction"
        );
    }

    #[test]
    fn the_plan_context_block_is_classified_as_world_state() {
        // The rule that keeps the plan block across a window: it is world
        // state, by kind. Removing "plan.context" from the list fails this.
        assert!(is_world_state_developer_kind(
            &codex_protocol::models::ContentItemKind(crate::context::PlanContext::KIND.to_string(),)
        ));
        assert!(!is_world_state_developer_kind(
            &codex_protocol::models::ContentItemKind("custom.ordinary".to_string(),)
        ));
    }
}
