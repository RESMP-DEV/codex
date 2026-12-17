//! Injects the thread's operator intent anchor into the model's context at the start of every turn.
//!
//! The anchor restates the thread's outstanding operator asks. The asks are
//! persisted per thread in `codex_home/intents/<thread_id>.json`, oldest first,
//! because a summary compaction drops older user messages. Each turn merges the
//! asks still in history into that record, saves it, and records one block; the
//! earlier block is removed first so the context holds exactly one anchor.

use std::path::Path;

use super::session::Session;
use super::turn_context::TurnContext;
use crate::context::ContextualUserFragment;
use crate::context::OperatorIntentAnchor;
use crate::context::extract_operator_asks;
use crate::context::is_operator_message;
use crate::intent_store::IntentAsk;
use codex_history::ResponseItemEnvelope;
use codex_protocol::ThreadId;
use codex_protocol::openai_models::ModelInfo;

/// The asks already persisted for the thread, and whether the file may be
/// rewritten afterwards.
#[derive(Debug)]
pub(super) enum StoredAsks {
    /// Read, or absent. A corrupt file is rebuilt from history.
    Loaded(Vec<IntentAsk>, Vec<String>, Vec<String>),
    /// Could not be read for a reason other than corruption. The anchor is
    /// built from history alone and the file is left alone: saving over it
    /// would turn a transient read failure into the loss of the stored root
    /// ask, which is the one thing this file exists to keep.
    Unreadable,
}

impl StoredAsks {
    pub(super) fn into_parts(self) -> (Vec<IntentAsk>, Vec<String>, Vec<String>, bool) {
        match self {
            Self::Loaded(asks, retired, retired_constraints) => {
                (asks, retired, retired_constraints, true)
            }
            Self::Unreadable => (Vec::new(), Vec::new(), Vec::new(), false),
        }
    }
}

pub(super) fn stored_asks(codex_home: &Path, thread_id: ThreadId) -> StoredAsks {
    match crate::intent_store::load_intent(codex_home, thread_id) {
        Ok(document) => match document {
            Some(document) => StoredAsks::Loaded(
                document.asks,
                document.retired,
                document.retired_constraints,
            ),
            None => StoredAsks::Loaded(Vec::new(), Vec::new(), Vec::new()),
        },
        Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
            tracing::warn!(
                thread_id = %thread_id,
                error = %err,
                "the intent document is corrupt; rebuilding it from history"
            );
            StoredAsks::Loaded(Vec::new(), Vec::new(), Vec::new())
        }
        Err(err) => {
            tracing::warn!(
                thread_id = %thread_id,
                error = %err,
                "failed to read the intent document; leaving the file untouched this turn"
            );
            StoredAsks::Unreadable
        }
    }
}

impl Session {
    /// Merges, persists, and records the operator intent anchor as a single
    /// model-visible block.
    ///
    /// The earlier anchor block is always removed; when no outstanding asks
    /// remain, no new block is recorded.
    pub(super) async fn record_operator_intent_anchor(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
    ) {
        let codex_home = &turn_context.config.codex_home;
        let (stored, stored_retired, stored_retired_constraints, may_save) =
            stored_asks(codex_home, self.thread_id).into_parts();
        let stored_plan = match crate::plan_store::load_plan(codex_home, self.thread_id) {
            Ok(plan) => plan,
            Err(err) => {
                tracing::warn!(
                    thread_id = %self.thread_id,
                    error = %err,
                    "failed to load the stored plan document for intent extraction"
                );
                None
            }
        };
        // Only the removal and the copy of operator messages happen under the
        // session lock; extraction runs on the copy after it is released.
        let operator_messages: Vec<ResponseItemEnvelope> = {
            let mut state = self.state.lock().await;
            state
                .history
                .remove_content_kind(OperatorIntentAnchor::KIND);
            state
                .history
                .annotated_items()
                .iter()
                .filter(|envelope| is_operator_message(&envelope.item))
                .cloned()
                .collect()
        };
        let (asks, retired) = extract_operator_asks(
            &operator_messages,
            stored_plan.as_ref(),
            &stored,
            &stored_retired,
        );

        if may_save
            && (asks != stored || retired != stored_retired)
            && let Err(err) = crate::intent_store::save_intent(
                codex_home,
                self.thread_id,
                &asks,
                &retired,
                &stored_retired_constraints,
            )
        {
            tracing::warn!(
                thread_id = %self.thread_id,
                error = %err,
                "failed to save the intent document"
            );
        }
        if asks.is_empty() {
            return;
        }
        let anchor = OperatorIntentAnchor::new(self.thread_id.to_string(), asks);
        let item = ContextualUserFragment::into(anchor);
        self.record_conversation_items(turn_context, model_info, std::slice::from_ref(&item))
            .await;
    }
}
