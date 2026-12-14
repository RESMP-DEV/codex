#!/usr/bin/env python3
"""Tests for scripts/test_core.py, the core test runner.

Each case runs in a child process because raising a soft limit past a lowered
hard limit is impossible inside one process.
"""

from __future__ import annotations

import resource
import subprocess
import sys
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent

sys.path.insert(0, str(SCRIPTS))

import test_core  # noqa: E402

MIN_FDS = test_core.MIN_FDS

CHILD = """
import resource, sys
sys.path.insert(0, sys.argv[1])
soft, hard = int(sys.argv[2]), int(sys.argv[3])
resource.setrlimit(resource.RLIMIT_NOFILE, (soft, hard))
import test_core

print("RESULT", test_core.raise_fd_limit())
"""


class RaiseFdLimitTest(unittest.TestCase):
    def hard_limit_for(self, wanted: int) -> int:
        """The hard limit to give the child, or skip when the machine's is lower.

        Raising a hard limit is not permitted, so a child cannot be given a
        hard limit above the one this process already has.
        """
        machine_hard = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
        if machine_hard != resource.RLIM_INFINITY and machine_hard < wanted:
            self.skipTest(f"hard limit {machine_hard} is below {wanted}")
        return wanted

    def run_child(self, soft: int, hard: int) -> tuple[int, str]:
        proc = subprocess.run(
            [sys.executable, "-c", CHILD, str(SCRIPTS), str(soft), str(hard)],
            capture_output=True,
            text=True,
            check=True,
        )
        result = [line for line in proc.stdout.splitlines() if line.startswith("RESULT")]
        self.assertEqual(len(result), 1, proc.stdout + proc.stderr)
        return int(result[0].split()[1]), proc.stderr

    def test_hard_limit_above_the_target_stops_at_the_target(self) -> None:
        current, stderr = self.run_child(256, self.hard_limit_for(12288))
        self.assertEqual(current, MIN_FDS)
        self.assertNotIn("warning", stderr)

    def test_lowered_hard_limit_is_respected_instead_of_crashing(self) -> None:
        # `ulimit -n 4096` in a shell with an unlimited hard limit lowers the
        # hard limit too. The runner used to crash with "current limit exceeds
        # maximum limit" in that state, and a child inherits the lowered limit.
        current, stderr = self.run_child(256, self.hard_limit_for(4096))
        self.assertEqual(current, 4096)
        self.assertNotIn("warning", stderr)

    def test_hard_limit_too_low_for_the_suite_warns(self) -> None:
        # The launchd default (256) leaves the suite short; the runner says so.
        current, stderr = self.run_child(256, self.hard_limit_for(1024))
        self.assertEqual(current, 1024)
        self.assertIn("below", stderr)


if __name__ == "__main__":
    unittest.main()
