#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat << 'EOF'
Build the local `codex` release and publish it as a versioned package snapshot.

The app-server daemon only starts from a complete package layout
(codex-package.json, bin/, codex-path/, codex-resources/), so each build is
assembled into an immutable snapshot directory and selected via a `current`
symlink. Rollback = flip `current` back (scripts/smoke_test_codex.sh does this
automatically on smoke failure).

Layout:
  <lib-root>/packages/<yyyymmdd-HHMMSS>-<gitsha>[-dirty][-NNN]/   snapshot package dirs
  <lib-root>/current                        -> packages/<newest snapshot>
  <lib-root>/previous-good                  -> packages/<last smoke-verified snapshot>
  ~/.local/bin/codex                        -> <lib-root>/current/bin/codex

`previous-good` is advanced only by scripts/smoke_test_codex.sh after a
passing round-trip. This script never rewrites or prunes it, so a failed or
unverified publish cannot clobber the rollback target.

Usage:
  scripts/build_and_link_codex.sh [options]

Options:
  --no-build                 Skip cargo release build and only publish/verify.
  --install-path <path>      Install path to update (default: ~/.local/bin/codex).
  --lib-root <path>          Snapshot root (default: ~/.local/lib/resmp/codex).
  --keep-snapshots <count>   Non-protected snapshots to retain (default: 4).
  --refresh-daemon <mode>    Repin the app-server daemon after publishing:
                             auto (default) refresh when no interactive codex
                             client is running, always, or never.
  --snapshot-name-only       Print the snapshot name that would be published
                             and exit without building or changing anything.
  --check-clients            Print detected interactive codex client command
                             lines and exit without building or publishing.
  -h, --help                 Show this help text.

Environment:
  CODEX_LIB_ROOT            Default for --lib-root.
  CODEX_KEEP_SNAPSHOTS      Default for --keep-snapshots.
  CODEX_REFRESH_DAEMON      Default for --refresh-daemon.
EOF
}

do_build=1
install_path="${HOME}/.local/bin/codex"
lib_root="${CODEX_LIB_ROOT:-${HOME}/.local/lib/resmp/codex}"
keep_snapshots="${CODEX_KEEP_SNAPSHOTS:-4}"
refresh_daemon="${CODEX_REFRESH_DAEMON:-auto}"
snapshot_name_only=0
check_clients_only=0

