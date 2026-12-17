use super::session::Session;
use super::turn_context::TurnContext;
use crate::config::Config;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;

#[derive(Debug)]
pub(crate) struct ContextWindowTokenStatus {
    // Full active context usage, independent of the configured auto-compact scope.
    pub(crate) active_context_tokens: i64,
    // Usage counted against `model_auto_compact_token_limit` for the current scope.
    pub(crate) auto_compact_scope_tokens: i64,
    pub(crate) auto_compact_scope_limit: Option<i64>,
    pub(crate) full_context_window_limit: Option<i64>,
    pub(crate) base_window_tokens_remaining: Option<i64>,
    pub(crate) auto_compact_window_prefill_tokens: Option<i64>,
    pub(crate) full_context_window_limit_reached: bool,
    pub(crate) token_limit_reached: bool,
    pub(crate) turn_end_compaction_threshold_reached: bool,
    pending_input_policy: PendingInputPolicy,
}

#[derive(Debug)]
enum PendingInputPolicy {
    Ignore,
    FullWindowOnly,
    FullWindowAndScope { buffered_limit: i64 },
}

impl ContextWindowTokenStatus {
    pub(crate) fn input_reaches_limit(&self, tokens: i64, already_compacted: bool) -> bool {
        let full_window_reached = self
            .full_context_window_limit
            .is_some_and(|limit| self.active_context_tokens.saturating_add(tokens) >= limit);
        match self.pending_input_policy {
            PendingInputPolicy::Ignore => false,
            PendingInputPolicy::FullWindowOnly => full_window_reached,
            PendingInputPolicy::FullWindowAndScope { buffered_limit } => {
                // A second summary cannot make the pending text itself smaller.
                let skip_scope = already_compacted
                    && self
                        .auto_compact_scope_limit
                        .is_some_and(|limit| tokens >= limit);
                full_window_reached
                    || (!skip_scope
                        && self.auto_compact_scope_tokens.saturating_add(tokens) >= buffered_limit)
            }
        }
    }
}

fn tokens_remaining(limit: Option<i64>, used: i64) -> Option<i64> {
    limit.map(|limit| limit.saturating_sub(used).max(0))
}

/// Multiplier by which a provider-reported context count must exceed the local
/// history estimate before it is treated as an anomalous spike.
const USAGE_SPIKE_FACTOR: i128 = 2;

/// Cheap pre-check: a sample can only be an anomalous spike if it also jumps past
/// the prior context count or the model's context window. Lets callers skip the
/// history estimate for the common, plausible case.
pub(crate) fn is_usage_spike_candidate(
    reported_tokens: i64,
    prior_context_tokens: i64,
    model_context_window: Option<i64>,
) -> bool {
    (prior_context_tokens > 0
        && i128::from(reported_tokens) > i128::from(prior_context_tokens) * USAGE_SPIKE_FACTOR)
        || model_context_window.is_some_and(|window| reported_tokens > window)
}

/// Detect an anomalous single-turn provider usage spike against the local history
/// estimate (for example a seven-fold input_tokens jump right after a local-epoch
/// compaction). The sample must exceed twice the local estimate AND either exceed
/// twice the prior context baseline or the model's context window, so first-turn
/// samples and legitimate growth tracked by the local history are accepted.
pub(crate) fn is_anomalous_usage_spike(
    reported_tokens: i64,
    local_estimate: i64,
    prior_context_tokens: i64,
    model_context_window: Option<i64>,
) -> bool {
    local_estimate > 0
        && i128::from(reported_tokens) > i128::from(local_estimate) * USAGE_SPIKE_FACTOR
        && is_usage_spike_candidate(reported_tokens, prior_context_tokens, model_context_window)
}

pub(crate) async fn context_window_token_status(
    sess: &Session,
    turn_context: &TurnContext,
) -> ContextWindowTokenStatus {
    context_window_token_status_with_config(
        sess,
        turn_context.config.as_ref(),
        turn_context.model_info().as_ref(),
    )
    .await
}

pub(crate) async fn context_window_token_status_for_model(
    sess: &Session,
    config: &Config,
    actor_turn: Option<&TurnContext>,
    model_info: &ModelInfo,
) -> ContextWindowTokenStatus {
    let Some(actor_turn) = actor_turn else {
        return context_window_token_status_with_config(sess, config, model_info).await;
    };
    let mut config = config.clone();
    config.token_budget = super::token_budget::resolve_token_budget(
        actor_turn.configured_token_budget.as_ref(),
        actor_turn.use_model_token_budget_defaults,
        model_info,
    );
    context_window_token_status_with_config(sess, &config, model_info).await
}

