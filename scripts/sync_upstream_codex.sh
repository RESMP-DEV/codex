#!/usr/bin/env bash
# Sync upstream openai/codex main into the RESMP-DEV fork.
#
# Creates a worktree and branch from resmp/main, merges origin/main without
# committing, and stops on conflict with the fork's known resolution guide.
# On a clean merge it excludes .github/workflows changes (git-guard forbids
# workflow commits and Actions is disabled on this repo), preserves that delta
# as an evidence patch, and commits the merge.
#
# Usage:
#   scripts/sync_upstream_codex.sh [branch] [--check]
#
# Replaces ad-hoc `git merge origin/main` runs that silently took upstream
# workflow files or left conflict resolution undocumented.

set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/sync_upstream_codex.sh [branch] [--check]

  branch   Branch to create from resmp/main (default chore/upstream-sync-<date>)
  --check  Verify remotes and report the planned sync without changing anything
EOF
}

branch=""
check_only=0
for arg in "$@"; do
  case "$arg" in
    --check) check_only=1 ;;
    -h | --help)
      usage
      exit 0
      ;;
    -*)
      printf 'error: unknown option %s\n' "$arg" >&2
      usage >&2
      exit 2
      ;;
    *) branch="$arg" ;;
  esac
done

# Resolve the primary checkout, not the current worktree, so the new
# worktree lands under <primary>/.worktrees and never nests.
common_dir="$(git rev-parse --git-common-dir)"
repo_root="$(cd "$common_dir" && cd .. && pwd)"
cd "$repo_root"

origin_url="$(git remote get-url origin)"
resmp_url="$(git remote get-url --push resmp)"
case "$origin_url" in
  *openai/codex*) ;;
  *)
    printf 'error: origin must fetch openai/codex, got %s\n' "$origin_url" >&2
    exit 2
    ;;
esac
case "$resmp_url" in
  *RESMP-DEV/codex*) ;;
  *)
    printf 'error: resmp must push RESMP-DEV/codex, got %s\n' "$resmp_url" >&2
    exit 2
    ;;
esac

git fetch origin main --quiet
git fetch resmp main --quiet

branch="${branch:-chore/upstream-sync-$(date +%Y%m%d)}"
worktree="$repo_root/.worktrees/${branch##*/}"
printf 'repo:      %s\n' "$repo_root"
printf 'resmp/main: %s\n' "$(git rev-parse --short resmp/main)"
printf 'origin/main: %s\n' "$(git rev-parse --short origin/main)"
printf 'branch:    %s\n' "$branch"
printf 'worktree:  %s\n' "$worktree"

if ((check_only)); then
  printf 'check: remotes and revisions resolve; no changes made\n'
  exit 0
fi

if [[ -e "$worktree" ]]; then
  printf 'error: worktree already exists: %s\n' "$worktree" >&2
  exit 2
fi

git worktree add "$worktree" -b "$branch" resmp/main
cd "$worktree"

if ! git merge --no-commit --no-ff origin/main; then
  cat >&2 <<'EOF'
merge conflict: resolve in the worktree, then commit manually.

Known fork hotspots:
  codex-rs/core/src/session/turn.rs
    Combine the fork local-epoch compaction branch with upstream
    CompactionFallback; keep both the mid-turn and pre-sampling decisions.
  codex-rs/exec/src/lib.rs
    Keep validate_permission_profile_conflicts, apply_launch_flags, and
    apply_conversation_options together.
  codex-rs/tui/src/chatwidget.rs
    Keep `mod warning_triage;` and the working_directory re-export.
  codex-rs/exec/src/cli_tests.rs
    Keep both the fork permission-profile tests and the upstream tests.
  scripts/codex_package/v8.py
    Take upstream's Bazel cargo_v8_env shim. Port scripts/test_core.py to
    cargo_v8_env and keep the dotslash cache-root tests.
  codex-rs/features/src/lib.rs
    Add `audience: Audience::General` to fork-added FeatureSpec entries.
  codex-rs/core/tests/suite/snapshots/
    Regenerate snapshots that carry the fork functions-namespace description.

Then exclude workflow changes and commit:
  git diff --name-only --diff-filter=ACM resmp/main -- .github/workflows
  git restore --source=resmp/main --staged --worktree -- <those paths>
  git commit -m 'daily merge: upstream openai/codex main'
EOF
  exit 2
fi

evidence_root="${HOME}/.local/share/alphaheng/evidence/codex-upstream-sync/$(date +%Y%m%d)"
mkdir -p "$evidence_root"
workflow_paths="$(git diff --name-only --diff-filter=ACMD resmp/main -- .github/workflows | tr '\n' ' ')"
if [[ -n "${workflow_paths// /}" ]]; then
  git diff resmp/main -- .github/workflows >"$evidence_root/upstream-workflows-excluded.patch"
  # shellcheck disable=SC2086
  git restore --source=resmp/main --staged --worktree -- $workflow_paths
  printf 'excluded workflow files (patch: %s)\n' "$evidence_root/upstream-workflows-excluded.patch"
fi

git commit -m 'daily merge: upstream openai/codex main' \
  -m 'Merges origin/main and excludes .github/workflows changes because git-guard forbids workflow commits and Actions is disabled on RESMP-DEV/codex.'

cat <<EOF

merge committed on $branch in $worktree

Validate before publishing:
  CODEX_REPO_ROOT=\$PWD TMPDIR=~/.cache/alphaheng/tmp uv run --no-project \\
    python -m unittest discover -s scripts/codex_package -p 'test_*.py'
  TMPDIR=~/.cache/alphaheng/tmp python3 -m unittest discover -s scripts/tests -p 'test_*.py'
  cd codex-rs && RUST_MIN_STACK=8388608 NEXTEST_PROFILE=local \\
    cargo nextest run -p codex-core --test all -E 'test(/suite__scenarios/)'
  scripts/build_and_link_codex.sh --refresh-daemon auto
  scripts/smoke_test_codex.sh

Then push the branch to resmp and open an OpenRabbit-reviewed PR.
EOF
