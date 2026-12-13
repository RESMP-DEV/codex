//! Restates the thread's outstanding operator asks so the newest message cannot displace them.
//!
//! The anchor is rebuilt each turn from the thread's user messages, injected as
//! one bounded developer block, and a later turn replaces the earlier block
//! instead of adding a second one.

use super::ContextualUserFragment;
use super::contextual_user_message::is_contextual_user_fragment;
use crate::intent_store::IntentAsk;
use crate::intent_store::MAX_INTENT_ANCHOR_BYTES;
use crate::plan_store::PlanDocument;
use codex_history::ResponseItemEnvelope;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::input_text;

/// The reminder that closes every injected intent anchor block.
pub(crate) const INTENT_REMINDER: &str =
    "Do not drop earlier asks when addressing the latest message.";

/// Maximum byte size of one normalized operator ask.
const MAX_ASK_BYTES: usize = 240;

/// Number of most recent distinct asks kept beside the root ask.
const RECENT_ASK_LIMIT: usize = 3;

/// Minimum normalized length for text to count as an operator ask.
const MIN_ASK_CHARS: usize = 12;

/// Extracts the outstanding operator asks of one thread.
///
/// `stored` holds the asks already persisted for the thread, oldest first, so
/// the root ask survives a summary compaction that drops the message holding
/// it. The asks still present in `items` are appended after them. The result
/// keeps the first operator ask (thread root objective) plus the most recent
/// [`RECENT_ASK_LIMIT`] distinct asks. A later ask is dropped when every
/// significant token of a `Completed` plan step appears in it, so a completed
/// ask leaves the anchor while the root stays pinned. User messages whose
/// content is a contextual user fragment (earlier injected blocks) and
/// assistant messages are skipped, as are pure acknowledgments, short
/// conversational turns, and machine-written user messages (see
/// [`is_machine_originated`]).
pub(crate) fn extract_operator_asks(
    items: &[ResponseItemEnvelope],
    plan: Option<&PlanDocument>,
    stored: &[IntentAsk],
) -> Vec<IntentAsk> {
    let mut collected: Vec<String> = Vec::new();
    let mut total_bytes = 0_usize;
    for ask in stored {
        let ask = truncate_ask(&normalize_ask(&ask.text));
        if ask.is_empty()
            || collected.iter().any(|kept| kept.eq_ignore_ascii_case(&ask))
            || total_bytes.saturating_add(ask.len()) > MAX_INTENT_ANCHOR_BYTES
        {
            continue;
        }
        total_bytes += ask.len();
        collected.push(ask);
    }

    for envelope in items {
        let ResponseItem::Message { role, content, .. } = &envelope.item else {
            continue;
        };
        if role != "user" || content.iter().any(is_contextual_user_fragment) {
            continue;
        }

        for part in content {
            let ContentItem::InputText { text } = part else {
                continue;
            };
            if text.contains("<operator_intent_anchor>") {
                continue;
            }
            let ask = truncate_ask(&normalize_ask(text));
            if is_pure_acknowledgment(&ask)
                || is_machine_originated(&ask)
                || ask.chars().count() < MIN_ASK_CHARS
                || collected.iter().any(|kept| kept.eq_ignore_ascii_case(&ask))
                || (!collected.is_empty() && is_covered_by_completed_step(&ask, plan))
                || total_bytes.saturating_add(ask.len()) > MAX_INTENT_ANCHOR_BYTES
            {
                continue;
            }
            total_bytes += ask.len();
            collected.push(ask);
        }
    }
    // A plan step completed after an ask was stored retires that stored ask too.
    // The root stays pinned.
    if plan.is_some() {
        let mut kept: Vec<String> = Vec::with_capacity(collected.len());
        for (index, ask) in collected.iter().enumerate() {
            if index == 0 || !is_covered_by_completed_step(ask, plan) {
                kept.push(ask.clone());
            }
        }
        collected = kept;
    }

    let root = collected.first().cloned();
    let recent_start = collected.len().saturating_sub(RECENT_ASK_LIMIT);
    let recent = &collected[recent_start..];
    let window: Vec<String> = match root {
        Some(root) if recent.iter().any(|ask| ask == &root) => recent.to_vec(),
        Some(root) => std::iter::once(root)
            .chain(recent.iter().cloned())
            .collect(),
        None => Vec::new(),
    };

    window.into_iter().map(|text| IntentAsk { text }).collect()
}

