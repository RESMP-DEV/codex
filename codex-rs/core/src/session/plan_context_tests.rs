//! Tests for the per-turn plan context block.

use super::tests::make_session_and_context;
use super::turn_context::TurnContext;
use crate::compact::CompactedHistoryMetadata;
use crate::context::PlanContext;
use crate::context::world_state::WorldStateSnapshot;
use crate::plan_store;
use codex_history::ResponseItemEnvelope;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ResponseItem;
use codex_protocol::plan_tool::PlanItemArg;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use pretty_assertions::assert_eq;

fn plan_args(step: &str) -> UpdatePlanArgs {
    UpdatePlanArgs {
        explanation: Some("Keep the objective visible".to_string()),
        plan: vec![
            PlanItemArg {
                step: step.to_string(),
                status: StepStatus::InProgress,
            },
            PlanItemArg {
                step: "Report the result".to_string(),
                status: StepStatus::Pending,
            },
        ],
    }
}

/// Returns the text of every plan context block in the model's history.
fn plan_blocks(items: &[ResponseItemEnvelope]) -> Vec<String> {
    items
        .iter()
        .filter_map(|envelope| {
            let ResponseItem::Message {
                role,
                content,
                internal_chat_message_metadata_passthrough: Some(metadata),
                ..
            } = &envelope.item
            else {
                return None;
            };
            if role != "developer" {
                return None;
            }
            let kinds = metadata.content_item_kinds.as_ref()?;
            if !kinds.iter().any(|kind| kind.0 == PlanContext::KIND) {
                return None;
            }
            let mut text = String::new();
            for part in content {
                if let ContentItem::InputText { text: part } = part {
                    text.push_str(part);
                }
            }
            Some(text)
        })
        .collect()
}

fn plan_block_kinds(items: &[ResponseItemEnvelope]) -> Vec<ContentItemKind> {
    items
        .iter()
        .filter_map(|envelope| {
            let ResponseItem::Message {
                internal_chat_message_metadata_passthrough: Some(metadata),
                ..
            } = &envelope.item
            else {
                return None;
            };
            metadata
                .content_item_kinds
                .as_ref()
                .filter(|kinds| kinds.iter().any(|kind| kind.0 == PlanContext::KIND))
                .cloned()
        })
        .flatten()
        .collect()
}

async fn record_plan_context(session: &super::session::Session, turn_context: &TurnContext) {
    session
        .record_plan_context(turn_context, turn_context.model_info())
        .await;
}

#[tokio::test]
async fn plan_context_is_absent_without_a_stored_plan() {
    let (session, turn_context) = make_session_and_context().await;

    record_plan_context(&session, &turn_context).await;

    let history = session.clone_history().await;
    assert_eq!(plan_blocks(history.annotated_items()), Vec::<String>::new());
}

#[tokio::test]
async fn a_plan_load_error_keeps_the_block_already_in_context() {
    // The stored plan is unchanged by a read failure, so the block the model
    // already holds must survive it instead of being removed and not replaced.
    let (session, mut turn_context) = make_session_and_context().await;
    std::sync::Arc::make_mut(&mut turn_context.config).update_plan_enabled = true;
    plan_store::save_plan(
        &turn_context.config.codex_home,
        session.thread_id,
        &plan_args("Write the failing test"),
    )
    .expect("save plan");
    record_plan_context(&session, &turn_context).await;
    assert_eq!(
        plan_blocks(session.clone_history().await.annotated_items()).len(),
        1
    );

    std::fs::write(
        plan_store::plan_file_path(&turn_context.config.codex_home, session.thread_id),
        "not a plan document",
    )
    .expect("corrupt the stored plan");

    record_plan_context(&session, &turn_context).await;

    let blocks = plan_blocks(session.clone_history().await.annotated_items());
    assert_eq!(
        blocks.len(),
        1,
        "the existing block should be kept: {blocks:?}"
    );
    assert!(blocks[0].contains("Write the failing test"));
}

#[tokio::test]
async fn plan_block_omits_the_reminder_when_update_plan_is_off() {
    let (session, turn_context) = make_session_and_context().await;
    assert!(
        !turn_context.config.update_plan_enabled,
        "the harness default must leave update_plan off for this test"
    );
    plan_store::save_plan(
        &turn_context.config.codex_home,
        session.thread_id,
        &plan_args("Write the failing test"),
    )
    .expect("save plan");

    record_plan_context(&session, &turn_context).await;

    let history = session.clone_history().await;
    let blocks = plan_blocks(history.annotated_items());
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(blocks[0].contains("[in_progress] Write the failing test"));
    assert!(!blocks[0].contains("call update_plan"), "{}", blocks[0]);
}

