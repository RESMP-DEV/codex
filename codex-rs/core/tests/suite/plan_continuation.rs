//! Core continues a turn that would end while the stored plan has unfinished
//! steps. No hook takes part: the turn loop itself records one more instruction
//! and samples again.

use super::*;
use codex_features::Feature;
use core_test_support::responses;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_response_created;
use pretty_assertions::assert_eq;
use serde_json::Value;

const REMINDER: &str = "The turn is about to end while the plan still has";
const PLAN_OPEN: &str = r#"{"plan":[{"step":"Run the checks","status":"in_progress"},{"step":"Write the receipt","status":"pending"}]}"#;
const PLAN_DONE: &str = r#"{"plan":[{"step":"Run the checks","status":"completed"},{"step":"Write the receipt","status":"completed"}]}"#;

fn plan_response(id: &str, call_id: &str, arguments: &str) -> String {
    responses::sse(vec![
        ev_response_created(id),
        ev_function_call(call_id, "update_plan", arguments),
        ev_completed(id),
    ])
}

fn message_response(id: &str, text: &str) -> String {
    responses::sse(vec![
        ev_response_created(id),
        ev_assistant_message(id, text),
        ev_completed(id),
    ])
}

/// Runs one user turn against a scripted model and returns every request body
/// the model server received, in order.
async fn run_turn(model_responses: Vec<String>) -> Result<Vec<Value>> {
    run_turn_with_prompt(model_responses, "Finish the plan without waiting for me.").await
}

/// [`run_turn`] with the operator's own words as the turn input.
async fn run_turn_with_prompt(model_responses: Vec<String>, prompt: &str) -> Result<Vec<Value>> {
    let server = start_mock_server().await;
    let mock = responses::mount_sse_sequence(&server, model_responses).await;
    let fixture = test_codex()
        .with_config(|config| {
            config.update_plan_enabled = true;
            config
                .features
                .enable(Feature::RetainedOperatorContext)
                .expect("enable retained operator context");
        })
        .with_model("gpt-5.4")
        .build(&server)
        .await?;
    fixture
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(prompt)]))
        .await?;
    wait_for_event(&fixture.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    Ok(mock
        .requests()
        .iter()
        .map(ResponsesRequest::body_json)
        .collect())
}

fn reminders(body: &Value) -> usize {
    body.to_string().matches(REMINDER).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_ends_on_an_unfinished_plan_is_continued_until_it_completes() -> Result<()> {
    let requests = run_turn(vec![
        plan_response("r1", "plan-1", PLAN_OPEN),
        // The model ends the turn after announcing the remaining work.
        message_response("r2", "Next I will run the checks, then write the receipt."),
        // Continued: it now finishes both steps.
        plan_response("r3", "plan-2", PLAN_DONE),
        message_response("r4", "Both steps are done."),
    ])
    .await?;

    assert_eq!(requests.len(), 4, "the model must be sampled four times");
    assert_eq!(
        reminders(&requests[1]),
        0,
        "no reminder before the turn would end"
    );
    let continued = requests[2].to_string();
    assert!(continued.contains(REMINDER), "{continued}");
    assert!(continued.contains("Run the checks"), "{continued}");
    assert!(continued.contains("Write the receipt"), "{continued}");
    // The plan is complete: the next ending is final, with no second reminder.
    assert_eq!(reminders(&requests[3]), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_that_ends_on_a_finished_plan_is_not_continued() -> Result<()> {
    let requests = run_turn(vec![
        plan_response("r1", "plan-1", PLAN_DONE),
        message_response("r2", "Both steps are done."),
    ])
    .await?;

    assert_eq!(requests.len(), 2, "a finished plan ends the turn");
    assert_eq!(requests.iter().map(reminders).sum::<usize>(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_that_makes_no_progress_after_the_reminder_is_not_asked_again() -> Result<()> {
    let requests = run_turn(vec![
        plan_response("r1", "plan-1", PLAN_OPEN),
        message_response("r2", "I will now run the checks."),
        // No tool call since the reminder, and the same closing text.
        message_response("r3", "I will now run the checks."),
    ])
    .await?;

    assert_eq!(requests.len(), 3, "one reminder, then the turn ends");
    assert_eq!(reminders(&requests[2]), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_with_no_stored_plan_is_never_continued() -> Result<()> {
    let requests = run_turn(vec![message_response("r1", "Nothing more to do.")]).await?;

    assert_eq!(requests.len(), 1, "no plan, nothing to continue");
    assert_eq!(reminders(&requests[0]), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operator_question_with_no_work_in_the_turn_is_not_continued() -> Result<()> {
    let requests = run_turn_with_prompt(
        vec![
            plan_response("r1", "plan-1", PLAN_OPEN),
            message_response("r2", "Three steps remain, as listed above."),
        ],
        "Can you restate what is left before you continue?",
    )
    .await?;

    assert_eq!(
        requests.len(),
        2,
        "a question with no tool work ends the turn"
    );
    assert_eq!(requests.iter().map(reminders).sum::<usize>(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_reworded_as_blocked_on_an_operator_decision_is_not_continued_again() -> Result<()> {
    let blocked = r#"{"plan":[{"step":"[pending] Blocked on an operator decision: which database to use","status":"pending"}]}"#;
    let requests = run_turn(vec![
        plan_response("r1", "plan-1", PLAN_OPEN),
        message_response("r2", "I will run the checks next."),
        // Answered the reminder by renaming the step, with no tool call.
        plan_response("r3", "plan-2", blocked),
        message_response("r4", "The work is blocked on an operator decision."),
    ])
    .await?;

    assert_eq!(requests.len(), 4, "one reminder, then the turn ends");
    assert_eq!(reminders(&requests[2]), 1, "the first reminder was issued");
    assert_eq!(reminders(&requests[3]), 1, "no second reminder");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_in_the_turn_keeps_the_continuation_on_an_operator_question() -> Result<()> {
    let exec = responses::sse(vec![
        ev_response_created("r2"),
        ev_function_call(
            "exec-1",
            "exec_command",
            r#"{"cmd":"true","yield_time_ms":1000}"#,
        ),
        ev_completed("r2"),
    ]);
    let requests = run_turn_with_prompt(
        vec![
            plan_response("r1", "plan-1", PLAN_OPEN),
            exec,
            // The tool ran; the model then ends the turn without update_plan.
            message_response("r3", "The check ran; I will write the receipt next."),
            plan_response("r4", "plan-2", PLAN_DONE),
            message_response("r5", "Both steps are done."),
        ],
        "Did the checks pass, and what is left?",
    )
    .await?;

    assert_eq!(requests.len(), 5, "the tool call needs its own sample");
    assert_eq!(
        reminders(&requests[3]),
        1,
        "work in the turn keeps the continuation even on a question"
    );
    Ok(())
}
