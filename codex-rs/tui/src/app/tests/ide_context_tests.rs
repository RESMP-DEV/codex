//! App-level coverage for the `/ide` route and its on/off choice across widget replacement.

use super::*;
use crate::app::session_lifecycle::ThreadAttachPresentation;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use pretty_assertions::assert_eq;

fn started(model: &str) -> AppServerStartedThread {
    let mut session = test_thread_session(ThreadId::new(), test_path_buf("/tmp/project"));
    session.model = model.into();
    AppServerStartedThread {
        session,
        turns: Vec::new(),
        blocks_direct_input: false,
        task_tools_available: false,
    }
}

fn submit_local_command(app: &mut App, command: &str) {
    app.chat_widget.apply_external_edit(command.to_owned());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    // Closing the slash popup can require one Enter before submitting.
    for _ in 0..2 {
        app.chat_widget
            .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        if app.chat_widget.composer_text_with_pending().is_empty() {
            break;
        }
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), "");
}

#[tokio::test]
async fn explicit_ide_route_survives_replacement_and_off_choice_survives_another() -> Result<()> {
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    // The route is resolved once at startup and stored on the app; replacement widgets must use
    // it instead of reading the ambient environment again.
    app.ide_context_endpoint = crate::ide_context::IdeContextEndpoint::Explicit(
        std::path::PathBuf::from("/nonexistent/ide.sock"),
    );

    app.replace_chat_widget_with_app_server_thread(
        &mut tui,
        started("gpt-5.5"),
        ThreadAttachPresentation::Fresh,
        /*initial_user_message*/ None,
    )
    .await?;
    assert!(
        app.chat_widget.ide_context_enabled(),
        "replacement widget must follow the app-resolved explicit route"
    );

    submit_local_command(&mut app, "/ide off");
    assert!(
        !app.chat_widget.ide_context_enabled(),
        "/ide off must disable IDE context"
    );

    app.replace_chat_widget_with_app_server_thread(
        &mut tui,
        started("gpt-5.5"),
        ThreadAttachPresentation::Fresh,
        /*initial_user_message*/ None,
    )
    .await?;
    assert!(
        !app.chat_widget.ide_context_enabled(),
        "/ide off must survive widget replacement"
    );
    Ok(())
}
