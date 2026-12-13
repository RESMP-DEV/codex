//! Injects the thread's open work-gate items into the model's context at the
//! start of every turn.
//!
//! The items come from `work-gate list --json`. The probe is bounded and a
//! turn never blocks on it: any failure becomes an empty list. The failure is
//! kept as a typed result until that point, so it reaches the log with its
//! cause and a test can tell "nothing is open" from "the output changed shape".
//! The earlier block is removed first so the context holds exactly one.

use std::path::PathBuf;
use std::time::Duration;

use super::session::Session;
use super::turn_context::TurnContext;
use crate::context::ContextualUserFragment;
use crate::context::OpenWorkView;
use crate::context::WorkGateItem;
use codex_protocol::openai_models::ModelInfo;

/// How long the `work-gate` probe may run before it is abandoned.
pub(super) const WORK_GATE_TIMEOUT: Duration = Duration::from_millis(750);

/// Where the toolbelt installs `work-gate`, used when the daemon's `PATH`
/// does not carry `~/.local/bin`.
pub(super) const WORK_GATE_FALLBACK: &str = ".local/bin/work-gate";

/// Why the open-work probe produced no list.
#[derive(Debug)]
pub(super) enum WorkGateProbeError {
    /// The program could not be started.
    NotStarted(std::io::Error),
    /// It did not finish within [`WORK_GATE_TIMEOUT`].
    TimedOut,
    /// It exited without success.
    ExitFailed { status: String, stderr: String },
    /// It succeeded but stdout is not the list the view expects.
    UnexpectedOutput {
        error: serde_json::Error,
        head: String,
    },
}

impl std::fmt::Display for WorkGateProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotStarted(err) => write!(f, "work-gate could not start: {err}"),
            Self::TimedOut => write!(
                f,
                "work-gate list did not finish within {} ms",
                WORK_GATE_TIMEOUT.as_millis()
            ),
            Self::ExitFailed { status, stderr } => {
                write!(f, "work-gate list exited {status}: {stderr}")
            }
            Self::UnexpectedOutput { error, head } => {
                write!(
                    f,
                    "work-gate list printed an unexpected shape ({error}): {head}"
                )
            }
        }
    }
}

impl Session {
    /// Records the thread's open work-gate items as one model-visible block.
    pub(super) async fn record_open_work_view(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
    ) {
        let items = match work_gate_program() {
            Some(program) => {
                let mut command = tokio::process::Command::new(program);
                command.args(["list", "--json"]).kill_on_drop(true);
                match run_work_gate(&mut command).await {
                    Ok(items) => items,
                    Err(err) => {
                        tracing::debug!(error = %err, "treating the work-gate list as empty");
                        Vec::new()
                    }
                }
            }
            None => {
                tracing::debug!("work-gate is not installed; treating its list as empty");
                Vec::new()
            }
        };
        self.record_open_work_items(turn_context, model_info, items)
            .await;
    }

    /// Replaces the earlier open-work block with one built from `items`.
    ///
    /// When no item is open the earlier block is removed and nothing is
    /// recorded, so a closed ledger leaves no stale block behind.
    pub(super) async fn record_open_work_items(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
        items: Vec<WorkGateItem>,
    ) {
        // The ledger records the directory a command ran in, which is the
        // session's configured directory.
        let session_cwd = self.get_config().await.cwd.clone();
        let (own, other) = OpenWorkView::split(items, &self.thread_id.to_string(), &session_cwd);
        {
            let mut state = self.state.lock().await;
            state.history.remove_content_kind(OpenWorkView::KIND);
        }
        let view = OpenWorkView::new(self.thread_id.to_string(), own, other);
        if view.is_empty() {
            return;
        }
        let item = ContextualUserFragment::into(view);
        self.record_conversation_items(turn_context, model_info, std::slice::from_ref(&item))
            .await;
    }
}