while (($# > 0)); do
  case "$1" in
    --no-build)
      do_build=0
      shift
      ;;
    --snapshot-name-only)
      snapshot_name_only=1
      shift
      ;;
    --check-clients)
      check_clients_only=1
      shift
      ;;
    --refresh-daemon)
      if (($# < 2)); then
        echo "error: --refresh-daemon requires a value" >&2
        exit 1
      fi
      case "$2" in
        auto | always | never) refresh_daemon="$2" ;;
        *)
          echo "error: --refresh-daemon must be auto, always, or never" >&2
          exit 1
          ;;
      esac
      shift 2
      ;;
    --install-path)
      if (($# < 2)); then
        echo "error: --install-path requires a value" >&2
        exit 1
      fi
      install_path="$2"
      shift 2
      ;;
    --lib-root)
      if (($# < 2)); then
        echo "error: --lib-root requires a value" >&2
        exit 1
      fi
      lib_root="$2"
      shift 2
      ;;
    --keep-snapshots)
      if (($# < 2)); then
        echo "error: --keep-snapshots requires a value" >&2
        exit 1
      fi
      keep_snapshots="$2"
      shift 2
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

# --- interactive client detection ----------------------------------------------
#
# Match the executable name reported by `ps -o comm=`, never the command line:
# this script's own path, a grep over `ps`, and the shell running it all have
# "codex" in their arguments, so a command-line match reports shell artifacts
# as clients and blocks publish. Only a process whose executable is codex can
# hold an interactive thread in the shared app-server daemon.
codex_tui_clients_running() {
  local pid comm args
  while IFS=' ' read -r pid comm; do
    [[ -n "${pid}" && -n "${comm}" ]] || continue
    [[ "${comm##*/}" == "codex" ]] || continue
    args="$(ps -p "${pid}" -o args= 2> /dev/null || true)"
    [[ -n "${args}" ]] || continue
    # Non-interactive subcommands do not hold an interactive thread in the
    # shared daemon. Match them as whole words so an ordinary argument cannot
    # create a false positive.
    case " ${args} " in
      *" app-server "* | *" exec "* | *" mcp "* | *" mcp-server "* | *" daemon "* | *" login "* | *" logout "* | *" completion "* | *" features "* | *" debug "* | *" apply "* | *" cloud "* | *" --version "* | *" -V "* | *" -h "* | *" --help "*)
        continue
        ;;
    esac
    printf '%s\n' "${args}"
  done < <(ps -axo pid=,comm= 2> /dev/null || true)
}

if ((check_clients_only)); then
  clients="$(codex_tui_clients_running)"
  if [[ -n "${clients}" ]]; then
    printf 'interactive-clients=running\n%s\n' "${clients}"
  else
    printf 'interactive-clients=none\n'
  fi
  exit 0
fi

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd -- "${script_dir}/.." && pwd)"
codex_rs_dir="${repo_root}/codex-rs"
release_bin="${codex_rs_dir}/target/release/codex"
packages_root="${lib_root}/packages"

# --- choose a collision-free snapshot name -------------------------------------
# Seconds keep same-minute publishes distinct; the zero-padded suffix covers a
# same-second collision and remains lexicographically sortable.
git_sha="$(git -C "${repo_root}" rev-parse --short=8 HEAD 2> /dev/null || echo nogit)"
if [[ -n "$(git -C "${repo_root}" status --porcelain 2> /dev/null | head -1)" ]]; then
  git_sha="${git_sha}-dirty"
fi
snapshot_base="$(date +%Y%m%d-%H%M%S)-${git_sha}"
snapshot_name="${snapshot_base}"
snapshot_dir="${packages_root}/${snapshot_name}"
suffix=0
while [[ -e "${snapshot_dir}" ]]; do
  suffix=$((suffix + 1))
  snapshot_name="$(printf '%s-%03d' "${snapshot_base}" "${suffix}")"
  snapshot_dir="${packages_root}/${snapshot_name}"
done

if ((snapshot_name_only)); then
  printf '%s\n' "${snapshot_name}"
  exit 0
fi

if ((do_build)); then
  echo "Building optimized codex binary..."
  (
    cd "${codex_rs_dir}"
    cargo build -p codex-cli --release
  )
fi

if [[ ! -x "${release_bin}" ]]; then
  echo "error: release binary missing or not executable: ${release_bin}" >&2
  exit 1
fi

mkdir -p "$(dirname "${install_path}")" "${packages_root}"

# --- assemble the snapshot package ---------------------------------------------
package_args=(
  --package-dir "${snapshot_dir}"
  --entrypoint-bin "${release_bin}"
  --force
)
host_path="$(dirname "${install_path}")/codex-code-mode-host"
if [[ -x "${host_path}" ]]; then
  package_args+=(--code-mode-host-bin "${host_path}")
fi
if command -v rg > /dev/null 2>&1; then
  package_args+=(--rg-bin "$(command -v rg)")
fi
echo "Assembling snapshot package ${snapshot_name}..."
(
  cd "${repo_root}"
  CODEX_REPO_ROOT="${repo_root}" python3 scripts/build_codex_package.py "${package_args[@]}"
)

package_bin="${snapshot_dir}/bin/codex"
if [[ ! -x "${package_bin}" ]]; then
  echo "error: packaged binary missing or not executable: ${package_bin}" >&2
  exit 1
fi

release_sha="$(shasum -a 256 "${release_bin}" | awk '{print $1}')"
package_sha="$(shasum -a 256 "${package_bin}" | awk '{print $1}')"
if [[ "${release_sha}" != "${package_sha}" ]]; then
  echo "error: packaged binary checksum does not match release binary" >&2
  exit 1
fi

# --- select the snapshot ---------------------------------------------------------
# Flip `current`. Do not touch previous-good: it is the last smoke-verified
# snapshot and is advanced only by scripts/smoke_test_codex.sh after a passing
# probe. Advancing it here would let a failed publish clobber the rollback
# target. Relative link targets keep the tree movable.
previous_target=""
if [[ -L "${lib_root}/current" ]]; then
  previous_target="$(basename "$(readlink "${lib_root}/current")")"
fi
previous_good_target=""
previous_good_resolved=1
if [[ -L "${lib_root}/previous-good" ]]; then
  previous_good_target="$(basename "$(readlink "${lib_root}/previous-good")")"
  if [[ -z "${previous_good_target}" || "${previous_good_target}" == "." ]]; then
    previous_good_target=""
    previous_good_resolved=0
  fi
fi
ln -sfn "packages/${snapshot_name}" "${lib_root}/current"

ln -sfn "${lib_root}/current/bin/codex" "${install_path}"

install_sha="$(shasum -a 256 "${install_path}" | awk '{print $1}')"
if [[ "${release_sha}" != "${install_sha}" ]]; then
  echo "error: linked binary checksum does not match release binary" >&2
  exit 1
fi

echo "Install path: ${install_path}"
echo "Linked to: $(readlink "${install_path}")"
echo "Snapshot: ${snapshot_name}"

# --- prune old snapshots -----------------------------------------------------------
# Keep the newest `keep_snapshots` non-protected snapshots. The new snapshot,
# the outgoing current, and the previous-good target are always retained
# (rollback safety). Never prune when previous-good cannot be resolved.
if ((previous_good_resolved == 0)); then
  echo "warning: could not resolve previous-good target; skipping snapshot prune" >&2
else
  kept=0
  while IFS= read -r snap; do
    [[ -n "${snap}" ]] || continue
    if [[ "${snap}" == "${snapshot_name}" ||
      "${snap}" == "${previous_target}" ||
      "${snap}" == "${previous_good_target}" ]]; then
      continue
    fi
    kept=$((kept + 1))
    if ((kept > keep_snapshots)); then
      rm -rf "${packages_root:?}/${snap}"
      echo "Pruned old snapshot: ${snap}"
    fi
  done < <(find "${packages_root}" -mindepth 1 -maxdepth 1 -type d -exec basename {} \; | sort -r)
fi

# --- code-mode host skew check ------------------------------------------------
# cargo build -p codex-cli does not compile codex-code-mode-host (it needs the
# V8 ptrcomp_sandbox artifacts), so a daily rebuild silently leaves a stale host
# in place. A host older than the codex binary breaks the TUI tool bridge with
# "failed to decode code-mode IPC frame: missing field ..." errors.
if [[ ! -x "${host_path}" ]]; then
  echo "warning: no codex-code-mode-host beside the install path; the code-mode tool bridge will be unavailable." >&2
elif [[ "${host_path}" -ot "${release_bin}" ]]; then
  echo "warning: ${host_path} predates the freshly built codex binary." >&2
  echo "warning: a stale host breaks the tool bridge via IPC frame decode errors." >&2
  echo "warning: rebuild it (cargo build -p codex-code-mode-host --release, V8 artifacts via scripts/codex_package/v8.py)" >&2
  echo "warning: or install the official host from the matching openai/codex release (codex-code-mode-host-aarch64-apple-darwin.tar.gz)." >&2
fi
echo "Release SHA: ${release_sha}"

# --- daemon refresh --------------------------------------------------------------
# The running daemon keeps its own pinned copy under CODEX_HOME and does not
# follow the invoking CLI, so a publish without a daemon refresh silently leaves
# every resume attaching to the previous build. Refresh by default, but never
# while an interactive codex client could be interrupted mid-turn: the update
# restarts the daemon, which drops attached TUI/resume sessions.
# Non-TUI commands (app-server, exec, mcp, daemon lifecycle) are excluded from
# the client check; they do not hold interactive threads in the shared server.
if [[ -e "${HOME}/.codex/packages/app-server-daemon/current" ]]; then
  case "${refresh_daemon}" in
    never)
      echo "note: daemon refresh skipped (--refresh-daemon never); run '${install_path} app-server daemon update --from-cli --yes' manually." >&2
      ;;
    always | auto)
      clients=""
      if [[ "${refresh_daemon}" == "auto" ]]; then
        clients="$(codex_tui_clients_running)"
      fi
      if [[ -n "${clients}" ]]; then
        echo "note: interactive codex clients are attached; daemon refresh deferred to avoid interrupting them:" >&2
        printf '%s\n' "${clients}" >&2
        echo "note: rerun this script later or pass --refresh-daemon always to force." >&2
      else
        echo "Repointing the app-server daemon to ${snapshot_name}..." >&2
        if "${install_path}" app-server daemon update --from-cli --yes > /dev/null 2>&1; then
          echo "Daemon refreshed to this snapshot." >&2
        else
          echo "warning: daemon refresh failed; run '${install_path} app-server daemon update --from-cli --yes' manually." >&2
        fi
      fi
      ;;
  esac
fi

if command -v codex > /dev/null 2>&1; then
  command_path="$(command -v codex)"
  command_sha="$(shasum -a 256 "${command_path}" | awk '{print $1}')"
  echo "command -v codex: ${command_path}"
  if [[ "${command_sha}" == "${release_sha}" ]]; then
    echo "Resolved command matches the new release binary."
  else
    echo "warning: resolved command does not match the new release binary." >&2
    echo "warning: adjust PATH if you want this install path to take precedence." >&2
  fi
  codex --version
fi
