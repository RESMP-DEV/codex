# Upstream sync

`RESMP-DEV/codex` tracks `openai/codex`. The `origin` remote is fetch-only;
`resmp` is the push remote. Never push to `origin`.

## Sync

```bash
scripts/sync_upstream_codex.sh            # branch chore/upstream-sync-<date>
scripts/sync_upstream_codex.sh my-branch  # explicit branch
scripts/sync_upstream_codex.sh --check    # verify remotes and revisions only
```

The helper creates a worktree from `resmp/main`, merges `origin/main` without
committing, and stops on conflict with the fork's resolution guide. On a clean
merge it excludes `.github/workflows` changes, preserves that delta under
`~/.local/share/alphaheng/evidence/codex-upstream-sync/<date>/`, and commits.

## Known conflict hotspots

| File | Resolution |
| --- | --- |
| `codex-rs/core/src/session/turn.rs` | Combine the fork local-epoch compaction branch with upstream `CompactionFallback`, in both the mid-turn and pre-sampling decisions. |
| `codex-rs/exec/src/lib.rs` | Keep `validate_permission_profile_conflicts`, `apply_launch_flags`, and `apply_conversation_options` together. |
| `codex-rs/tui/src/chatwidget.rs` | Keep `mod warning_triage;` and the `working_directory` re-export. |
| `codex-rs/exec/src/cli_tests.rs` | Keep both the fork permission-profile tests and the upstream tests. |
| `scripts/codex_package/v8.py` | Take upstream's Bazel `cargo_v8_env` shim; port `scripts/test_core.py` to `cargo_v8_env` and keep the dotslash cache-root tests. |
| `codex-rs/features/src/lib.rs` | Add `audience: Audience::General` to fork-added `FeatureSpec` entries. |
| `codex-rs/core/tests/suite/snapshots/` | Regenerate snapshots that carry the fork functions-namespace description. |

## Workflow exclusion

`git-guard` blocks any staged `.github/workflows/*` commit, and GitHub Actions
is disabled on `RESMP-DEV/codex`. Upstream workflow deltas are therefore
excluded from the mirror and preserved as a patch. Do not bypass `git-guard`.

## Validate and publish

```bash
CODEX_REPO_ROOT=$PWD TMPDIR=~/.cache/alphaheng/tmp uv run --no-project \
  python -m unittest discover -s scripts/codex_package -p 'test_*.py'
TMPDIR=~/.cache/alphaheng/tmp python3 -m unittest discover -s scripts/tests -p 'test_*.py'
cd codex-rs && RUST_MIN_STACK=8388608 NEXTEST_PROFILE=local \
  cargo nextest run -p codex-core --test all -E 'test(/suite__scenarios/)'
scripts/build_and_link_codex.sh --refresh-daemon auto
scripts/smoke_test_codex.sh
```

Then push the branch to `resmp` and merge through an OpenRabbit-reviewed PR.
If interactive clients are attached, the daemon repin is deferred to
`com.kearm.codex-daemon-repin`, which repins when they drain.
