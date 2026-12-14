//! Injects the stored plan into the model's context at the start of every turn.
//!
//! The plan document lives in `codex_home/plans/<thread_id>.json`. Every turn
//! records one block with the stored content; the earlier block is removed first
//! so the model's context holds exactly one current plan.

use super::session::Session;
use super::turn_context::TurnContext;
use crate::context::ContextualUserFragment;
use crate::context::PlanContext;
use codex_protocol::config_types::ModeKind;
use codex_protocol::openai_models::ModelInfo;

impl Session {
    /// Records the current plan as a single model-visible block.
    ///
    /// A missing plan file leaves the model without a plan block; an earlier
    /// block is removed so the context never carries a stale plan.
    pub(super) async fn record_plan_context(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
    ) {
        // Load before touching history. A read error must not remove the plan
        // block already in context: the stored plan exists and is unchanged.
        let document = match crate::plan_store::load_plan(
            &turn_context.config.codex_home,
            self.thread_id,
        ) {
            Ok(document) => document,
            Err(err) => {
                tracing::warn!(
                    thread_id = %self.thread_id,
                    error = %err,
                    "failed to load the stored plan document; keeping the plan block already in context"
                );
                return;
            }
        };
        {
            let mut state = self.state.lock().await;
            state.history.remove_content_kind(PlanContext::KIND);
        }
        let Some(document) = document else {
            return;
        };
        let update_plan_available =
            turn_context.config.update_plan_enabled && turn_context.mode() != ModeKind::Plan;
        let item = ContextualUserFragment::into(PlanContext::new(
            self.thread_id.to_string(),
            &document,
            update_plan_available,
        ));
        self.record_conversation_items(turn_context, model_info, std::slice::from_ref(&item))
            .await;
    }

    /// Removes the plan block without recording a new one.
    ///
    /// The plan handler calls this after a successful update: the block in
    /// context still shows the previous plan, and recording the new one there
    /// would place a message between the tool call and its output. The tool
    /// output carries the new plan; the next turn records the stored one.
    pub(crate) async fn drop_plan_context(&self) {
        let mut state = self.state.lock().await;
        state.history.remove_content_kind(PlanContext::KIND);
    }
}