#[tokio::test]
async fn removing_the_retained_blocks_clears_the_plan_and_the_open_work() {
    // Used when the blocks do not belong in the session (feature off, or a
    // reviewer/sub-agent session): what an earlier turn recorded must go.
    let (session, mut turn_context) = make_session_and_context().await;
    std::sync::Arc::make_mut(&mut turn_context.config).update_plan_enabled = true;
    plan_store::save_plan(
        &turn_context.config.codex_home,
        session.thread_id,
        &plan_args("Write the failing test"),
    )
    .expect("save plan");
    record_plan_context(&session, &turn_context).await;
    session
        .record_open_work_items(
            &turn_context,
            turn_context.model_info(),
            vec![crate::context::WorkGateItem {
                id: "wf-own".to_string(),
                kind: None,
                surface: None,
                reason: None,
                status: Some("open".to_string()),
                created_at: None,
                cwd: None,
                session: Some(session.thread_id.to_string()),
            }],
        )
        .await;
    assert_eq!(
        plan_blocks(session.clone_history().await.annotated_items()).len(),
        1
    );

    session.remove_retained_context_blocks().await;

    assert_eq!(
        plan_blocks(session.clone_history().await.annotated_items()),
        Vec::<String>::new()
    );
    let mut state = session.state.lock().await;
    for kind in [
        crate::context::OperatorIntentAnchor::KIND,
        crate::context::PlanContext::KIND,
        crate::context::OpenWorkView::KIND,
    ] {
        assert_eq!(state.history.remove_content_kind(kind), 0, "{kind}");
    }
}

#[tokio::test]
async fn dropping_the_block_leaves_none_until_the_next_turn_records_it() {
    // The plan handler drops the stale block after a successful update; the
    // tool output carries the new plan, and the next turn records it.
    let (session, mut turn_context) = make_session_and_context().await;
    std::sync::Arc::make_mut(&mut turn_context.config).update_plan_enabled = true;
    plan_store::save_plan(
        &turn_context.config.codex_home,
        session.thread_id,
        &plan_args("Write the failing test"),
    )
    .expect("save plan");
    record_plan_context(&session, &turn_context).await;
    assert_eq!(
        plan_blocks(session.clone_history().await.annotated_items()).len(),
        1
    );

    session.drop_plan_context().await;

    assert_eq!(
        plan_blocks(session.clone_history().await.annotated_items()),
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn plan_context_is_present_with_a_stored_plan() {
    let (session, mut turn_context) = make_session_and_context().await;
    // The reminder names update_plan, so it is only emitted when the tool is on.
    std::sync::Arc::make_mut(&mut turn_context.config).update_plan_enabled = true;
    plan_store::save_plan(
        &turn_context.config.codex_home,
        session.thread_id,
        &plan_args("Write the failing test"),
    )
    .expect("save plan");

    record_plan_context(&session, &turn_context).await;

    let history = session.clone_history().await;
    let blocks = plan_blocks(history.annotated_items());
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    let block = &blocks[0];
    assert!(block.contains(&session.thread_id.to_string()), "{block}");
    assert!(
        block.contains("[in_progress] Write the failing test"),
        "{block}"
    );
    assert!(block.contains("[pending] Report the result"), "{block}");
    assert!(
        block.contains(
            "before ending the turn, call update_plan; a step is not done until its evidence ran."
        ),
        "{block}"
    );
}

#[tokio::test]
async fn a_later_turn_replaces_the_earlier_plan_block() {
    let (session, turn_context) = make_session_and_context().await;
    plan_store::save_plan(
        &turn_context.config.codex_home,
        session.thread_id,
        &plan_args("First step"),
    )
    .expect("save plan");

    record_plan_context(&session, &turn_context).await;

    plan_store::save_plan(
        &turn_context.config.codex_home,
        session.thread_id,
        &plan_args("Second step"),
    )
    .expect("save updated plan");
    record_plan_context(&session, &turn_context).await;

    let history = session.clone_history().await;
    let blocks = plan_blocks(history.annotated_items());
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(
        blocks[0].contains("[in_progress] Second step"),
        "{blocks:?}"
    );
    assert!(!blocks[0].contains("First step"), "{blocks:?}");
}

#[tokio::test]
async fn the_next_turn_after_compaction_holds_one_plan_block() {
    let (session, turn_context) = make_session_and_context().await;
    plan_store::save_plan(
        &turn_context.config.codex_home,
        session.thread_id,
        &plan_args("Survive compaction"),
    )
    .expect("save plan");
    record_plan_context(&session, &turn_context).await;

    let (window_number, window_ids) = session.advance_auto_compact_window().await;
    session
        .replace_compacted_history(
            vec![ResponseItemEnvelope::new(ResponseItem::Message {
                status: None,
                encrypted_content: None,
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputText {
                    text: "compacted history".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            })],
            turn_context.to_turn_context_item(),
            WorldStateSnapshot::default(),
            /*rejected_audio_file_ids*/ Default::default(),
            CompactedHistoryMetadata {
                input_goal_ids: Default::default(),
                message: "summary".to_string(),
                window_number,
                window_ids,
                compaction_response_id: None,
                compaction_model_hash: None,
                reviewer_compaction_hash: None,
            },
        )
        .await;

    record_plan_context(&session, &turn_context).await;

    let history = session.clone_history().await;
    let blocks = plan_blocks(history.annotated_items());
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(
        blocks[0].contains("[in_progress] Survive compaction"),
        "{blocks:?}"
    );
    assert_eq!(
        plan_block_kinds(history.annotated_items()),
        vec![ContentItemKind(PlanContext::KIND.to_string())]
    );
}
