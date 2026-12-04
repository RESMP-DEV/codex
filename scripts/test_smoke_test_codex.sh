#!/usr/bin/env bash
# Regression tests for scripts/smoke_test_codex.sh and the publish-script
# snapshot-name and interactive-client checks.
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
build_script="${script_dir}/build_and_link_codex.sh"

if [[ ! -x "${smoke_script}" ]]; then
  echo "error: smoke test not found or not executable: ${smoke_script}" >&2
  exit 1
fi
if [[ ! -x "${build_script}" ]]; then
  echo "error: build script not found or not executable: ${build_script}" >&2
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
  elif [[ "${STUB_LAST_MESSAGE:-}" == "multiline" ]]; then
    printf 'codex-smoke-ok\nextra-line\n' > "${last_message}"
  elif [[ "${STUB_LAST_MESSAGE:-}" == "multiline-no-newline" ]]; then
    printf 'codex-smoke-ok\nextra-line' > "${last_message}"
  fi
fi
exit 0
STUB
  chmod +x "${path}"
}

make_stub_date() {
  local path="$1"
  cat > "${path}" << 'STUB'
#!/usr/bin/env bash
set -euo pipefail

if [[ "$*" == "+%Y%m%d-%H%M%S" ]]; then
  printf '20261203-120000\n'
  exit 0
fi
exec /bin/date "$@"
STUB
  chmod +x "${path}"
}

make_stub_ps() {
  local path="$1"
  cat > "${path}" << 'STUB'
#!/usr/bin/env bash
set -euo pipefail

mode="${STUB_PS_MODE:-false}"
if [[ "$*" == "-axo pid=,comm=" ]]; then
  case "${mode}" in
    true)
      printf '%s\n' \
        "101 /Users/example/.local/bin/codex" \
        "102 /usr/bin/grep" \
        "103 /bin/bash"
      ;;
    false)
      printf '%s\n' \
        "201 /usr/bin/grep" \
        "202 /bin/bash" \
        "203 /Users/example/.local/bin/codex"
      ;;
    *)
      exit 1
      ;;
  esac
  exit 0
fi
if [[ "$1" == "-p" ]]; then
  case "${mode}:${2:-}" in
    true:101) printf '%s\n' "codex resume abc123" ;;
    false:201) printf '%s\n' "grep -E codex" ;;
    false:202) printf '%s\n' "bash scripts/build_and_link_codex.sh" ;;
    false:203) printf '%s\n' "codex app-server daemon" ;;
    *) exit 1 ;;
  esac
  exit 0
fi
exit 1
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

test_multiline_last_message_fails_and_rolls_back() {
  reset_links
  run_smoke multiline
  assert_eq "multiline last-message: smoke exit code" 1 "${smoke_rc}"
  assert_eq \
    "multiline last-message: rollback target" \
    "packages/good" \
    "$(readlink "${lib_root}/current")"
  if grep -q "last message does not equal" "${smoke_out}"; then
    pass "multiline last-message: failure names the last-message assertion"
  else
    fail "multiline last-message: failure does not name the last-message assertion"
    sed -n '1,80p' "${smoke_out}" >&2
  fi
}

