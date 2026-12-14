//! Tests for the per-turn open-work block: what the model sees, and what it
//! does not, for the items this thread raised and the items others left open.

use super::tests::make_session_and_context;
use super::tests::make_session_and_context_with_auth_and_config_and_rx;
use super::turn_context::TurnContext;
use crate::compact::CompactedHistoryMetadata;
use crate::context::OpenWorkView;
use crate::context::WorkGateItem;
use crate::context::world_state::WorldStateSnapshot;
use codex_features::Feature;
use codex_history::ResponseItemEnvelope;
use codex_login::CodexAuth;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

fn gate_item(id: &str, session: Option<&str>, cwd: Option<&str>) -> WorkGateItem {
    WorkGateItem {
        id: id.to_string(),
        kind: Some("fix".to_string()),
        surface: Some("/repo/src/lib.rs".to_string()),
        reason: Some("build died mid-flight".to_string()),
        status: Some("open".to_string()),
        created_at: None,
        cwd: cwd.map(str::to_string),
        session: session.map(str::to_string),
    }
}

/// Returns the text of every open-work block in the model's history.
fn open_work_blocks(items: &[ResponseItemEnvelope]) -> Vec<String> {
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
            if !kinds.iter().any(|kind| kind.0 == OpenWorkView::KIND) {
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

async fn record_items(
    session: &super::session::Session,
    turn_context: &TurnContext,
    items: Vec<WorkGateItem>,
) {
    session
        .record_open_work_items(turn_context, turn_context.model_info(), items)
        .await;
}

async fn blocks(session: &super::session::Session) -> Vec<String> {
    let history = session.clone_history().await;
    open_work_blocks(history.annotated_items())
}

#[tokio::test]
async fn an_empty_ledger_emits_no_block() {
    let (session, turn_context) = make_session_and_context().await;

    record_items(&session, &turn_context, Vec::new()).await;

    assert!(blocks(&session).await.is_empty());
}

#[tokio::test]
async fn an_item_of_this_thread_is_listed_and_listed_once() {
    let (session, turn_context) = make_session_and_context().await;
    let thread_id = session.thread_id.to_string();
    // Raised by this thread; its recorded directory need not match the session's.
    let item = gate_item("wf-own", Some(&thread_id), Some("/elsewhere/entirely"));

    record_items(&session, &turn_context, vec![item.clone()]).await;
    record_items(&session, &turn_context, vec![item]).await;

    let blocks = blocks(&session).await;
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(
        blocks[0].contains("Raised by this thread and still open"),
        "{blocks:?}"
    );
    assert!(
        blocks[0].contains("- wf-own (fix) /repo/src/lib.rs -- build died mid-flight"),
        "{blocks:?}"
    );
    assert!(!blocks[0].contains("from other sessions ("), "{blocks:?}");
}

#[tokio::test]
async fn closing_the_item_removes_the_block() {
    let (session, turn_context) = make_session_and_context().await;
    let thread_id = session.thread_id.to_string();
    record_items(
        &session,
        &turn_context,
        vec![gate_item("wf-own", Some(&thread_id), None)],
    )
    .await;
    assert_eq!(blocks(&session).await.len(), 1);

    let mut closed = gate_item("wf-own", Some(&thread_id), None);
    closed.status = Some("fixed".to_string());
    record_items(&session, &turn_context, vec![closed]).await;

    assert!(
        blocks(&session).await.is_empty(),
        "a closed ledger must not leave a stale block"
    );
}

#[tokio::test]
async fn another_threads_item_is_shown_as_not_this_threads_to_close() {
    let (session, turn_context) = make_session_and_context().await;
    let cwd = session.get_config().await.cwd.to_string_lossy().to_string();

    record_items(
        &session,
        &turn_context,
        vec![
            gate_item("wf-other", Some("another-thread"), Some(&cwd)),
            gate_item(
                "wf-elsewhere",
                Some("another-thread"),
                Some("/definitely/not/here"),
            ),
        ],
    )
    .await;

    let blocks = blocks(&session).await;
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(
        blocks[0].contains("not this thread's to close"),
        "{blocks:?}"
    );
    assert!(blocks[0].contains("- wf-other (fix)"), "{blocks:?}");
    assert!(!blocks[0].contains("wf-elsewhere"), "{blocks:?}");
    assert!(
        blocks[0].contains("Leave the other sessions' items to their owners"),
        "{blocks:?}"
    );
}

#[cfg(unix)]
fn probe(script: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("/bin/sh");
    command.args(["-c", script]).kill_on_drop(true);
    command
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_probe_keeps_the_block_already_in_context() {
    // A probe failure says nothing about the ledger. Removing the block would
    // hide this thread's own open items for a turn.
    let (session, turn_context) = make_session_and_context().await;
    record_items(
        &session,
        &turn_context,
        vec![gate_item(
            "wf-own",
            Some(&session.thread_id.to_string()),
            None,
        )],
    )
    .await;
    assert_eq!(blocks(&session).await.len(), 1);

    for script in [
        "exit 3".to_string(),
        "sleep 30".to_string(),
        // A stream, not an argument list: 300000 shell words exceed ARG_MAX
        // on macOS, and the probe would then fail for the wrong reason.
        format!(
            "head -c {} /dev/zero | tr '\\0' x",
            super::open_work::WORK_GATE_MAX_OUTPUT_BYTES + 10
        ),
        "echo '[{\"nope\":1}]'".to_string(),
    ] {
        session
            .record_open_work_view_from(
                &turn_context,
                turn_context.model_info(),
                &mut probe(&script),
            )
            .await;
        assert_eq!(
            blocks(&session).await.len(),
            1,
            "a failing probe ({script}) must keep the block"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_successful_empty_list_removes_the_block() {
    let (session, turn_context) = make_session_and_context().await;
    record_items(
        &session,
        &turn_context,
        vec![gate_item(
            "wf-own",
            Some(&session.thread_id.to_string()),
            None,
        )],
    )
    .await;
    assert_eq!(blocks(&session).await.len(), 1);

    session
        .record_open_work_view_from(
            &turn_context,
            turn_context.model_info(),
            &mut probe("echo '[]'"),
        )
        .await;

    assert_eq!(blocks(&session).await, Vec::<String>::new());
}

#[cfg(unix)]
#[tokio::test]
async fn the_probe_output_replaces_the_block_with_this_threads_items() {
    let (session, turn_context) = make_session_and_context().await;
    let json = format!(
        "echo '[{{\"id\":\"wf-probed\",\"status\":\"open\",\"session\":\"{}\"}}]'",
        session.thread_id
    );
    // The script is owned by the test for the life of the call.
    let script: &'static str = Box::leak(json.into_boxed_str());
    session
        .record_open_work_view_from(&turn_context, turn_context.model_info(), &mut probe(script))
        .await;

    let blocks = blocks(&session).await;
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(blocks[0].contains("wf-probed"), "{blocks:?}");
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
async fn a_summary_compaction_carries_the_open_work_block_over() {
    // The block comes from a probe that must not run under the session lock,
    // so the compaction carries the block the last probe recorded instead of
    // asking again: the rest of the turn still sees what is open.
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
    record_items(
        &session,
        &turn_context,
        vec![gate_item(
            "wf-own",
            Some(&session.thread_id.to_string()),
            None,
        )],
    )
    .await;
    assert_eq!(blocks(&session).await.len(), 1);

    let (window_number, window_ids) = session.advance_auto_compact_window().await;
    session
        .replace_compacted_history(
            vec![user_item("u-later", "Continue with the next step.")],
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

    let blocks = blocks(&session).await;
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(blocks[0].contains("wf-own"), "{blocks:?}");
}