fn normalize_ask(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_ask(text: &str) -> String {
    if text.len() <= MAX_ASK_BYTES {
        return text.to_string();
    }
    let mut end = MAX_ASK_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// Words that carry no ask on their own.
const ACKNOWLEDGMENT_WORDS: [&str; 24] = [
    "ok",
    "okay",
    "k",
    "thanks",
    "thank",
    "you",
    "thx",
    "got",
    "it",
    "gotcha",
    "sounds",
    "good",
    "sure",
    "will",
    "do",
    "on",
    "understood",
    "copy",
    "that",
    "roger",
    "continue",
    "go",
    "ahead",
    "please",
];

/// Messages made only of acknowledgment words carry no outstanding ask
/// (for example "ok", "Thanks!", "got it", "ok, continue").
fn is_pure_acknowledgment(text: &str) -> bool {
    let lowered = text.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    !words.is_empty() && words.iter().all(|word| ACKNOWLEDGMENT_WORDS.contains(word))
}

/// Whether a user-role message was written by a machine tool rather than the
/// operator. Tools on this machine queue nudges and reminders into the thread
/// as user messages that open with an all-caps label and a colon, for example
/// `PLAN WATCHDOG:`, `RECEIPT NUDGE:`, `WORK GATE:`, and `TASK LEDGER:`.
/// Dictated and typed operator messages do not open that way. Such a message
/// carries no ask of its own; repeating one inside the anchor would let a
/// nudge crowd out the operator's words.
fn is_machine_originated(text: &str) -> bool {
    let first_line = text.lines().next().unwrap_or("").trim_start();
    let Some((label, _rest)) = first_line.split_once(':') else {
        return false;
    };
    !label.is_empty()
        && label.len() <= 32
        && label.chars().all(|c| {
            c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, ' ' | '_' | '-' | '/')
        })
}

/// Tokens too generic to count as ask/step coverage evidence.
const COVER_STOPWORDS: [&str; 6] = ["the", "a", "an", "ask", "please", "done"];

fn significant_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|token| token.chars().count() >= 3)
        .filter(|token| !COVER_STOPWORDS.contains(&token.as_str()))
        .collect()
}

/// A completed step covers an ask only when every significant token of the
/// step appears in the ask. One shared word is not enough: dropping an open
/// ask from the anchor is the failure the anchor exists to prevent, so an
/// unclear match keeps the ask.
fn is_covered_by_completed_step(ask: &str, plan: Option<&PlanDocument>) -> bool {
    let Some(plan) = plan else {
        return false;
    };
    let ask_tokens = significant_tokens(ask);
    plan.steps
        .iter()
        .filter(|step| {
            matches!(
                step.status,
                codex_protocol::plan_tool::StepStatus::Completed
            )
        })
        .any(|step| {
            let step_tokens = significant_tokens(&step.step);
            !step_tokens.is_empty()
                && step_tokens.len() <= ask_tokens.len()
                && step_tokens.iter().all(|token| ask_tokens.contains(token))
        })
}

/// Whether any item in `items` is already an intent anchor block. A compaction
/// pass uses this to avoid adding a second anchor beside one it retained.
pub(crate) fn contains_intent_anchor(items: &[ResponseItemEnvelope]) -> bool {
    items.iter().any(|envelope| {
        let ResponseItem::Message { content, .. } = &envelope.item else {
            return false;
        };
        content.iter().any(|part| {
            matches!(
                part,
                ContentItem::InputText { text } if OperatorIntentAnchor::matches_text(text)
            )
        })
    })
}

/// The outstanding operator asks of one thread, rendered as a single model-visible block.
#[derive(Debug, Clone)]
pub(crate) struct OperatorIntentAnchor {
    thread_id: String,
    asks: Vec<IntentAsk>,
}

impl OperatorIntentAnchor {
    /// Classification used to find and replace earlier intent anchor blocks in history.
    pub(crate) const KIND: &str = "intent.operator_anchor";

    pub(crate) fn new(thread_id: impl Into<String>, asks: Vec<IntentAsk>) -> Self {
        Self {
            thread_id: thread_id.into(),
            asks,
        }
    }

    pub(crate) fn has_open_asks(&self) -> bool {
        !self.asks.is_empty()
    }

    /// Renders the model-visible text of the block.
    pub(crate) fn render_text(&self) -> String {
        let mut text = format!("Outstanding operator asks for thread {}:\n", self.thread_id);
        for (index, ask) in self.asks.iter().enumerate() {
            if index == 0 {
                text.push_str(&format!("1. [root] {}\n", ask.text));
            } else {
                text.push_str(&format!("{}. {}\n", index + 1, ask.text));
            }
        }
        text.push_str(INTENT_REMINDER);
        text.push('\n');
        text
    }
}

