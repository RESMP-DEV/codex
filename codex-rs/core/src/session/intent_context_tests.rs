//! Tests for the per-turn operator intent anchor block.

use super::tests::make_session_and_context;
use super::tests::make_session_and_context_with_auth_and_config_and_rx;
use super::turn_context::TurnContext;
use crate::compact::CompactedHistoryMetadata;
use crate::context::OperatorIntentAnchor;
use crate::context::world_state::WorldStateSnapshot;
use codex_features::Feature;
use codex_history::ResponseItemEnvelope;
use codex_login::CodexAuth;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ResponseItem;
use codex_protocol::plan_tool::PlanItemArg;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_protocol::protocol::SessionSource;
use pretty_assertions::assert_eq;

/// Returns the text of every intent anchor block in the model's history.
fn intent_blocks(items: &[ResponseItemEnvelope]) -> Vec<String> {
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
            if !kinds
                .iter()
                .any(|kind| kind.0 == OperatorIntentAnchor::KIND)
            {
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

fn intent_block_kinds(items: &[ResponseItemEnvelope]) -> Vec<ContentItemKind> {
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
                .filter(|kinds| {
                    kinds
                        .iter()
                        .any(|kind| kind.0 == OperatorIntentAnchor::KIND)
                })
                .cloned()
        })
        .flatten()
        .collect()
}

async fn record_user_message(
    session: &super::session::Session,
    turn_context: &TurnContext,
    id: &str,
    text: &str,
) {
    let item = ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: Some(codex_protocol::ResponseItemId::from_server(id.to_string())),
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: text.to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    };
    session
        .record_conversation_items(
            turn_context,
            turn_context.model_info(),
            std::slice::from_ref(&item),
        )
        .await;
}

async fn save_completed_plan(session: &super::session::Session, step: &str) {
    let codex_home = session.codex_home().await;
    crate::plan_store::save_plan(
        codex_home.as_path(),
        session.thread_id,
        &UpdatePlanArgs {
            explanation: None,
            plan: vec![PlanItemArg {
                step: step.to_string(),
                status: StepStatus::Completed,
            }],
        },
    )
    .expect("save completed plan");
}

async fn record_operator_intent_anchor(
    session: &super::session::Session,
    turn_context: &TurnContext,
) {
    session
        .record_operator_intent_anchor(turn_context, turn_context.model_info())
        .await;
}

