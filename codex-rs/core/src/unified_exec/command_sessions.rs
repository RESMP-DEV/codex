//! Read-only snapshots of retained command sessions, including uncollected exits.
//! Handles stay private until their initial exec_command collection finishes.

use super::ProcessStore;
use super::UnifiedExecProcessManager;
use crate::context::world_state::CommandSession;
use crate::context::world_state::CommandSessionStatus;
use crate::context::world_state::CommandSessionsState;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::Instant;

/// An exited process whose completion was never polled is retained so a later
/// `write_stdin` can collect its output. It must not stay in the world-state
/// skeleton forever: after this long without a poll, the exit is stale and the
/// entry can be retired like any other finished resource.
const EXITED_SESSION_TTL: Duration = Duration::from_secs(5 * 60);

pub(crate) async fn command_sessions_state(
    manager: &UnifiedExecProcessManager,
) -> CommandSessionsState {
    let mut store = manager.process_store.lock().await;
    let retired = retire_stale_exited_sessions(&mut store, Instant::now());
    if retired > 0 {
        tracing::debug!(
            retired,
            ttl_secs = EXITED_SESSION_TTL.as_secs(),
            "retired stale unpolled exited command sessions"
        );
    }
    CommandSessionsState::new(
        store
            .processes
            .values()
            .filter(|entry| !entry.initial_exec_command_active.load(Ordering::Acquire))
            .map(|entry| CommandSession {
                session_id: entry.process_id,
                status: if entry.process.has_exited() {
                    CommandSessionStatus::Exited
                } else {
                    CommandSessionStatus::Running
                },
                in_use: entry.process.interaction_lock().try_lock_owned().is_err(),
            }),
    )
}

fn retire_stale_exited_sessions(store: &mut ProcessStore, now: Instant) -> usize {
    let stale_ids = stale_exited_session_ids(
        store.processes.iter().map(|(id, entry)| {
            (
                *id,
                entry.last_used,
                entry.process.has_exited(),
                entry.initial_exec_command_active.load(Ordering::Acquire),
                entry.process.interaction_lock().try_lock_owned().is_err(),
            )
        }),
        now,
    );
    let retired = stale_ids.len();
    for process_id in stale_ids {
        if let Some(entry) = store.processes.remove(&process_id) {
            // The process has already exited; this releases any inherited
            // descriptors and output producers still held by the entry.
            entry.process.terminate();
        }
    }
    retired
}

/// Selects exited, fully published, unlocked entries whose last poll is older
/// than the TTL. Kept separate from the store walk so the policy is unit
/// testable without constructing a live PTY.
fn stale_exited_session_ids(
    entries: impl IntoIterator<Item = (i32, Instant, bool, bool, bool)>,
    now: Instant,
) -> Vec<i32> {
    entries
        .into_iter()
        .filter(|(_, last_used, exited, initial_active, in_use)| {
            *exited
                && !*initial_active
                && !*in_use
                && now.saturating_duration_since(*last_used) >= EXITED_SESSION_TTL
        })
        .map(|(process_id, ..)| process_id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_exited_session_ids_retires_only_old_unlocked_exits() {
        let now = Instant::now();
        let old = now - EXITED_SESSION_TTL - Duration::from_secs(1);
        let recent = now - EXITED_SESSION_TTL + Duration::from_secs(1);
        let entries = [
            (1, old, true, false, false),
            (2, old, false, false, false),
            (3, recent, true, false, false),
            (4, old, true, true, false),
            (5, old, true, false, true),
        ];

        assert_eq!(stale_exited_session_ids(entries, now), vec![1]);
    }

    #[test]
    fn stale_exited_session_ids_includes_the_ttl_boundary() {
        let now = Instant::now();
        let entries = [(7, now - EXITED_SESSION_TTL, true, false, false)];
        assert_eq!(stale_exited_session_ids(entries, now), vec![7]);
    }
}
