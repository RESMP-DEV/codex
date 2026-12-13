//! Lists the open `work-gate` items that belong to this thread, and the ones
//! other sessions left open in the same directory, so neither disappears from
//! the model's view between turns.
//!
//! The plan block already restates every stored plan step with its status, so
//! this block does not repeat them: one authority per concern. Each item is
//! shown under the thread that raised it. A directory-wide list cannot tell
//! the two apart, which is how a session ends up either ignoring its own open
//! items or closing another session's.

use super::ContextualUserFragment;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::input_text;
use serde::Deserialize;

/// The reminder that closes every injected open-work block.
pub(crate) const OPEN_WORK_REMINDER: &str = "Continue the first open item raised by this thread now instead of stopping. Leave the other sessions' items to their owners.";

/// Most items listed per group; the rest are counted, not dropped silently.
pub(crate) const MAX_ITEMS_PER_GROUP: usize = 10;

/// Longest `surface` (the file or service to act on) shown per item.
pub(crate) const MAX_SURFACE_CHARS: usize = 160;

/// Longest `reason` shown per item.
pub(crate) const MAX_REASON_CHARS: usize = 220;

/// One item from `work-gate list --json`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct WorkGateItem {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) kind: Option<String>,
    /// The file, service, or path the item is about.
    #[serde(default)]
    pub(crate) surface: Option<String>,
    #[serde(default)]
    pub(crate) reason: Option<String>,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    /// The thread that raised the item, as a thread id string.
    #[serde(default)]
    pub(crate) session: Option<String>,
}

/// The open work-gate items of one thread, rendered as a single model-visible block.
#[derive(Debug, Clone)]
pub(crate) struct OpenWorkView {
    thread_id: String,
    /// Items this thread raised and has not closed.
    own_items: Vec<WorkGateItem>,
    /// Items still open in the session directory that belong to other threads.
    other_items: Vec<WorkGateItem>,
}

impl OpenWorkView {
    /// Classification used to find and replace earlier open-work blocks in history.
    pub(crate) const KIND: &str = "work.open_view";

    /// Splits `items` into the open ones this thread raised and the open ones
    /// of other threads in `session_cwd`.
    ///
    /// An item is scoped by the thread recorded in `session`, falling back to
    /// its directory when no thread is recorded. An item of another thread
    /// whose directory is unknown is left out: it is neither this thread's to
    /// act on nor known to be in view.
    pub(crate) fn split(
        items: Vec<WorkGateItem>,
        thread_id: &str,
        session_cwd: &std::path::Path,
    ) -> (Vec<WorkGateItem>, Vec<WorkGateItem>) {
        let mut own = Vec::new();
        let mut other = Vec::new();
        for item in items {
            if item.status.as_deref().unwrap_or("open") != "open" {
                continue;
            }
            match item.session.as_deref() {
                Some(session) if !session.is_empty() => {
                    if session == thread_id {
                        own.push(item);
                    } else if in_directory(item.cwd.as_deref(), session_cwd) {
                        other.push(item);
                    }
                }
                _ => {
                    if in_directory(item.cwd.as_deref(), session_cwd) {
                        other.push(item);
                    }
                }
            }
        }
        (own, other)
    }

    pub(crate) fn new(
        thread_id: impl Into<String>,
        own_items: Vec<WorkGateItem>,
        other_items: Vec<WorkGateItem>,
    ) -> Self {
        Self {
            thread_id: thread_id.into(),
            own_items,
            other_items,
        }
    }

    /// Whether nothing remains to render; the caller emits no block then.
    pub(crate) fn is_empty(&self) -> bool {
        self.own_items.is_empty() && self.other_items.is_empty()
    }

