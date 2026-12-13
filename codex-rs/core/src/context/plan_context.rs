//! Restates the stored plan for the model so the newest message cannot displace it.
//!
//! The plan lives in `codex_home/plans/<thread_id>.json` (see `crate::plan_store`).
//! Every turn injects exactly one block with the stored content; a later turn
//! replaces the earlier block instead of adding a second one.

use super::ContextualUserFragment;
use crate::plan_store::PlanDocument;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::input_text;
use codex_protocol::plan_tool::PlanItemArg;

/// The reminder that closes every injected plan block.
pub(crate) const PLAN_REMINDER: &str =
    "before ending the turn, call update_plan; a step is not done until its evidence ran.";

/// The current plan of one thread, rendered as a single model-visible block.
#[derive(Debug, Clone)]
pub(crate) struct PlanContext {
    thread_id: String,
    updated_at: String,
    explanation: Option<String>,
    steps: Vec<PlanItemArg>,
}

impl PlanContext {
    /// Classification used to find and replace earlier plan blocks in history.
    pub(crate) const KIND: &str = "plan.context";

    pub(crate) fn new(thread_id: impl Into<String>, document: &PlanDocument) -> Self {
        Self {
            thread_id: thread_id.into(),
            updated_at: document.updated_at.clone(),
            explanation: document.explanation.clone(),
            steps: document.steps.clone(),
        }
    }

    /// Renders the model-visible text of the block.
    pub(crate) fn render_text(&self) -> String {
        let mut text = format!(
            "Current plan for thread {} (updated_at {}):\n",
            self.thread_id, self.updated_at
        );
        if let Some(explanation) = self.explanation.as_deref() {
            text.push_str(explanation);
            text.push('\n');
        }
        for (index, step) in self.steps.iter().enumerate() {
            text.push_str(&format!(
                "{}. [{}] {}\n",
                index + 1,
                step_status_label(&step.status),
                step.step
            ));
        }
        text.push_str(PLAN_REMINDER);
        text.push('\n');
        text
    }
}

impl ContextualUserFragment for PlanContext {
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
        ("<codex_plan_context>", "</codex_plan_context>")
    }

    fn body(&self) -> ContentItem {
        input_text(self.render_text())
    }
}

fn step_status_label(status: &codex_protocol::plan_tool::StepStatus) -> &'static str {
    use codex_protocol::plan_tool::StepStatus;
    match status {
        StepStatus::Pending => "pending",
        StepStatus::InProgress => "in_progress",
        StepStatus::Completed => "completed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::plan_tool::StepStatus;

    fn document() -> PlanDocument {
        PlanDocument {
            explanation: Some("Ship the plan context".to_string()),
            steps: vec![
                PlanItemArg {
                    step: "Write tests".to_string(),
                    status: StepStatus::Completed,
                },
                PlanItemArg {
                    step: "Inject the plan".to_string(),
                    status: StepStatus::InProgress,
                },
            ],
            updated_at: "2026-12-13T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn renders_thread_id_update_time_steps_and_reminder() {
        let context = PlanContext::new("thread-1", &document());
        let text = context.render_text();
        assert!(text.contains("thread-1"), "{text}");
        assert!(text.contains("2026-12-13T00:00:00Z"), "{text}");
        assert!(text.contains("[completed] Write tests"), "{text}");
        assert!(text.contains("[in_progress] Inject the plan"), "{text}");
        assert!(text.contains(PLAN_REMINDER), "{text}");
    }

    #[test]
    fn marks_its_own_text() {
        assert!(PlanContext::matches_text(
            "<codex_plan_context>Current plan</codex_plan_context>"
        ));
        assert!(!PlanContext::matches_text("Current plan"));
    }
}
