#!/usr/bin/env bash
# Smoke test the freshly-published codex snapshot with a real model round-trip.
#
# After a daily rebuild, send a trivial prompt through `codex exec` and assert
# the literal reply comes back. On failure, flip the `current` package symlink
# back to the `previous-good` snapshot (a complete package, so the app-server
# daemon keeps working — unlike a bare binary rollback), re-pin the daemon, and
# fire a loud macOS notification so a human (or another model) can intervene.
# Exits 0 on pass, 1 on smoke failure, 2 on configuration errors (e.g., no
# rollback target).
#
# Usage:
#   scripts/smoke_test_codex.sh                 # probe + rollback-on-fail + notify
#   scripts/smoke_test_codex.sh --no-rollback   # probe only, leave snapshot selected
#   scripts/smoke_test_codex.sh --no-notify     # skip the macOS modal/banner
#   scripts/smoke_test_codex.sh --probe '...' --expect '...'   # custom probe
#
# The reply is asserted strictly against the file written by
# `codex exec --output-last-message`, never against merged stdout+stderr:
# codex exec echoes the prompt to stderr, and the default prompt contains the
# reply token, so a merged-output assertion passes even when the assistant
# output is broken. On a passing probe, the verified snapshot is promoted to
# `previous-good`; a failed publish therefore never advances the rollback
# target.
#
# Design: see docs/superpowers/specs/ (smoke-test design doc).

set -euo pipefail

# --- configuration -----------------------------------------------------------

INSTALL_PATH="${CODEX_INSTALL_PATH:-${HOME}/.local/bin/codex}"
LIB_ROOT="${CODEX_LIB_ROOT:-${HOME}/.local/lib/resmp/codex}"
LOG_DIR="${CODEX_SMOKE_LOG_DIR:-${HOME}/.codex/smoke-logs}"
PROBE_PROMPT_DEFAULT="Reply with exactly: codex-smoke-ok"
PROBE_REPLY_TOKEN="codex-smoke-ok"
PROBE_TIMEOUT_SECONDS="${CODEX_SMOKE_TIMEOUT:-60}"

probe_prompt="$PROBE_PROMPT_DEFAULT"
probe_expected="$PROBE_REPLY_TOKEN"
probe_overridden=0
expect_overridden=0
do_rollback=1
do_notify=1

usage() {
  cat << 'EOF'
Usage: scripts/smoke_test_codex.sh [options]

Options:
  --no-rollback         Leave the freshly-published snapshot selected on failure
                        (default: flip `current` back to previous-good).
  --no-notify           Skip the macOS blocking modal + banner on failure.
  --probe <prompt>      Override the probe prompt. Requires --expect so the
                        assertion matches the custom prompt.
  --expect <token>      Exact last-message line to assert (default:
                        codex-smoke-ok). Required when --probe is overridden.
  --install-path <path> Codex install path (default: ~/.local/bin/codex).
  -h, --help            Show this help.

Environment:
  CODEX_INSTALL_PATH   Override the codex install path.
  CODEX_LIB_ROOT       Snapshot root (default: ~/.local/lib/resmp/codex); expects
                      `current` and `previous-good` symlinks managed by
                      scripts/build_and_link_codex.sh.
  CODEX_SMOKE_LOG_DIR  Directory for per-run logs (default: ~/.codex/smoke-logs).
  CODEX_SMOKE_TIMEOUT  Per-probe timeout in seconds (default: 60).
EOF
}