async fn context_window_token_status_with_config(
    sess: &Session,
    config: &Config,
    model_info: &ModelInfo,
) -> ContextWindowTokenStatus {
    let state = sess.state.lock().await;
    let active_context_tokens = state.get_total_token_usage();

    // Count either the full active context or only the tokens added after the initial prefix.
    let (auto_compact_scope_tokens, auto_compact_scope_limit, auto_compact_window_prefill_tokens) =
        match config.model_auto_compact_token_limit_scope {
            // The smaller of the two limits. The configured limit is applied to
            // the model info as an override and clamped there to 90% of the
            // context window, so a limit above the window cannot switch
            // auto-compaction off (the model's whole context is reachable before
            // the configured one); an explicit limit below the model's still
            // wins, as before.
            AutoCompactTokenLimitScope::Total => (
                active_context_tokens,
                match (
                    config.model_auto_compact_token_limit,
                    model_info.auto_compact_token_limit(),
                ) {
                    (Some(configured), Some(model)) => Some(configured.min(model)),
                    (configured, model) => configured.or(model),
                },
                None,
            ),
            AutoCompactTokenLimitScope::BodyAfterPrefix => {
                let window = state.auto_compact_window_snapshot();
                let baseline = window.prefill_input_tokens.unwrap_or(active_context_tokens);

                let scope_limit = config
                    .model_auto_compact_token_limit
                    .or_else(|| model_info.auto_compact_token_limit());
                (
                    active_context_tokens.saturating_sub(baseline),
                    scope_limit,
                    window.prefill_input_tokens,
                )
            }
        };

    // The model's full context window is a hard cap, independent of the auto-compaction scope.
    let full_context_window_limit = model_info.resolved_context_window().map(|context_window| {
        context_window.saturating_mul(model_info.effective_context_window_percent) / 100
    });

    // Report remaining tokens against the base (unbuffered) window, capped by the full context.
    let base_window_tokens_remaining = [
        tokens_remaining(auto_compact_scope_limit, auto_compact_scope_tokens),
        tokens_remaining(full_context_window_limit, active_context_tokens),
    ]
    .into_iter()
    .flatten()
    .min();

    // Only reserve the fallback buffer when there is a fallback prompt to use it.
    let auto_compact_fallback_buffer_tokens = config
        .token_budget
        .as_ref()
        .map_or(0, crate::config::TokenBudgetConfig::fallback_buffer_tokens);
    let buffered_auto_compact_limit = auto_compact_scope_limit
        .map(|limit| limit.saturating_add(auto_compact_fallback_buffer_tokens));

    // Force compaction once the buffered window or the model's full context window is reached.
    let full_context_window_limit_reached =
        full_context_window_limit.is_some_and(|limit| active_context_tokens >= limit);
    let token_limit_reached = buffered_auto_compact_limit
        .is_some_and(|limit| auto_compact_scope_tokens >= limit)
        || full_context_window_limit_reached;
    let post_turn_percent = config.model_post_turn_compact_threshold_percent;
    let turn_end_compaction_threshold_reached = post_turn_percent > 0
        && (token_limit_reached
            || full_context_window_limit.is_some_and(|limit| {
                i128::from(active_context_tokens) * 100
                    >= i128::from(limit) * i128::from(post_turn_percent)
            }));

    // Instructions injected just before the prompt belong to this turn. Don't let
    // the prompt estimate trigger a summary before the model sees them together.
    let can_compact_for_input = !state.history.annotated_items().is_empty()
        && !state.history.items_since_last_usage().any(|item| {
            matches!(item, ResponseItem::Message { role, .. } if role == "developer")
                || matches!(
                    item,
                    ResponseItem::FunctionCallOutput { call_id: None, name: Some(name), .. }
                        if name == "proposed_plan"
                )
        });
    let input_scope_limit = buffered_auto_compact_limit;

    let pending_input_policy = match (can_compact_for_input, input_scope_limit) {
        (false, _) => PendingInputPolicy::Ignore,
        (true, None) => PendingInputPolicy::FullWindowOnly,
        (true, Some(buffered_limit)) => PendingInputPolicy::FullWindowAndScope { buffered_limit },
    };
    ContextWindowTokenStatus {
        pending_input_policy,
        active_context_tokens,
        auto_compact_scope_tokens,
        auto_compact_scope_limit,
        full_context_window_limit,
        base_window_tokens_remaining,
        auto_compact_window_prefill_tokens,
        full_context_window_limit_reached,
        token_limit_reached,
        turn_end_compaction_threshold_reached,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::make_session_and_context;
    use crate::session::tests::update_turn_settings_for_test;
    use codex_protocol::models::ContentItem;
    use codex_protocol::models::ResponseItem;
    use codex_protocol::protocol::TokenUsage;
    use pretty_assertions::assert_eq;

    const MODEL_CONTEXT_WINDOW: i64 = 1_000_000;
    const AUTO_COMPACT_LIMIT: i64 = 200_000;

    fn large_user_message() -> ResponseItem {
        ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                // Roughly 25K tokens by the local estimator.
                text: "history ".repeat(12_500),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }
    }

    fn configured_turn(turn: &mut TurnContext, scope: AutoCompactTokenLimitScope) {
        let mut config = (*turn.config).clone();
        config.model_auto_compact_token_limit = Some(AUTO_COMPACT_LIMIT);
        config.model_auto_compact_token_limit_scope = scope;
        turn.config = std::sync::Arc::new(config);
        update_turn_settings_for_test(turn, |settings| {
            let model_info = std::sync::Arc::make_mut(&mut settings.model_info);
            model_info.context_window = Some(MODEL_CONTEXT_WINDOW);
            model_info.auto_compact_token_limit = Some(AUTO_COMPACT_LIMIT);
        });
    }

    fn usage(tokens: i64) -> crate::client_common::SamplingUsage {
        TokenUsage {
            input_tokens: tokens,
            total_tokens: tokens,
            ..Default::default()
        }
        .into()
    }

    #[test]
    fn spike_guard_rejects_post_compaction_spike_but_accepts_legitimate_growth() {
        // First-turn synthetic sample: no prior context and within the window.
        assert!(!is_anomalous_usage_spike(60_000, 12, 0, Some(200_000)));
        // Defect D2: 1,320,792 reported right after local-epoch compaction.
        assert!(is_anomalous_usage_spike(
            1_320_792,
            194_432,
            194_432,
            Some(MODEL_CONTEXT_WINDOW)
        ));
        // Legitimate growth tracked by the local history (<= 2x) is accepted.
        assert!(!is_anomalous_usage_spike(
            380_000,
            194_432,
            194_432,
            Some(MODEL_CONTEXT_WINDOW)
        ));
        // Over 2x the local estimate, but no prior baseline and within the window.
        assert!(!is_anomalous_usage_spike(
            500_000,
            194_432,
            0,
            Some(MODEL_CONTEXT_WINDOW)
        ));
        // Beyond the model window is rejected even without a prior baseline.
        assert!(is_anomalous_usage_spike(
            1_320_792,
            194_432,
            0,
            Some(MODEL_CONTEXT_WINDOW)
        ));
        // Without a local estimate the sample cannot be judged and is accepted.
        assert!(!is_anomalous_usage_spike(
            1_320_792,
            0,
            194_432,
            Some(MODEL_CONTEXT_WINDOW)
        ));
    }

    #[tokio::test]
    async fn spike_guard_keeps_context_occupancy_at_local_estimate_and_bills_usage() {
        let (sess, mut turn) = make_session_and_context().await;
        configured_turn(&mut turn, AutoCompactTokenLimitScope::Total);
        sess.replace_history(vec![large_user_message()], None).await;
        sess.update_token_usage_info(&turn, usage(25_000), /*includes_reasoning*/ false)
            .await
            .expect("record baseline");

        let spiked = TokenUsage {
            input_tokens: 1_320_792,
            cached_input_tokens: 1_000_000,
            output_tokens: 300,
            reasoning_output_tokens: 120,
            total_tokens: 1_320_792,
            ..Default::default()
        }
        .into();
        sess.update_token_usage_info(&turn, spiked, /*includes_reasoning*/ false)
            .await
            .expect("record spiked usage");

        let status = context_window_token_status(&sess, &turn).await;
        assert!(!status.token_limit_reached);
        assert!(!status.full_context_window_limit_reached);
        assert!(
            status.active_context_tokens > 0 && status.active_context_tokens < AUTO_COMPACT_LIMIT,
            "context occupancy should stay at the local estimate, got {}",
            status.active_context_tokens
        );
        let info = sess.state.lock().await.token_info().expect("token info");
        assert_eq!(info.total_token_usage.total_tokens, 25_000 + 1_320_792);
        assert_eq!(
            info.last_token_usage.total_tokens,
            status.active_context_tokens
        );
        // Only the context count is replaced by the local estimate; the provider's
        // per-field breakdown and the caller's includes_reasoning flag are kept.
        assert_eq!(info.last_token_usage.input_tokens, 1_320_792);
        assert_eq!(info.last_token_usage.cached_input_tokens, 1_000_000);
        assert_eq!(info.last_token_usage.output_tokens, 300);
        assert_eq!(info.last_token_usage.reasoning_output_tokens, 120);
        assert_eq!(info.last_usage_includes_reasoning, Some(false));
    }

    #[tokio::test]
    async fn spike_guard_does_not_latch_server_prefill_after_local_epoch_recompute() {
        let (sess, mut turn) = make_session_and_context().await;
        configured_turn(&mut turn, AutoCompactTokenLimitScope::BodyAfterPrefix);
        sess.replace_history(vec![large_user_message()], None).await;
        // A local-epoch compaction recompute installs a local estimate and an estimated prefill.
        sess.recompute_token_usage(&turn).await;
        let local_estimate = sess.get_total_token_usage().await;
        assert!(local_estimate > 0 && local_estimate < AUTO_COMPACT_LIMIT);

        sess.update_token_usage_info(&turn, usage(1_320_792), /*includes_reasoning*/ false)
            .await
            .expect("record spiked usage");

        let snapshot = sess.state.lock().await.auto_compact_window_snapshot();
        assert_eq!(snapshot.prefill_input_tokens, Some(local_estimate));
        let status = context_window_token_status(&sess, &turn).await;
        assert!(!status.token_limit_reached);
        assert_eq!(status.auto_compact_scope_tokens, 0);
        assert_eq!(
            sess.state
                .lock()
                .await
                .token_info()
                .expect("token info")
                .total_token_usage
                .total_tokens,
            1_320_792
        );
    }

    #[tokio::test]
    async fn spike_guard_accepts_growth_within_local_estimate() {
        let (sess, mut turn) = make_session_and_context().await;
        configured_turn(&mut turn, AutoCompactTokenLimitScope::BodyAfterPrefix);
        sess.replace_history(vec![large_user_message()], None).await;
        sess.update_token_usage_info(&turn, usage(25_000), /*includes_reasoning*/ false)
            .await
            .expect("record baseline");
        sess.update_token_usage_info(&turn, usage(40_000), /*includes_reasoning*/ false)
            .await
            .expect("record growth");

        let info = sess.state.lock().await.token_info().expect("token info");
        assert_eq!(info.last_token_usage.total_tokens, 40_000);
        assert_eq!(info.last_usage_includes_reasoning, Some(false));
        assert_eq!(
            sess.state
                .lock()
                .await
                .auto_compact_window_snapshot()
                .prefill_input_tokens,
            Some(25_000)
        );
    }

    #[tokio::test]
    async fn total_scope_honors_explicit_config_limit_over_model_default() {
        let (sess, mut turn) = make_session_and_context().await;
        let mut config = (*turn.config).clone();
        config.model_auto_compact_token_limit = Some(50_000);
        config.model_auto_compact_token_limit_scope = AutoCompactTokenLimitScope::Total;
        turn.config = std::sync::Arc::new(config);
        update_turn_settings_for_test(&mut turn, |settings| {
            let model_info = std::sync::Arc::make_mut(&mut settings.model_info);
            model_info.context_window = Some(200_000);
            model_info.auto_compact_token_limit = Some(150_000);
        });
        sess.update_token_usage_info(
            &turn,
            TokenUsage {
                input_tokens: 60_000,
                total_tokens: 60_000,
                ..Default::default()
            }
            .into(),
            /*includes_reasoning*/ false,
        )
        .await
        .expect("record usage");

        let status = context_window_token_status(&sess, &turn).await;
        assert_eq!(status.auto_compact_scope_limit, Some(50_000));
        assert_eq!(status.auto_compact_scope_tokens, 60_000);
        assert!(status.token_limit_reached);
    }

    #[tokio::test]
    async fn total_scope_falls_back_to_model_limit_when_config_unset() {
        let (sess, mut turn) = make_session_and_context().await;
        let mut config = (*turn.config).clone();
        config.model_auto_compact_token_limit = None;
        config.model_auto_compact_token_limit_scope = AutoCompactTokenLimitScope::Total;
        turn.config = std::sync::Arc::new(config);
        update_turn_settings_for_test(&mut turn, |settings| {
            let model_info = std::sync::Arc::make_mut(&mut settings.model_info);
            model_info.context_window = Some(200_000);
            model_info.auto_compact_token_limit = Some(150_000);
        });
        sess.update_token_usage_info(
            &turn,
            TokenUsage {
                input_tokens: 60_000,
                total_tokens: 60_000,
                ..Default::default()
            }
            .into(),
            /*includes_reasoning*/ false,
        )
        .await
        .expect("record usage");

        let status = context_window_token_status(&sess, &turn).await;
        assert_eq!(status.auto_compact_scope_limit, Some(150_000));
        assert_eq!(status.auto_compact_scope_tokens, 60_000);
        assert!(!status.token_limit_reached);
    }
}
