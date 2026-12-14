#!/usr/bin/env python3
"""Run the core unit tests with the binary they drive.

`cargo test -p codex-core` alone never builds `codex-code-mode-host`: codex-core
does not depend on that package, so cargo exports no `CARGO_BIN_EXE_*` for it,
and the six code_mode_host tests fail on a missing binary rather than on the
code. This builds the host first, with the same V8 artifact resolution the
package assembler uses (a cached prebuilt archive, or a source build when
V8_FROM_SOURCE is set), then runs the suite.

Replaces: running `cargo test -p codex-core --lib` directly and reading six
"could not locate binary codex-code-mode-host" failures as test failures.

Usage:
    scripts/test_core.py [cargo test arguments]
    just test-core [cargo test arguments]
"""

from __future__ import annotations

import os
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

HOST_PACKAGE = "codex-code-mode-host"
TEST_PACKAGE = "codex-core"
# The suite's own tests spawn deep futures; the justfile uses the same value.
RUST_MIN_STACK = "8388608"


def main(argv: list[str]) -> int:
    codex_rs = REPO_ROOT / "codex-rs"
    env = {
        **os.environ,
        **resolve_codex_v8_cargo_env(TARGET_SPECS[default_target()]),
        "RUST_MIN_STACK": os.environ.get("RUST_MIN_STACK", RUST_MIN_STACK),
    }
    build = ["cargo", "build", "-p", HOST_PACKAGE]
    print("+", " ".join(build), flush=True)
    subprocess.run(build, cwd=codex_rs, env=env, check=True)
    test = ["cargo", "test", "-p", TEST_PACKAGE, "--lib", *argv]
    print("+", " ".join(test), flush=True)
    return subprocess.run(test, cwd=codex_rs, env=env, check=False).returncode


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
