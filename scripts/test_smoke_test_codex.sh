#!/usr/bin/env bash
# Regression tests for scripts/smoke_test_codex.sh.
#
# The smoke test must assert the assistant reply from the file written by
# `codex exec --output-last-message`, never from merged stdout+stderr: codex
# exec echoes the user prompt (which contains the reply token) to stderr, so a
# merged-output assertion passes even when the assistant produced no reply.
#
# Usage: scripts/test_smoke_test_codex.sh

set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
smoke_script="${script_dir}/smoke_test_codex.sh"

if [[ ! -x "${smoke_script}" ]]; then
  echo "error: smoke test not found or not executable: ${smoke_script}" >&2
  exit 1
fi

tmp_root="$(mktemp -d "${TMPDIR:-/tmp}/codex-smoke-test.XXXXXX")"
cleanup() {
  if [[ -n "${tmp_root}" && -d "${tmp_root}" ]]; then
    find "${tmp_root}" -depth -delete || true
  fi
}
trap cleanup EXIT

failures=0
smoke_rc=0
smoke_out=""

pass() {
  printf 'PASS: %s\n' "$1"
}

fail() {
  printf 'FAIL: %s\n' "$1" >&2
  failures=$((failures + 1))
}

assert_eq() {
  local label="$1"
  local expected="$2"
  local actual="$3"
  if [[ "${expected}" == "${actual}" ]]; then
    pass "${label}"
  else
    fail "${label} (expected '${expected}', got '${actual}')"
  fi
}

make_stub_codex() {
  local path="$1"
  cat > "${path}" << 'STUB'
#!/usr/bin/env bash
set -euo pipefail

last_message=""
prompt=""
while (($# > 0)); do
  case "$1" in
    --output-last-message)
      if (($# < 2)); then
        echo "stub: --output-last-message requires a value" >&2
        exit 2
      fi
      last_message="$2"
      shift 2
      ;;
    --dangerously-bypass-approvals-and-sandbox|--dangerously-bypass-hook-trust|--skip-git-repo-check)
      shift
      ;;
    exec|app-server|daemon|update|--from-cli|--yes)
      shift
      ;;
    -*)
      shift
      ;;
    *)
      prompt="$1"
      shift
      ;;
  esac
done

# Reproduce codex exec's prompt echo on stderr. The reply token is in the
# prompt, so an assertion against merged stdout+stderr would pass by accident.
printf '%s\n' "${prompt}" >&2

if [[ -n "${last_message}" ]]; then
  : > "${last_message}"
  if [[ "${STUB_LAST_MESSAGE:-}" == "token" ]]; then
    printf 'codex-smoke-ok\n' > "${last_message}"
  elif [[ "${STUB_LAST_MESSAGE:-}" == "custom" ]]; then
    printf 'custom-reply\n' > "${last_message}"
  fi
fi
exit 0
STUB
  chmod +x "${path}"
}

lib_root="${tmp_root}/lib"
packages_root="${lib_root}/packages"
install_dir="${tmp_root}/bin"
install_path="${install_dir}/codex"
log_dir="${tmp_root}/logs"

mkdir -p "${packages_root}/good/bin" "${packages_root}/bad/bin" "${install_dir}" "${log_dir}"
make_stub_codex "${packages_root}/good/bin/codex"
make_stub_codex "${packages_root}/bad/bin/codex"
ln -s "${lib_root}/current/bin/codex" "${install_path}"

reset_links() {
  ln -sfn packages/bad "${lib_root}/current"
  ln -sfn packages/good "${lib_root}/previous-good"
}

run_smoke() {
  local mode="$1"
  shift
  smoke_out="${tmp_root}/${mode}.out"
  smoke_rc=0
  STUB_LAST_MESSAGE="${mode}" \
    CODEX_SMOKE_LOG_DIR="${log_dir}" \
    CODEX_SMOKE_TIMEOUT=10 \
    CODEX_LIB_ROOT="${lib_root}" \
    "${smoke_script}" \
    --no-notify \
    --install-path "${install_path}" \
    "$@" \
    > "${smoke_out}" 2>&1 || smoke_rc=$?
}

test_empty_last_message_fails_and_rolls_back() {
  reset_links
  run_smoke empty
  assert_eq "empty last-message: smoke exit code" 1 "${smoke_rc}"
  assert_eq \
    "empty last-message: rollback target" \
    "packages/good" \
    "$(readlink "${lib_root}/current")"
  if grep -q "codex-smoke-ok" "${smoke_out}"; then
    pass "empty last-message: prompt token was present in captured output"
  else
    fail "empty last-message: prompt token missing from captured output"
  fi
  if grep -q "last message does not equal" "${smoke_out}"; then
    pass "empty last-message: failure names the last-message assertion"
  else
    fail "empty last-message: failure does not name the last-message assertion"
    sed -n '1,80p' "${smoke_out}" >&2
  fi
}

test_token_last_message_passes_and_promotes() {
  reset_links
  run_smoke token
  assert_eq "token last-message: smoke exit code" 0 "${smoke_rc}"
  assert_eq \
    "token last-message: current stays on the new snapshot" \
    "packages/bad" \
    "$(readlink "${lib_root}/current")"
  assert_eq \
    "token last-message: previous-good promoted to the verified snapshot" \
    "packages/bad" \
    "$(readlink "${lib_root}/previous-good")"
}

test_custom_probe_with_expect_passes() {
  reset_links
  run_smoke custom --probe 'Reply with exactly: custom-reply' --expect 'custom-reply'
  assert_eq "custom probe with --expect: smoke exit code" 0 "${smoke_rc}"
  assert_eq \
    "custom probe with --expect: previous-good promoted" \
    "packages/bad" \
    "$(readlink "${lib_root}/previous-good")"
}

test_empty_last_message_fails_and_rolls_back
test_token_last_message_passes_and_promotes
test_custom_probe_with_expect_passes

if ((failures > 0)); then
  printf '%s test(s) failed\n' "${failures}" >&2
  exit 1
fi

printf 'all smoke_test_codex.sh regression tests passed\n'