#[tokio::test]
async fn intent_context_is_absent_without_user_messages() {
    let (session, turn_context) = make_session_and_context().await;

    record_operator_intent_anchor(&session, &turn_context).await;

    let history = session.clone_history().await;
    assert_eq!(
        intent_blocks(history.annotated_items()),
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn anchor_is_built_from_user_messages_and_excludes_injected_and_assistant_text() {
    let (session, turn_context) = make_session_and_context().await;
    record_user_message(&session, &turn_context, "u-1", "Fix the failing test.").await;
    // An injected anchor block from an earlier turn must not feed the next anchor.
    record_operator_intent_anchor(&session, &turn_context).await;
    let assistant_item = ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: Some(codex_protocol::ResponseItemId::from_server(
            "a-1".to_string(),
        )),
        role: "assistant".to_string(),
        content: vec![ContentItem::InputText {
            text: "Fix the assistant ask.".to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    };
    session
        .record_conversation_items(
            &turn_context,
            turn_context.model_info(),
            std::slice::from_ref(&assistant_item),
        )
        .await;

    record_operator_intent_anchor(&session, &turn_context).await;

    let history = session.clone_history().await;
    let blocks = intent_blocks(history.annotated_items());
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(
        blocks[0].contains("1. [root] Fix the failing test."),
        "{blocks:?}"
    );
    assert!(!blocks[0].contains("assistant ask"), "{blocks:?}");
}

#[tokio::test]
async fn a_completed_ask_leaves_the_anchor() {
    let (session, turn_context) = make_session_and_context().await;
    record_user_message(&session, &turn_context, "u-1", "Write the rollout notes.").await;
    record_user_message(
        &session,
        &turn_context,
        "u-2",
        "Deploy the service to staging.",
    )
    .await;
    record_operator_intent_anchor(&session, &turn_context).await;
    let blocks = intent_blocks(session.clone_history().await.annotated_items());
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(
        blocks[0].contains("Deploy the service to staging."),
        "{blocks:?}"
    );

    save_completed_plan(&session, "Deploy the service to staging").await;
    record_operator_intent_anchor(&session, &turn_context).await;

    let blocks = intent_blocks(session.clone_history().await.annotated_items());
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(
        !blocks[0].contains("Deploy the service to staging."),
        "{blocks:?}"
    );
    assert!(blocks[0].contains("Write the rollout notes."), "{blocks:?}");
}

#[tokio::test]
async fn a_later_turn_replaces_the_earlier_intent_block() {
    let (session, turn_context) = make_session_and_context().await;
    record_user_message(&session, &turn_context, "u-1", "Fix the first bug.").await;
    record_operator_intent_anchor(&session, &turn_context).await;

    record_user_message(&session, &turn_context, "u-2", "Verify the second fix.").await;
    record_operator_intent_anchor(&session, &turn_context).await;

    let history = session.clone_history().await;
    let blocks = intent_blocks(history.annotated_items());
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(
        blocks[0].contains("1. [root] Fix the first bug."),
        "{blocks:?}"
    );
    assert!(
        blocks[0].contains("2. Verify the second fix."),
        "{blocks:?}"
    );
}

fn user_item(id: &str, text: &str) -> ResponseItemEnvelope {
    ResponseItemEnvelope::new(ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: Some(codex_protocol::ResponseItemId::from_server(id.to_string())),
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: text.to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    })
}

#[tokio::test]
async fn the_turn_after_summary_compaction_keeps_the_root_ask_from_the_intent_file() {
    // The compaction carry belongs to the retained-context feature.
    let (session, turn_context, _rx) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        |config| {
            config
                .features
                .enable(Feature::RetainedOperatorContext)
                .expect("enable retained operator context");
        },
    )
    .await;
    record_user_message(
        &session,
        &turn_context,
        "u-1",
        "Ensure compaction keeps asks.",
    )
    .await;
    record_user_message(
        &session,
        &turn_context,
        "u-2",
        "Keep the second operator ask.",
    )
    .await;
    record_operator_intent_anchor(&session, &turn_context).await;
    // An ask that arrives after that save, during the turn that compacts: it
    // is in the history and not in the intent file.
    record_user_message(
        &session,
        &turn_context,
        "u-mid",
        "Keep the mid-turn operator ask.",
    )
    .await;

    let (window_number, window_ids) = session.advance_auto_compact_window().await;
    // A summary compaction keeps none of the messages that held an ask.
    session
        .replace_compacted_history(
            vec![user_item(
                "u-later",
                "Continue with the third operator ask.",
            )],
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

    // The compaction pass re-injects exactly one anchor, read from the intent file.
    let blocks = intent_blocks(session.clone_history().await.annotated_items());
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    // It also persists what it merged from the pre-compaction history: the
    // mid-turn ask was never saved, and from here on only the file holds it.
    let stored =
        crate::intent_store::load_intent(&turn_context.config.codex_home, session.thread_id)
            .expect("load intent")
            .expect("intent document");
    let stored_texts: Vec<&str> = stored.asks.iter().map(|ask| ask.text.as_str()).collect();
    assert!(
        stored_texts.contains(&"Keep the mid-turn operator ask."),
        "{stored_texts:?}"
    );
    assert!(
        blocks[0].contains("Ensure compaction keeps asks."),
        "{blocks:?}"
    );
    assert!(
        blocks[0].contains("Keep the second operator ask."),
        "{blocks:?}"
    );

    // The next turn rebuilds it as one replacement block holding root and new asks.
    record_operator_intent_anchor(&session, &turn_context).await;

    let history = session.clone_history().await;
    let blocks = intent_blocks(history.annotated_items());
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(
        blocks[0].contains("1. [root] Ensure compaction keeps asks."),
        "{blocks:?}"
    );
    assert!(
        blocks[0].contains("Keep the second operator ask."),
        "{blocks:?}"
    );
    assert!(
        blocks[0].contains("Continue with the third operator ask."),
        "{blocks:?}"
    );
    assert_eq!(blocks[0].matches("[root]").count(), 1, "{blocks:?}");
    assert_eq!(
        intent_block_kinds(history.annotated_items()),
        vec![ContentItemKind(OperatorIntentAnchor::KIND.to_string())]
    );
}

#[tokio::test]
async fn a_retained_anchor_is_replaced_by_one_holding_the_mid_turn_ask() {
    // The replacement items carry the block an earlier pass retained. It was
    // rendered before the ask that arrived during the compacting turn, so
    // leaving it alone would drop that ask from the block and from the file.
    // The compaction carry belongs to the retained-context feature.
    let (session, turn_context, _rx) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        |config| {
            config
                .features
                .enable(Feature::RetainedOperatorContext)
                .expect("enable retained operator context");
        },
    )
    .await;
    record_user_message(
        &session,
        &turn_context,
        "u-1",
        "Ensure compaction keeps asks.",
    )
    .await;
    record_operator_intent_anchor(&session, &turn_context).await;
    record_user_message(
        &session,
        &turn_context,
        "u-mid",
        "Keep the mid-turn operator ask.",
    )
    .await;
    let retained = ResponseItemEnvelope::new(crate::context::ContextualUserFragment::into(
        OperatorIntentAnchor::new(
            session.thread_id.to_string(),
            vec![crate::intent_store::IntentAsk {
                text: "Ensure compaction keeps asks.".to_string(),
            }],
        ),
    ));

    let (window_number, window_ids) = session.advance_auto_compact_window().await;
    session
        .replace_compacted_history(
            vec![
                retained,
                user_item("u-later", "Continue with the third operator ask."),
            ],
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

    let blocks = intent_blocks(session.clone_history().await.annotated_items());
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(
        blocks[0].contains("Keep the mid-turn operator ask."),
        "{blocks:?}"
    );
    let stored =
        crate::intent_store::load_intent(&turn_context.config.codex_home, session.thread_id)
            .expect("load intent")
            .expect("intent document");
    let stored_texts: Vec<&str> = stored.asks.iter().map(|ask| ask.text.as_str()).collect();
    assert!(
        stored_texts.contains(&"Keep the mid-turn operator ask."),
        "{stored_texts:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_intent_file_is_left_along_and_the_anchor_is_built_from_history() {
    // A read failure that is not corruption must not end in a save: the save
    // would replace the stored root ask with whatever history still holds.
    use std::os::unix::fs::PermissionsExt;
    let (session, turn_context) = make_session_and_context().await;
    record_user_message(
        &session,
        &turn_context,
        "u-1",
        "Keep the stored root ask alive.",
    )
    .await;
    record_operator_intent_anchor(&session, &turn_context).await;
    let path =
        crate::intent_store::intent_file_path(&turn_context.config.codex_home, session.thread_id);
    let before = std::fs::read(&path).expect("read intent");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))
        .expect("make the intent file unreadable");
    let unreadable = std::fs::read(&path).is_err();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("restore the intent file");
    if !unreadable {
        // A privileged process can read it anyway; the fixture cannot apply.
        return;
    }
    // The same unreadable state for the recording, restored afterwards.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))
        .expect("make the intent file unreadable");
    record_user_message(
        &session,
        &turn_context,
        "u-2",
        "Keep the second operator ask.",
    )
    .await;
    record_operator_intent_anchor(&session, &turn_context).await;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("restore the intent file");
    let after = std::fs::read(&path).expect("read intent after restoring");

    assert_eq!(
        before, after,
        "an unreadable intent file must not be rewritten"
    );
    let blocks = intent_blocks(session.clone_history().await.annotated_items());
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(
        blocks[0].contains("Keep the second operator ask."),
        "{blocks:?}"
    );
}

#[tokio::test]
async fn a_corrupt_intent_file_is_rebuilt_from_history() {
    let (session, turn_context) = make_session_and_context().await;
    record_user_message(
        &session,
        &turn_context,
        "u-1",
        "Rebuild the anchor from history.",
    )
    .await;
    record_operator_intent_anchor(&session, &turn_context).await;
    let path =
        crate::intent_store::intent_file_path(&turn_context.config.codex_home, session.thread_id);
    std::fs::write(&path, "not an intent document").expect("corrupt the intent file");

    record_operator_intent_anchor(&session, &turn_context).await;

    let stored =
        crate::intent_store::load_intent(&turn_context.config.codex_home, session.thread_id)
            .expect("load intent")
            .expect("rebuilt document");
    assert_eq!(stored.asks[0].text, "Rebuild the anchor from history.");
}

#[test]
fn retained_context_is_for_sessions_an_operator_drives() {
    use super::retained_context_applies;
    use codex_protocol::protocol::InternalSessionSource;
    use codex_protocol::protocol::SubAgentSource;
    use pretty_assertions::assert_eq;

    for source in [
        SessionSource::Cli,
        SessionSource::VSCode,
        SessionSource::Exec,
        SessionSource::Mcp,
        SessionSource::Custom("editor".to_string()),
        SessionSource::Unknown,
    ] {
        assert_eq!(retained_context_applies(&source), true, "{source:?}");
    }
    // A guardian review and any sub-agent run on machine-written prompts: an
    // anchor harvested there once put a guardian approval request inside the
    // guardian's own request.
    for source in [
        SessionSource::Internal(InternalSessionSource::Guardian),
        SessionSource::SubAgent(SubAgentSource::Other("guardian-reviewer".to_string())),
        SessionSource::SubAgent(SubAgentSource::Review),
    ] {
        assert_eq!(retained_context_applies(&source), false, "{source:?}");
    }
}