while (($# > 0)); do
  case "$1" in
    --no-rollback)
      do_rollback=0
      shift
      ;;
    --no-notify)
      do_notify=0
      shift
      ;;
    --probe)
      if (($# < 2)); then
        echo "error: --probe requires a value" >&2
        exit 2
      fi
      probe_prompt="$2"
      probe_overridden=1
      shift 2
      ;;
    --expect)
      if (($# < 2)); then
        echo "error: --expect requires a value" >&2
        exit 2
      fi
      probe_expected="$2"
      expect_overridden=1
      shift 2
      ;;
    --install-path)
      if (($# < 2)); then
        echo "error: --install-path requires a value" >&2
        exit 2
      fi
      INSTALL_PATH="$2"
      shift 2
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if ((probe_overridden == 1 && expect_overridden == 0)); then
  echo "error: --probe requires --expect so the assertion matches the custom prompt" >&2
  exit 2
fi
if [[ -z "$probe_expected" ]]; then
  echo "error: --expect requires a non-empty value" >&2
  exit 2
fi
if [[ "$probe_expected" == *$'\n'* || "$probe_expected" == *$'\r'* ]]; then
  echo "error: --expect must be a single line" >&2
  exit 2
fi

current_link="${LIB_ROOT}/current"
previous_good="${LIB_ROOT}/previous-good"

mkdir -p "$LOG_DIR"
run_stamp="$(date +%Y%m%d%H%M%S)"
log_path="${LOG_DIR}/smoke-${run_stamp}.log"

log() { printf '[smoke %s] %s\n' "$(date +%H:%M:%S)" "$*" | tee -a "$log_path" >&2; }

# --- preflight ---------------------------------------------------------------

if [[ ! -e "$INSTALL_PATH" ]]; then
  echo "error: codex not found at $INSTALL_PATH — nothing to smoke test" >&2
  exit 2
fi

# Resolve the real file behind the symlink chain, if any. If INSTALL_PATH is
# already a regular file, -e above passed and readlink returns the path
# unchanged.
real_binary="$(readlink -f "$INSTALL_PATH" 2> /dev/null || echo "$INSTALL_PATH")"
if [[ ! -f "$real_binary" ]]; then
  echo "error: resolved binary $real_binary is not a regular file" >&2
  exit 2
fi

release_sha="$(shasum -a 256 "$real_binary" | awk '{print $1}')"
log "install path:  $INSTALL_PATH"
log "real binary:   $real_binary"
log "release sha:   $release_sha"
log "probe prompt:  $probe_prompt"

# --- promote previous-good on a passing probe ---------------------------------
#
# previous-good means "last smoke-verified snapshot", not "previous build".
# Advancing it here (only after a passing probe) keeps a failed or unverified
# publish from ever clobbering the rollback target.
promote_previous_good() {
  local current_target
  local current_bin_real

  if [[ ! -L "$current_link" ]]; then
    log "note: no current symlink — previous-good left unchanged"
    return 0
  fi
  current_target="$(basename "$(readlink "$current_link")")"
  if [[ -z "$current_target" || ! -x "${LIB_ROOT}/packages/${current_target}/bin/codex" ]]; then
    log "WARNING: current does not resolve to a package — previous-good left unchanged"
    return 0
  fi
  current_bin_real="$(readlink -f "${LIB_ROOT}/packages/${current_target}/bin/codex" 2> /dev/null || true)"
  if [[ -z "$current_bin_real" || "$current_bin_real" != "$real_binary" ]]; then
    log "note: install path is not the current snapshot — previous-good left unchanged"
    return 0
  fi
  if ln -sfn "packages/${current_target}" "$previous_good"; then
    log "previous-good promoted to packages/${current_target}"
  else
    log "WARNING: could not promote previous-good to packages/${current_target}"
  fi
}

# --- assert the last message is exactly one line --------------------------------
#
# `grep -qxF` accepts the expected line anywhere in the file, so a multi-line
# reply that happens to contain the token would pass. Read the file as lines
# and require exactly one line equal to the expected reply.
last_message_matches_expected() {
  local expected="$1"
  local path="$2"
  local first=""
  local second=""
  local extra=0
  local ok=0
  {
    if IFS= read -r first || [[ -n "${first}" ]]; then
      ok=1
    fi
    if IFS= read -r second || [[ -n "${second}" ]]; then
      extra=1
    fi
  } < "$path"
  [[ "${ok}" -eq 1 && "${extra}" -eq 0 && "${first}" == "${expected}" ]]
}

# --- resolve the rollback target BEFORE the probe ------------------------------
#
# The rollback target is the previous-good snapshot directory promoted by the
# last passing probe — a complete package layout, so the app-server daemon can
# serve from it after the flip (a bare binary cannot).

rollback_target=""
if ((do_rollback)); then
  if [[ -L "$previous_good" ]]; then
    candidate="$(basename "$(readlink "$previous_good")")"
    if [[ -n "$candidate" && -x "${LIB_ROOT}/packages/${candidate}/bin/codex" ]]; then
      rollback_target="$candidate"
    fi
  fi
  if [[ -n "$rollback_target" ]]; then
    log "rollback target: packages/${rollback_target}"
  else
    log "WARNING: no previous-good snapshot — rollback will not be possible"
  fi
fi

# --- run the probe -----------------------------------------------------------

log "running codex exec probe (timeout ${PROBE_TIMEOUT_SECONDS}s)..."

probe_output_path="${LOG_DIR}/probe-${run_stamp}.out"
probe_last_message_path="${LOG_DIR}/probe-${run_stamp}.last-message"
probe_rc=0
# codex does not overwrite an existing last-message file when the turn fails,
# so start from an empty file: a missing or partial reply cannot match.
: > "$probe_last_message_path"
# shellcheck disable=SC2086
timeout "$PROBE_TIMEOUT_SECONDS" \
  "$INSTALL_PATH" exec \
  --dangerously-bypass-approvals-and-sandbox \
  --dangerously-bypass-hook-trust \
  --skip-git-repo-check \
  --output-last-message "$probe_last_message_path" \
  "$probe_prompt" \
  < /dev/null > "$probe_output_path" 2>&1 || probe_rc=$?

if [[ "$probe_rc" -ne 0 ]]; then
  log "probe FAILED (exit $probe_rc)"
elif last_message_matches_expected "$probe_expected" "$probe_last_message_path"; then
  log "probe PASSED (last message equals '$probe_expected')"
  log "outcome: SUCCESS — snapshot is good and stays selected"
  promote_previous_good
  exit 0
else
  log "probe FAILED (exit 0 but last message does not equal '$probe_expected')"
  probe_rc=99
fi

# --- failure path: rollback + notify ----------------------------------------

log "probe output (first 40 lines):"
sed -n '1,40p' "$probe_output_path" | tee -a "$log_path" >&2
log "last-message file (first 20 lines):"
sed -n '1,20p' "$probe_last_message_path" | tee -a "$log_path" >&2
log "last-message file saved: $probe_last_message_path"
log "full probe output saved: $probe_output_path"

if [[ "$do_rollback" -eq 1 ]]; then
  if [[ -n "$rollback_target" ]]; then
    if ln -sfn "packages/${rollback_target}" "$current_link"; then
      log "ROLLBACK: flipped current -> packages/${rollback_target}"
      # The daemon keeps its own copy under CODEX_HOME; re-pin it to the
      # rolled-back snapshot. Best-effort: a failure here leaves the CLI rolled
      # back but the daemon stale, which the hint below covers.
      if timeout 90 "$INSTALL_PATH" app-server daemon update --from-cli --yes >> "$log_path" 2>&1; then
        log "daemon re-pinned to the rolled-back snapshot"
      else
        log "WARNING: daemon re-pin failed — run: codex app-server daemon update --from-cli --yes"
      fi
    else
      log "ROLLBACK FAILED: could not flip $current_link (manual recovery required)"
    fi
  else
    log "ROLLBACK IMPOSSIBLE: no previous-good snapshot under ${LIB_ROOT}/packages"
    log "codex is currently broken — manual intervention required"
  fi
else
  log "--no-rollback in effect: leaving freshly-published snapshot selected"
fi

if [[ "$do_notify" -eq 1 ]]; then
  # Extract a compact error excerpt for alerting (no AppleScript/osascript per machine policy).
  excerpt="$(head -c 400 "$probe_output_path" | tr '\n' ' ' | sed 's/"/'\''/g')"
  alert_body="codex smoke test FAILED after daily rebuild. Probe: $probe_prompt | exit=$probe_rc | $([[ "$do_rollback" -eq 1 ]] && echo "Rolled back to: ${rollback_target:-none}" || echo "No rollback") | Excerpt: $excerpt | Log: $log_path"
  log "ALERT: $alert_body"
  printf '\a%s\n' "$alert_body" >&2 || true
  if [[ -n "${CODEX_SMOKE_NTFY_TOPIC:-}" ]] && command -v ntfy > /dev/null 2>&1; then
    ntfy publish "$CODEX_SMOKE_NTFY_TOPIC" "$alert_body" > /dev/null 2>&1 || true
  fi
fi

log "outcome: FAILURE — exit 1"
exit 1
