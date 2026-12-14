//! Injects the thread's open work-gate items into the model's context at the
//! start of every turn.
//!
//! The items come from `work-gate list --json`. The probe is awaited at the
//! start of the turn and is bounded by a timeout: a hanging tool delays the
//! turn by at most that timeout, and a failed probe says nothing about the
//! ledger, so
//! the block recorded on an earlier turn is kept; only a successful empty list
//! (or no installed tool) removes it. The failure is kept as a typed result
//! until that point, so it reaches the log with its cause and a test can tell
//! "nothing is open" from "the probe failed".
//! The earlier block is removed first so the context holds exactly one.

use std::path::Path;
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

/// Most bytes of `work-gate list` output that is read before the probe is
/// treated as broken. The timeout bounds time, not size.
pub(super) const WORK_GATE_MAX_OUTPUT_BYTES: usize = 256 * 1024;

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
    /// It printed more than [`WORK_GATE_MAX_OUTPUT_BYTES`].
    TooLarge { bytes: usize },
    /// It succeeded but nothing in stdout parsed as a list item.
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
            Self::TooLarge { bytes } => write!(
                f,
                "work-gate list printed {bytes} bytes, more than the {WORK_GATE_MAX_OUTPUT_BYTES} read"
            ),
            Self::UnexpectedOutput { error, head } => {
                write!(
                    f,
                    "work-gate list printed an unexpected shape ({error}): {head}"
                )
            }
        }
    }
}