test_multiline_last_message_without_trailing_newline_fails() {
  reset_links
  run_smoke multiline-no-newline
  assert_eq "multiline no-newline last-message: smoke exit code" 1 "${smoke_rc}"
  assert_eq \
    "multiline no-newline last-message: rollback target" \
    "packages/good" \
    "$(readlink "${lib_root}/current")"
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

test_same_minute_publishes_use_distinct_snapshots() {
  local publish_lib_root="${tmp_root}/publish-lib"
  local publish_packages="${publish_lib_root}/packages"
  local stub_bin="${tmp_root}/stub-bin"
  local name_one
  local name_two

  mkdir -p "${publish_packages}" "${stub_bin}"
  make_stub_date "${stub_bin}/date"

  name_one="$(PATH="${stub_bin}:${PATH}" \
    "${build_script}" --snapshot-name-only --lib-root "${publish_lib_root}")"
  mkdir -p "${publish_packages}/${name_one}"
  name_two="$(PATH="${stub_bin}:${PATH}" \
    "${build_script}" --snapshot-name-only --lib-root "${publish_lib_root}")"

  if [[ "${name_one}" =~ ^[0-9]{8}-[0-9]{6}-[0-9a-f]{8}(-dirty)?$ ]]; then
    pass "same-minute publish: first snapshot name is second-granular and sortable"
  else
    fail "same-minute publish: unexpected first snapshot name '${name_one}'"
  fi
  if [[ "${name_one}" != "${name_two}" ]]; then
    pass "same-minute publish: collision produced a distinct snapshot"
  else
    fail "same-minute publish: second publish reused '${name_one}'"
  fi
  assert_eq \
    "same-minute publish: collision suffix" \
    "${name_one}-001" \
    "${name_two}"
  if [[ "$(printf '%s\n%s\n' "${name_one}" "${name_two}" | sort | head -n 1)" == "${name_one}" ]]; then
    pass "same-minute publish: names sort chronologically"
  else
    fail "same-minute publish: names do not sort chronologically"
  fi
}

test_client_detection_true_positive() {
  local stub_bin="${tmp_root}/stub-bin"
  local client_out="${tmp_root}/clients-true.out"
  local client_rc=0

  mkdir -p "${stub_bin}"
  make_stub_ps "${stub_bin}/ps"

  STUB_PS_MODE=true \
    PATH="${stub_bin}:${PATH}" \
    "${build_script}" --check-clients > "${client_out}" 2>&1 || client_rc=$?

  assert_eq "client detection true: exit code" 0 "${client_rc}"
  if grep -q '^interactive-clients=running$' "${client_out}" &&
    grep -qxF 'codex resume abc123' "${client_out}"; then
    pass "client detection true: live TUI client is reported"
  else
    fail "client detection true: live TUI client was not reported"
    sed -n '1,40p' "${client_out}" >&2
  fi
  if grep -q 'grep -E codex' "${client_out}"; then
    fail "client detection true: grep artifact leaked into client list"
  else
    pass "client detection true: grep artifact excluded"
  fi
  if grep -q 'build_and_link_codex.sh' "${client_out}"; then
    fail "client detection true: shell artifact leaked into client list"
  else
    pass "client detection true: shell artifact excluded"
  fi
}

test_client_detection_false_positive() {
  local stub_bin="${tmp_root}/stub-bin"
  local client_out="${tmp_root}/clients-false.out"
  local client_rc=0

  mkdir -p "${stub_bin}"
  make_stub_ps "${stub_bin}/ps"

  STUB_PS_MODE=false \
    PATH="${stub_bin}:${PATH}" \
    "${build_script}" --check-clients > "${client_out}" 2>&1 || client_rc=$?

  assert_eq "client detection false: exit code" 0 "${client_rc}"
  if grep -q '^interactive-clients=none$' "${client_out}"; then
    pass "client detection false: no interactive client reported"
  else
    fail "client detection false: expected no interactive client"
    sed -n '1,40p' "${client_out}" >&2
  fi
  if grep -q 'app-server' "${client_out}"; then
    fail "client detection false: app-server process reported as interactive"
  else
    pass "client detection false: app-server process excluded"
  fi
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
test_multiline_last_message_fails_and_rolls_back
test_multiline_last_message_without_trailing_newline_fails
test_token_last_message_passes_and_promotes
test_custom_probe_with_expect_passes
test_same_minute_publishes_use_distinct_snapshots
test_client_detection_true_positive
test_client_detection_false_positive

if ((failures > 0)); then
  printf '%s test(s) failed\n' "${failures}" >&2
  exit 1
fi

printf 'all smoke_test_codex.sh regression tests passed\n'