/// The `work-gate` executable: the first one on `PATH`, else the toolbelt's
/// install location under the home directory.
pub(super) fn work_gate_program() -> Option<PathBuf> {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("work-gate");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let home = std::env::var_os("HOME")?;
    let fallback = PathBuf::from(home).join(WORK_GATE_FALLBACK);
    fallback.is_file().then_some(fallback)
}

/// Runs `work-gate list --json` with a bounded timeout and parses its stdout.
pub(super) async fn run_work_gate(
    command: &mut tokio::process::Command,
) -> Result<Vec<WorkGateItem>, WorkGateProbeError> {
    let output = match tokio::time::timeout(WORK_GATE_TIMEOUT, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(err)) => return Err(WorkGateProbeError::NotStarted(err)),
        Err(_) => return Err(WorkGateProbeError::TimedOut),
    };
    if !output.status.success() {
        return Err(WorkGateProbeError::ExitFailed {
            status: output.status.to_string(),
            stderr: String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(200)
                .collect(),
        });
    }
    serde_json::from_slice::<Vec<WorkGateItem>>(&output.stdout).map_err(|error| {
        WorkGateProbeError::UnexpectedOutput {
            error,
            head: String::from_utf8_lossy(&output.stdout)
                .chars()
                .take(120)
                .collect(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn shell(script: &str) -> tokio::process::Command {
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", script]).kill_on_drop(true);
        command
    }

    #[tokio::test]
    async fn a_missing_binary_is_reported_as_not_started() {
        let mut command = tokio::process::Command::new("definitely-not-work-gate-binary");
        command.args(["list", "--json"]).kill_on_drop(true);
        assert!(matches!(
            run_work_gate(&mut command).await,
            Err(WorkGateProbeError::NotStarted(_))
        ));
    }

    #[tokio::test]
    async fn a_hung_probe_is_abandoned_at_the_timeout() {
        let started = std::time::Instant::now();
        assert!(matches!(
            run_work_gate(&mut shell("sleep 30")).await,
            Err(WorkGateProbeError::TimedOut)
        ));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the timeout must bound the probe, took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn a_failing_exit_keeps_its_status_in_the_error() {
        let error = run_work_gate(&mut shell("echo boom >&2; exit 3")).await;
        assert!(
            matches!(&error, Err(WorkGateProbeError::ExitFailed { status, stderr }) if status.contains("3") && stderr.contains("boom")),
            "{error:?}"
        );
        assert!(error.unwrap_err().to_string().contains("boom"));
    }

    #[tokio::test]
    async fn output_of_another_shape_is_reported_not_mistaken_for_an_empty_list() {
        let error = run_work_gate(&mut shell("echo '{\"items\": []}'")).await;
        assert!(
            matches!(
                &error,
                Err(WorkGateProbeError::UnexpectedOutput { head, .. }) if head.contains("items")
            ),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn the_printed_list_is_parsed_with_its_owner_fields() {
        let items = run_work_gate(&mut shell(
            "echo '[{\"id\":\"wf-1\",\"status\":\"open\",\"cwd\":\"/tmp\",\"session\":\"thread-9\",\"surface\":\"/x/y\"}, {\"id\":\"wf-2\"}]'",
        ))
        .await
        .expect("parse");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].session.as_deref(), Some("thread-9"));
        assert_eq!(items[0].surface.as_deref(), Some("/x/y"));
        assert_eq!(
            items[1].status, None,
            "a missing status defaults to open in the split"
        );
    }

    #[tokio::test]
    async fn the_installed_tool_still_prints_the_expected_shape() {
        let Some(program) = work_gate_program() else {
            return; // nothing to probe on a machine without the toolbelt
        };
        let mut command = tokio::process::Command::new(program);
        command.args(["list", "--json"]).kill_on_drop(true);
        let items = run_work_gate(&mut command)
            .await
            .unwrap_or_else(|err| panic!("{err}"));
        for item in &items {
            assert!(!item.id.is_empty(), "{item:?}");
            assert!(
                matches!(
                    item.status.as_deref(),
                    None | Some("open") | Some("fixed") | Some("waived")
                ),
                "unknown status on {item:?}"
            );
        }
    }
}