/// What a probe produced: a list to render, or nothing to change.
enum ProbeOutcome {
    Items(Vec<WorkGateItem>),
    KeepPrevious,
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
                // The ledger is read from the session's directory, which is
                // also what the result is filtered against: a daemon started
                // elsewhere must not list another directory's items.
                command
                    .args(["list", "--json"])
                    .current_dir(turn_context.config.cwd.as_path())
                    .kill_on_drop(true);
                match self.open_work_items_from(&mut command).await {
                    ProbeOutcome::Items(items) => items,
                    ProbeOutcome::KeepPrevious => return,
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

    /// Records the view from one probe command. A failed probe leaves the
    /// history untouched. Tests pass a fake command here; production goes
    /// through [`record_open_work_view`].
    #[cfg(test)]
    pub(super) async fn record_open_work_view_from(
        &self,
        turn_context: &TurnContext,
        model_info: &ModelInfo,
        command: &mut tokio::process::Command,
    ) {
        match self.open_work_items_from(command).await {
            ProbeOutcome::Items(items) => {
                self.record_open_work_items(turn_context, model_info, items)
                    .await;
            }
            ProbeOutcome::KeepPrevious => {}
        }
    }

    /// Runs the probe and maps a failure to "change nothing".
    async fn open_work_items_from(&self, command: &mut tokio::process::Command) -> ProbeOutcome {
        match run_work_gate(command).await {
            Ok(items) => ProbeOutcome::Items(items),
            Err(err) => {
                // A failed probe says nothing about the ledger. Removing the
                // block here would hide this thread's own open items for a
                // turn, which is the opposite of what the block is for.
                tracing::warn!(
                    error = %err,
                    "work-gate list failed; keeping the open-work block already in context"
                );
                ProbeOutcome::KeepPrevious
            }
        }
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

/// The `work-gate` executable: the first executable one on `PATH`, else the
/// toolbelt's install location under the home directory.
pub(super) fn work_gate_program() -> Option<PathBuf> {
    work_gate_program_in(
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// [`work_gate_program`] with its inputs as parameters, so the lookup is
/// tested without the process environment.
///
/// Only absolute directories are consulted and only executable files are
/// accepted. A relative or empty entry would resolve against the daemon's
/// working directory, where a planted file named `work-gate` could stand in
/// for the tool; a non-executable file of that name earlier on `PATH` would
/// otherwise shadow a working install.
pub(super) fn work_gate_program_in(
    path: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(paths) = path {
        for dir in std::env::split_paths(paths) {
            if !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join("work-gate");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    let home = PathBuf::from(home?);
    if !home.is_absolute() {
        return None;
    }
    let fallback = home.join(WORK_GATE_FALLBACK);
    is_executable_file(&fallback).then_some(fallback)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Runs `work-gate list --json` with a bounded timeout and parses its stdout.
///
/// Output beyond [`WORK_GATE_MAX_OUTPUT_BYTES`] is an error. Items are parsed
/// one by one: an entry of an unexpected shape is skipped and counted, so one
/// changed field does not discard the whole ledger. When nothing parses, the
/// output is reported as an unexpected shape.
pub(super) async fn run_work_gate(
    command: &mut tokio::process::Command,
) -> Result<Vec<WorkGateItem>, WorkGateProbeError> {
    run_work_gate_with_timeout(command, WORK_GATE_TIMEOUT).await
}

/// [`run_work_gate`] with the timeout given. Production uses
/// [`WORK_GATE_TIMEOUT`]; the tests give a well-behaved probe more time, so
/// that a suite of thousands of tests on a loaded machine measures the probe
/// and not the scheduler.
pub(super) async fn run_work_gate_with_timeout(
    command: &mut tokio::process::Command,
    timeout: Duration,
) -> Result<Vec<WorkGateItem>, WorkGateProbeError> {
    let output = match tokio::time::timeout(timeout, command.output()).await {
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
    if output.stdout.len() > WORK_GATE_MAX_OUTPUT_BYTES {
        return Err(WorkGateProbeError::TooLarge {
            bytes: output.stdout.len(),
        });
    }
    let head = || {
        String::from_utf8_lossy(&output.stdout)
            .chars()
            .take(120)
            .collect()
    };
    let raw: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).map_err(|error| {
        WorkGateProbeError::UnexpectedOutput {
            error,
            head: head(),
        }
    })?;
    let mut items = Vec::with_capacity(raw.len());
    let mut skipped = 0_usize;
    let mut first_error = None;
    for value in raw {
        match serde_json::from_value::<WorkGateItem>(value) {
            Ok(item) => items.push(item),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
                skipped += 1;
            }
        }
    }
    if skipped > 0 {
        tracing::debug!(
            skipped,
            kept = items.len(),
            "work-gate list printed items of an unexpected shape"
        );
    }
    if items.is_empty()
        && let Some(error) = first_error
    {
        return Err(WorkGateProbeError::UnexpectedOutput {
            error,
            head: head(),
        });
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[cfg(unix)]
    fn shell(script: &str) -> tokio::process::Command {
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", script]).kill_on_drop(true);
        command
    }

    /// The probe with a test timeout: a shell that only echoes must not be
    /// reported as hung because the machine is busy running other tests.
    #[cfg(unix)]
    async fn run(
        command: &mut tokio::process::Command,
    ) -> Result<Vec<WorkGateItem>, WorkGateProbeError> {
        run_work_gate_with_timeout(command, Duration::from_secs(20)).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_binary_is_reported_as_not_started() {
        let mut command = tokio::process::Command::new("definitely-not-work-gate-binary");
        command.args(["list", "--json"]).kill_on_drop(true);
        assert!(matches!(
            run(&mut command).await,
            Err(WorkGateProbeError::NotStarted(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hung_probe_is_abandoned_at_the_timeout() {
        let started = std::time::Instant::now();
        assert!(matches!(
            run_work_gate_with_timeout(&mut shell("sleep 30"), Duration::from_millis(200)).await,
            Err(WorkGateProbeError::TimedOut)
        ));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the timeout must bound the probe, took {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failing_exit_keeps_its_status_in_the_error() {
        let error = run(&mut shell("echo boom >&2; exit 3")).await;
        assert!(
            matches!(&error, Err(WorkGateProbeError::ExitFailed { status, stderr }) if status.contains("3") && stderr.contains("boom")),
            "{error:?}"
        );
        assert!(error.unwrap_err().to_string().contains("boom"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_of_another_shape_is_reported_not_mistaken_for_an_empty_list() {
        let error = run(&mut shell("echo '{\"items\": []}'")).await;
        assert!(
            matches!(
                &error,
                Err(WorkGateProbeError::UnexpectedOutput { head, .. }) if head.contains("items")
            ),
            "{error:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_printed_list_is_parsed_with_its_owner_fields() {
        let items = run(&mut shell(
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

    #[cfg(unix)]
    #[tokio::test]
    async fn output_beyond_the_cap_is_an_error_not_a_list() {
        // Built from a stream, not from an argument list: a quarter of a
        // million shell words would exceed the exec limit on Linux.
        let script = format!(
            "head -c {} /dev/zero | tr '\\0' x",
            WORK_GATE_MAX_OUTPUT_BYTES + 10
        );
        let error = run(&mut shell(&script)).await;
        assert!(
            matches!(&error, Err(WorkGateProbeError::TooLarge { bytes }) if *bytes > WORK_GATE_MAX_OUTPUT_BYTES),
            "{error:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_entry_of_another_shape_is_skipped_not_fatal() {
        let items = run(&mut shell(
            r#"echo '[{"id":"wf-1"},{"nope":1},{"id":"wf-2","status":"open"}]'"#,
        ))
        .await
        .expect("the well-formed entries survive");
        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, vec!["wf-1", "wf-2"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_list_where_nothing_parses_is_an_unexpected_shape() {
        let error = run(&mut shell(r#"echo '[{"nope":1}]'"#)).await;
        assert!(
            matches!(&error, Err(WorkGateProbeError::UnexpectedOutput { .. })),
            "{error:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_lookup_takes_only_an_executable_in_an_absolute_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let decoy = dir.path().join("work-gate");
        std::fs::write(&decoy, "not a program").expect("write decoy");
        std::fs::set_permissions(&decoy, std::fs::Permissions::from_mode(0o644))
            .expect("decoy stays non-executable");
        let good_dir = dir.path().join("bin");
        std::fs::create_dir(&good_dir).expect("mkdir");
        let good = good_dir.join("work-gate");
        std::fs::write(&good, "#!/bin/sh\nexit 0\n").expect("write program");
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o755))
            .expect("program is executable");

        let joined = std::env::join_paths([
            PathBuf::from("relative/dir"),
            dir.path().to_path_buf(),
            good_dir.clone(),
        ])
        .expect("join paths");

        // The relative entry and the non-executable decoy are both skipped.
        assert_eq!(
            work_gate_program_in(Some(joined.as_os_str()), None),
            Some(good)
        );
        // Nothing executable on PATH: the home fallback is used, never a decoy.
        let home = dir.path().to_path_buf();
        assert_eq!(work_gate_program_in(None, Some(home.as_os_str())), None);
        let fallback_dir = home.join(".local/bin");
        std::fs::create_dir_all(&fallback_dir).expect("mkdir fallback");
        let fallback = fallback_dir.join("work-gate");
        std::fs::write(&fallback, "#!/bin/sh\nexit 0\n").expect("write fallback");
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o755))
            .expect("fallback is executable");
        assert_eq!(
            work_gate_program_in(None, Some(home.as_os_str())),
            Some(fallback)
        );
    }
}
