#!/usr/bin/env python3
"""Run the core test suites with everything they spawn, and enough file descriptors.

Three things make `cargo test -p codex-core` fail on a clean machine for
reasons that are not the code:

- It never builds the binaries its tests spawn. codex-core does not depend on
  `codex-code-mode-host`, on `test_stdio_server` (a bin of codex-rmcp-client),
  or on the `codex` CLI, so the code-mode, MCP-stdio, and CLI tests fail on a
  missing executable before any assertion runs (hundreds of integration
  failures).
- The harness starts a mock model server per test and opens state databases
  and sockets inside one process. Under a low file-descriptor soft limit (256
  is the launchd default on macOS) it hits EMFILE and most tests then fail at
  setup or time out.
- The code-mode host needs the V8 artifact, which the package assembler knows
  how to fetch or find in its cache.

This script raises the descriptor soft limit toward the hard limit, builds the
helper binaries the chosen suite spawns with the assembler's V8 resolution,
then runs the suite.

Replaces: running `cargo test -p codex-core --lib` or `--test all` directly and
reading missing-binary and TooManyOpenFiles failures as test failures.

Usage:
    scripts/test_core.py [cargo test arguments]           # unit suite
    scripts/test_core.py --integration [arguments]        # the `all` suite
    just test-core [arguments] / just test-core-integration [arguments]
"""

from __future__ import annotations

import os
import resource
import subprocess
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
# The package modules locate the tree through this variable, which the justfile
# exports; set it here so the script also runs on its own.
os.environ.setdefault("CODEX_REPO_ROOT", str(REPO_ROOT))
sys.path.insert(0, str(REPO_ROOT / "scripts"))

from codex_package.targets import TARGET_SPECS, default_target  # noqa: E402
from codex_package.v8 import resolve_codex_v8_cargo_env  # noqa: E402

# (package, binary) pairs the unit suite spawns but cargo does not build for it.
HELPER_BINS = (
    ("codex-code-mode-host", "codex-code-mode-host"),
)
# Only the `all` integration suite spawns these two.
INTEGRATION_HELPER_BINS = (
    ("codex-rmcp-client", "test_stdio_server"),
    ("codex-message-board-mcp", "codex-message-board-mcp"),
    ("codex-cli", "codex"),
)
MIN_FDS = 10240
# Below this the suite hits EMFILE, so say so instead of failing obscurely.
# 256 is the macOS launchd default and is not enough.
ENOUGH_FDS = 2048
# The suite's own tests spawn deep futures; the justfile uses the same value.
RUST_MIN_STACK = "8388608"


def raise_fd_limit() -> int:
    """Raise the descriptor soft limit to the hard limit, up to MIN_FDS.

    Never target more than the hard limit: a caller that already lowered it
    with `ulimit -n` (which lowers the hard limit too when it was unlimited)
    would otherwise crash here with "current limit exceeds maximum limit".
    Returns the limit in effect afterwards.
    """
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    if hard == resource.RLIM_INFINITY:
        target = MIN_FDS
    else:
        target = min(hard, MIN_FDS)
    if soft < target:
        resource.setrlimit(resource.RLIMIT_NOFILE, (target, hard))
    current = resource.getrlimit(resource.RLIMIT_NOFILE)[0]
    if current < ENOUGH_FDS:
        print(
            f"warning: file-descriptor limit is {current}, below {ENOUGH_FDS}; "
            "tests may fail with TooManyOpenFiles",
            file=sys.stderr,
        )
    return current


def cargo_profile_flags(argv: list[str]) -> list[str]:
    """The flags that decide where cargo puts a build.

    A helper binary has to land in the same profile, target and target
    directory as the tests that spawn it, or the suite looks for an executable
    that was never built there. A flag that takes a value but has none is
    forwarded as it is, so cargo reports it instead of the helper being built
    for the default target.
    """
    value_flags = ("--target", "--profile", "--target-dir", "--manifest-path")
    flags: list[str] = []
    index = 0
    while index < len(argv):
        arg = argv[index]
        if arg in value_flags and index + 1 < len(argv):
            flags.extend((arg, argv[index + 1]))
            index += 2
            continue
        if arg == "--release" or arg in value_flags or any(
            arg.startswith(f"{flag}=") for flag in value_flags
        ):
            flags.append(arg)
        index += 1
    return flags


def main(argv: list[str]) -> int:
    integration = "--integration" in argv
    argv = [arg for arg in argv if arg != "--integration"]
    codex_rs = REPO_ROOT / "codex-rs"
    fds = raise_fd_limit()
    env = {
        **os.environ,
        **resolve_codex_v8_cargo_env(TARGET_SPECS[default_target()]),
        "RUST_MIN_STACK": os.environ.get("RUST_MIN_STACK", RUST_MIN_STACK),
    }
    helper_bins = HELPER_BINS + (INTEGRATION_HELPER_BINS if integration else ())
    profile_flags = cargo_profile_flags(argv)
    for package, binary in helper_bins:
        build = ["cargo", "build", "-p", package, "--bin", binary, *profile_flags]
        print(f"+ {' '.join(build)}", flush=True)
        try:
            subprocess.run(build, cwd=codex_rs, env=env, check=True)
        except subprocess.CalledProcessError as err:
            # Report the failed command instead of a traceback from the runner.
            print(
                f"error: helper build failed (exit {err.returncode}): "
                f"{' '.join(build)}",
                file=sys.stderr,
            )
            return err.returncode if err.returncode > 0 else 1
    if integration:
        test = ["cargo", "test", "-p", "codex-core", "--test", "all", *argv]
    else:
        test = ["cargo", "test", "-p", "codex-core", "--lib", *argv]
    print(f"+ {' '.join(test)}  (fd limit {fds})", flush=True)
    return subprocess.run(test, cwd=codex_rs, env=env, check=False).returncode


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
