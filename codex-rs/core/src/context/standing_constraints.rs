use super::ContextualUserFragment;
use codex_history::ResponseItemEnvelope;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ContentItemMetadata;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::input_text;

use super::contextual_user_message::is_contextual_user_fragment;

/// Bounds the extracted standing-constraint block so a long conversation cannot
/// turn the outside-of-compaction section into an unbounded context.
const MAX_EXTRACTED_CONSTRAINT_BYTES: usize = 4_096;

/// Conservative constraint markers. This is intentionally narrower than the
/// literature: false negatives keep the block cheap, false positives put
/// ordinary task prose into every post-compaction turn.
const CONSTRAINT_MARKERS: [&str; 8] = [
    "never ",
    "do not ",
    "don't ",
    "avoid ",
    "must ",
    "make sure ",
    "ensure ",
    "always ",
];

/// Extract conservative, user-issued standing constraints from retained
/// history. This runs only after a compaction checkpoint exists, so ordinary
/// turns do not pay for a duplicate block.
pub(crate) fn extract_from_history(items: &[ResponseItemEnvelope]) -> Vec<String> {
    let mut constraints: Vec<(String, String)> = Vec::new();
    let mut total_bytes = 0_usize;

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
            for line in text.lines() {
                let candidate = normalize_constraint(line);
                if candidate.is_empty() || candidate.len() > 240 {
                    continue;
                }
                let lowercase = candidate.to_lowercase();
                if !CONSTRAINT_MARKERS
                    .iter()
                    .any(|marker| lowercase.contains(marker))
                {
                    continue;
                }
                if constraints
                    .iter()
                    .any(|(key, _)| key.eq_ignore_ascii_case(&lowercase))
                {
                    continue;
                }
                let bytes = candidate.len();
                if total_bytes.saturating_add(bytes + 2) > MAX_EXTRACTED_CONSTRAINT_BYTES {
                    continue;
                }
                total_bytes += bytes + 2;
                constraints.push((lowercase, candidate));
            }
        }
    }

    constraints
        .into_iter()
        .map(|(_, constraint)| constraint)
        .collect()
}

fn normalize_constraint(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingConstraints {
    constraints: String,
}

impl StandingConstraints {
    pub fn new(constraints: impl Into<String>) -> Self {
        Self {
            constraints: constraints.into(),
        }
    }
}

impl ContextualUserFragment for StandingConstraints {
    fn content_metadata(&self) -> ContentItemMetadata {
        ContentItemMetadata::developer_instructions(/*from_additional_requirements*/ false)
    }

    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("generic.standing_constraints".to_string())
    }

    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<standing_constraints>", "</standing_constraints>")
    }

    fn body(&self) -> ContentItem {
        input_text(self.constraints.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::models::ContentItemProvenance;

    fn user_message(text: &str) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(ResponseItem::Message {
            id: None,
            role: "user".to_string(),
            content: vec![input_text(text)],
            encrypted_content: None,
            status: None,
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        })
    }

    #[test]
    fn renders_standing_constraints_with_developer_markers() {
        let fragment = StandingConstraints::new("Never delete data.");
        let rendered = fragment.render();

        assert!(matches!(
            &rendered,
            ContentItem::InputText { text }
                if text == "<standing_constraints>Never delete data.</standing_constraints>"
        ));
        assert!(StandingConstraints::matches_text(
            "<standing_constraints>Never delete data.</standing_constraints>"
        ));
        let rendered_fragment = fragment.render_fragment();
        assert_eq!(rendered_fragment.role(), "developer");
        assert_eq!(
            rendered_fragment.annotated_content().kind().as_str(),
            "generic.standing_constraints"
        );
        let (_, _, metadata) = rendered_fragment.annotated_content().clone().into_parts();
        assert_eq!(
            metadata.provenance,
            ContentItemProvenance::DeveloperInstructions {
                from_additional_requirements: false,
            }
        );
    }

    #[test]
    fn extracts_conservative_constraints_and_skips_harness_fragments() {
        let items = vec![
            user_message("Never delete user data."),
            user_message("Please run the tests when convenient."),
            user_message("Make sure the branch stays green."),
            user_message("<standing_constraints>Never delete user data.</standing_constraints>"),
            ResponseItemEnvelope::new(ResponseItem::Message {
                id: None,
                role: "assistant".to_string(),
                content: vec![input_text("Never delete user data.")],
                encrypted_content: None,
                status: None,
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }),
        ];

        assert_eq!(
            extract_from_history(&items),
            vec![
                "Never delete user data.".to_string(),
                "Make sure the branch stays green.".to_string(),
            ]
        );
    }
}