    /// Renders the model-visible text of the block.
    pub(crate) fn render_text(&self) -> String {
        let mut text = format!("Open work-gate items for thread {}:\n", self.thread_id);
        if !self.own_items.is_empty() {
            text.push_str(
                "Raised by this thread and still open (finish each, or waive it with a reason):\n",
            );
            render_group(&mut text, &self.own_items);
        }
        if !self.other_items.is_empty() {
            text.push_str(
                "Open in this directory from other sessions (not this thread's to close or reassign; \
                 do not work around them):\n",
            );
            render_group(&mut text, &self.other_items);
        }
        text.push_str(OPEN_WORK_REMINDER);
        text.push('\n');
        text
    }
}

fn in_directory(item_cwd: Option<&str>, session_cwd: &std::path::Path) -> bool {
    let Some(item_cwd) = item_cwd.filter(|cwd| !cwd.is_empty()) else {
        return false;
    };
    let item_path = std::path::Path::new(item_cwd);
    match (
        std::fs::canonicalize(item_path),
        std::fs::canonicalize(session_cwd),
    ) {
        (Ok(item), Ok(session)) => item == session,
        _ => item_path == session_cwd,
    }
}

fn render_group(text: &mut String, items: &[WorkGateItem]) {
    for item in items.iter().take(MAX_ITEMS_PER_GROUP) {
        let kind = item.kind.as_deref().unwrap_or("item");
        text.push_str(&format!(
            "- {} ({}) {} -- {}\n",
            item.id,
            kind,
            clip(
                item.surface.as_deref().unwrap_or("(no surface)"),
                MAX_SURFACE_CHARS
            ),
            clip(item.reason.as_deref().unwrap_or(""), MAX_REASON_CHARS)
        ));
    }
    let hidden = items.len().saturating_sub(MAX_ITEMS_PER_GROUP);
    if hidden > 0 {
        text.push_str(&format!(
            "- and {hidden} more in this group (run: work-gate list --json)\n"
        ));
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push_str("...");
    }
    out.replace(['\n', '\r'], " ")
}