impl ContextualUserFragment for OperatorIntentAnchor {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind(Self::KIND.to_owned())
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<operator_intent_anchor>", "</operator_intent_anchor>")
    }

    fn body(&self) -> ContentItem {
        input_text(self.render_text())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::plan_tool::PlanItemArg;
    use codex_protocol::plan_tool::StepStatus;
    use pretty_assertions::assert_eq;

    fn user_message(id: Option<&str>, text: &str) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::Message {
            id: id.map(|s| codex_protocol::ResponseItemId::from_server(s.to_string())),
            role: "user".to_string(),
            content: vec![input_text(text)],
            encrypted_content: None,
            status: None,
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        })
    }

    fn plan(steps: Vec<(&str, StepStatus)>) -> PlanDocument {
        PlanDocument {
            explanation: None,
            steps: steps
                .into_iter()
                .map(|(step, status)| PlanItemArg {
                    step: step.to_string(),
                    status,
                })
                .collect(),
            updated_at: "2026-12-13T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn extracts_user_messages_and_skips_fragments_and_assistant_text() {
        let items = vec![
            user_message(Some("u-1"), "Fix the build error in core."),
            user_message(
                Some("u-frag"),
                "<operator_intent_anchor>Fix the build error in core.</operator_intent_anchor>",
            ),
            ResponseItemEnvelope::new(ResponseItem::Message {
                id: Some(codex_protocol::ResponseItemId::from_server(
                    "a-1".to_string(),
                )),
                role: "assistant".to_string(),
                content: vec![input_text("Fix the assistant ask.")],
                encrypted_content: None,
                status: None,
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }),
            user_message(Some("u-2"), "Verify the failing unit test."),
        ];

        let extracted = extract_operator_asks(&items, None, &[]);
        let texts: Vec<&str> = extracted.iter().map(|ask| ask.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "Fix the build error in core.",
                "Verify the failing unit test."
            ]
        );
    }

    #[test]
    fn keeps_root_and_the_most_recent_distinct_asks() {
        let mut items = vec![user_message(Some("u-0"), "Ship the release to production.")];
        for i in 0..6 {
            items.push(user_message(
                Some(&format!("u-{i}")),
                &format!("Handle follow-up task number {i} now."),
            ));
        }

        let extracted = extract_operator_asks(&items, None, &[]);
        let texts: Vec<&str> = extracted.iter().map(|ask| ask.text.as_str()).collect();
        assert_eq!(texts.len(), 4, "{texts:?}");
        assert_eq!(texts[0], "Ship the release to production.");
        assert_eq!(
            texts[1..],
            [
                "Handle follow-up task number 3 now.",
                "Handle follow-up task number 4 now.",
                "Handle follow-up task number 5 now.",
            ]
        );
    }

    #[test]
    fn truncates_each_ask_and_enforces_the_total_byte_cap() {
        let long_ask = format!("Summarize the long report {}", "word ".repeat(80));
        let mut items = vec![user_message(Some("u-1"), &long_ask)];
        for i in 0..40 {
            items.push(user_message(
                Some(&format!("u-{i}")),
                &format!("Check unique item {i} with padding {}", "x".repeat(200)),
            ));
        }

        let extracted = extract_operator_asks(&items, None, &[]);
        assert!(
            extracted
                .iter()
                .all(|ask| ask.text.len() <= MAX_ASK_BYTES + 3),
            "{extracted:?}"
        );
        let total_bytes: usize = extracted.iter().map(|ask| ask.text.len()).sum();
        assert!(total_bytes <= MAX_INTENT_ANCHOR_BYTES, "{total_bytes}");
    }

    #[test]
    fn drops_asks_covered_by_completed_steps_but_keeps_the_first_prompt() {
        let items = vec![
            user_message(Some("u-1"), "Fix the build error in core."),
            user_message(Some("u-2"), "Deploy the service to staging."),
            user_message(Some("u-3"), "Write the rollout notes."),
        ];
        let plan_document = plan(vec![
            ("Deploy the service to staging", StepStatus::Completed),
            ("Write the rollout notes", StepStatus::Pending),
        ]);

        let extracted = extract_operator_asks(&items, Some(&plan_document), &[]);
        let texts: Vec<&str> = extracted.iter().map(|ask| ask.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["Fix the build error in core.", "Write the rollout notes."]
        );
    }

    #[test]
    fn deduplicates_repeated_messages() {
        let items = vec![
            user_message(Some("u-1"), "Fix the build error in core."),
            user_message(Some("u-2"), "Fix the build error in core."),
        ];
        let extracted = extract_operator_asks(&items, None, &[]);
        assert_eq!(extracted.len(), 1);
    }

    #[test]
    fn excludes_pure_acknowledgments_and_short_turns() {
        let items = vec![
            user_message(Some("u-1"), "Fix the build error in core."),
            user_message(Some("u-2"), "Thanks!"),
            user_message(Some("u-3"), "got it"),
            user_message(Some("u-4"), "ok, continue"),
        ];
        let extracted = extract_operator_asks(&items, None, &[]);
        assert_eq!(extracted.len(), 1, "{extracted:?}");
    }

    #[test]
    fn keeps_the_stored_root_ask_when_history_no_longer_holds_it() {
        let stored = vec![
            IntentAsk {
                text: "Ship the release to production.".to_string(),
            },
            IntentAsk {
                text: "Write the rollout notes.".to_string(),
            },
        ];
        let items = vec![user_message(
            Some("u-9"),
            "Verify the install on the compute host.",
        )];

        let extracted = extract_operator_asks(&items, None, &stored);
        let texts: Vec<&str> = extracted.iter().map(|ask| ask.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "Ship the release to production.",
                "Write the rollout notes.",
                "Verify the install on the compute host.",
            ]
        );
    }

    #[test]
    fn a_stored_ask_retires_when_its_plan_step_completes_but_the_root_stays() {
        let stored = vec![
            IntentAsk {
                text: "Ship the release to production.".to_string(),
            },
            IntentAsk {
                text: "Deploy the service to staging.".to_string(),
            },
        ];
        let plan_document = plan(vec![(
            "Deploy the service to staging",
            StepStatus::Completed,
        )]);

        let texts: Vec<String> = extract_operator_asks(&[], Some(&plan_document), &stored)
            .into_iter()
            .map(|ask| ask.text)
            .collect();
        assert_eq!(texts, vec!["Ship the release to production."]);
    }

    #[test]
    fn one_shared_word_with_a_completed_step_does_not_retire_an_ask() {
        let items = vec![
            user_message(Some("u-1"), "Fix the build error in core."),
            user_message(Some("u-2"), "Check the build cache on the compute host."),
        ];
        let plan_document = plan(vec![("Fix the build error in core", StepStatus::Completed)]);

        let texts: Vec<String> = extract_operator_asks(&items, Some(&plan_document), &[])
            .into_iter()
            .map(|ask| ask.text)
            .collect();
        assert_eq!(
            texts,
            vec![
                "Fix the build error in core.",
                "Check the build cache on the compute host.",
            ]
        );
    }

    #[test]
    fn skips_machine_written_user_messages() {
        let items = vec![
            user_message(Some("u-1"), "Fix the build error in core."),
            user_message(
                Some("u-2"),
                "PLAN WATCHDOG: this session ended its turn with unfinished plan steps.",
            ),
            user_message(
                Some("u-3"),
                "RECEIPT NUDGE: this session changed paths that still have no receipt:",
            ),
            user_message(
                Some("u-4"),
                "  TASK LEDGER: continue with the first pending step now.",
            ),
            user_message(
                Some("u-5"),
                "<turn_aborted>The user interrupted the turn.</turn_aborted>",
            ),
        ];
        let extracted = extract_operator_asks(&items, None, &[]);
        assert_eq!(extracted.len(), 1, "{extracted:?}");
        assert_eq!(extracted[0].text, "Fix the build error in core.");
    }

    #[test]
    fn operator_text_with_a_colon_is_still_an_ask() {
        let items = vec![
            user_message(
                Some("u-1"),
                "Next: remove every hook and then continue with the plan.",
            ),
            user_message(
                Some("u-2"),
                "Use SSH config: keep the ZeroTier aliases first in the file.",
            ),
        ];
        let extracted = extract_operator_asks(&items, None, &[]);
        assert_eq!(extracted.len(), 2, "{extracted:?}");
    }

    #[test]
    fn detects_whether_history_already_carries_an_anchor() {
        assert!(!contains_intent_anchor(&[]));
        let plain = user_message(Some("u-1"), "Fix the build error in core.");
        assert!(!contains_intent_anchor(std::slice::from_ref(&plain)));
        let anchor =
            ResponseItemEnvelope::new(ContextualUserFragment::into(OperatorIntentAnchor::new(
                "thread-1",
                vec![IntentAsk {
                    text: "Fix the build error in core.".to_string(),
                }],
            )));
        assert!(contains_intent_anchor(std::slice::from_ref(&anchor)));
    }

    #[test]
    fn renders_root_tag_and_reminder() {
        let anchor = OperatorIntentAnchor::new(
            "thread-1",
            vec![
                IntentAsk {
                    text: "Fix the failing unit test".to_string(),
                },
                IntentAsk {
                    text: "Verify the rollout".to_string(),
                },
            ],
        );
        let text = anchor.render_text();
        assert!(
            text.contains("1. [root] Fix the failing unit test"),
            "{text}"
        );
        assert!(text.contains("2. Verify the rollout"), "{text}");
        assert!(text.contains(INTENT_REMINDER), "{text}");
        assert!(anchor.has_open_asks());
    }

    #[test]
    fn marks_its_own_text() {
        assert!(OperatorIntentAnchor::matches_text(
            "<operator_intent_anchor>Outstanding operator asks</operator_intent_anchor>"
        ));
        assert!(!OperatorIntentAnchor::matches_text(
            "Outstanding operator asks"
        ));
    }
}