impl ContextualUserFragment for OpenWorkView {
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
        ("<codex_open_work>", "</codex_open_work>")
    }

    fn body(&self) -> ContentItem {
        input_text(self.render_text())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn item(id: &str, session: Option<&str>, cwd: Option<&str>) -> WorkGateItem {
        WorkGateItem {
            id: id.to_string(),
            kind: Some("fix".to_string()),
            surface: Some("/srv/app/lib/render.sh".to_string()),
            reason: Some("build died mid-flight".to_string()),
            status: Some("open".to_string()),
            cwd: cwd.map(str::to_string),
            session: session.map(str::to_string),
        }
    }

    #[test]
    fn splits_items_by_the_thread_that_raised_them() {
        let here = std::env::temp_dir();
        let here_text = here.to_string_lossy().to_string();
        let items = vec![
            item("own", Some("thread-1"), Some("/somewhere/else/entirely")),
            item("other-here", Some("thread-2"), Some(&here_text)),
            item("legacy-here", None, Some(&here_text)),
            item(
                "other-elsewhere",
                Some("thread-2"),
                Some("/definitely/not/here"),
            ),
            item("other-unknown-dir", Some("thread-2"), None),
            item("closed", Some("thread-1"), Some(&here_text)),
            item("no-status", Some("thread-1"), Some(&here_text)),
        ]
        .into_iter()
        .map(|mut item| {
            if item.id == "closed" {
                item.status = Some("fixed".to_string());
            }
            if item.id == "no-status" {
                item.status = None;
            }
            item
        })
        .collect();

        let (own, other) = OpenWorkView::split(items, "thread-1", &here);

        fn ids(items: &[WorkGateItem]) -> Vec<&str> {
            items.iter().map(|item| item.id.as_str()).collect()
        }
        assert_eq!(ids(&own), vec!["own", "no-status"]);
        assert_eq!(ids(&other), vec!["other-here", "legacy-here"]);
    }

    #[test]
    fn renders_each_group_under_its_owner_with_surface_and_reason() {
        let view = OpenWorkView::new("thread-1", vec![item("wf-own", None, None)], vec![]);
        let text = view.render_text();
        assert!(
            text.contains("Raised by this thread and still open"),
            "{text}"
        );
        assert!(
            text.contains("- wf-own (fix) /srv/app/lib/render.sh -- build died mid-flight"),
            "{text}"
        );
        assert!(!text.contains("from other sessions ("), "{text}");
        assert!(text.contains(OPEN_WORK_REMINDER), "{text}");

        let view = OpenWorkView::new("thread-1", vec![], vec![item("wf-other", None, None)]);
        let text = view.render_text();
        assert!(text.contains("not this thread's to close"), "{text}");
        assert!(text.contains("- wf-other (fix)"), "{text}");
        assert!(text.contains("from other sessions ("), "{text}");
        assert!(!text.contains("Raised by this thread"), "{text}");
    }

    #[test]
    fn bounds_the_block_and_counts_what_it_hides() {
        let items: Vec<WorkGateItem> = (0..(MAX_ITEMS_PER_GROUP + 3))
            .map(|index| item(&format!("wf-{index}"), None, None))
            .collect();
        let text = OpenWorkView::new("thread-1", items, vec![]).render_text();
        assert_eq!(text.matches("(fix)").count(), MAX_ITEMS_PER_GROUP, "{text}");
        assert!(text.contains("and 3 more in this group"), "{text}");

        let mut long = item("wf-long", None, None);
        long.reason = Some("r".repeat(MAX_REASON_CHARS + 50));
        let text = OpenWorkView::new("thread-1", vec![long], vec![]).render_text();
        let clipped = format!("{}...", "r".repeat(MAX_REASON_CHARS));
        assert!(text.contains(&clipped), "{text}");
        assert!(!text.contains(&"r".repeat(MAX_REASON_CHARS + 1)), "{text}");

        // A newline inside a reason becomes a space: one item stays one line.
        let mut wrapped = item("wf-wrapped", None, None);
        wrapped.reason = Some("first line\nsecond line".to_string());
        let text = OpenWorkView::new("thread-1", vec![wrapped], vec![]).render_text();
        assert!(text.contains("first line second line"), "{text}");
        assert_eq!(text.matches("wf-wrapped").count(), 1);
        assert_eq!(
            text.matches("- and ").count(),
            0,
            "a single item hides nothing: {text}"
        );
    }

    #[test]
    fn an_empty_view_reports_itself_empty_for_omission() {
        assert!(OpenWorkView::new("thread-1", Vec::new(), Vec::new()).is_empty());
        assert!(!OpenWorkView::new("thread-1", vec![], vec![item("wf-1", None, None)]).is_empty());
    }

    #[test]
    fn parses_the_list_the_tool_prints_and_marks_its_own_text() {
        // Field names and value shapes match `work-gate list --json` on this machine.
        let items: Vec<WorkGateItem> = serde_json::from_str(
            r#"[{"id":"wf-1","kind":"fix","surface":"/Users/x/toolbelt","reason":"sprawl","signature":"s","evidence":null,"status":"open","created_at":"2026-12-13T00:00:00+00:00","updated_at":"2026-12-13T00:00:00+00:00","cwd":"/Users/kearm","session":"01a26e70-0686-7381-b3d3-3b13bc73a628","claimed_by":null,"claimed_cwd":null,"claimed_session":null,"fixed_evidence":null,"run_ids":[],"scope":null,"waive_reason":null}]"#,
        )
        .expect("parse gate items");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].surface.as_deref(), Some("/Users/x/toolbelt"));
        assert_eq!(
            items[0].session.as_deref(),
            Some("01a26e70-0686-7381-b3d3-3b13bc73a628")
        );
        assert!(OpenWorkView::matches_text(
            "<codex_open_work>Open work</codex_open_work>"
        ));
        assert!(!OpenWorkView::matches_text("Open work"));
    }
}
