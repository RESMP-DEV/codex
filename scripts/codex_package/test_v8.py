"""Exercise Cargo V8 selection in the package builder."""

import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from codex_package import dotslash
from codex_package.v8 import cargo_v8_env

GNU = "x86_64-unknown-linux-gnu"
PAIR = {
    "RUSTY_V8_ARCHIVE": "/path with spaces/v8.a",
    "RUSTY_V8_SRC_BINDING_PATH": "/path with spaces/binding.rs",
}
PAIR_WITH_DIGEST = {**PAIR, "RUSTY_V8_ARCHIVE_SHA256": "f" * 64}


class V8PackageTest(unittest.TestCase):
    def test_native_and_explicit_inputs_bypass_bazel(self):
        for override in ({"V8_FROM_SOURCE": "1"}, PAIR, PAIR_WITH_DIGEST):
            with (
                self.subTest(override=override),
                patch.dict(os.environ, override, clear=True),
            ):
                self.assertEqual(cargo_v8_env(GNU), {})

    def test_partial_override_or_skipped_archive_fails_before_build(self):
        for key in (
            "RUSTY_V8_ARCHIVE",
            "RUSTY_V8_SRC_BINDING_PATH",
            "RUSTY_V8_SKIP_DOWNLOAD",
        ):
            with (
                self.subTest(key=key),
                self.assertRaisesRegex(RuntimeError, key),
                patch.dict(os.environ, {key: "1"}, clear=True),
            ):
                cargo_v8_env(GNU)


class DotslashCacheRootTest(unittest.TestCase):
    """The fetched-tool cache must be reachable from a launchd build."""

    def test_explicit_root_wins(self) -> None:
        with patch.dict(
            "os.environ",
            {
                "CODEX_PACKAGE_CACHE_ROOT": "/explicit",
                "ALPHAHENG_CACHE_ROOT": "/machine",
            },
            clear=True,
        ):
            self.assertEqual(dotslash.default_cache_root(), Path("/explicit"))

    def test_machine_cache_root_is_used_when_set(self) -> None:
        # A launchd job has no session environment; with the machine root set
        # it finds the same cache a shell build filled.
        with patch.dict("os.environ", {"ALPHAHENG_CACHE_ROOT": "/machine"}, clear=True):
            self.assertEqual(
                dotslash.default_cache_root(), Path("/machine") / "codex-package"
            )

    def test_temp_directory_is_the_last_resort(self) -> None:
        with patch.dict("os.environ", {}, clear=True):
            self.assertEqual(
                dotslash.default_cache_root(),
                Path(tempfile.gettempdir()) / "codex-package",
            )

    def test_empty_values_fall_through_to_the_next_priority(self) -> None:
        # A variable that is set but empty must not win: an empty path
        # resolves to the working directory.
        with patch.dict(
            "os.environ",
            {"CODEX_PACKAGE_CACHE_ROOT": "   ", "ALPHAHENG_CACHE_ROOT": "/machine"},
            clear=True,
        ):
            self.assertEqual(
                dotslash.default_cache_root(), Path("/machine") / "codex-package"
            )

    def test_empty_string_falls_through(self) -> None:
        # Set to the empty string, as launchd exports it: the next priority wins.
        with patch.dict(
            "os.environ",
            {"CODEX_PACKAGE_CACHE_ROOT": "", "ALPHAHENG_CACHE_ROOT": "/machine"},
            clear=True,
        ):
            self.assertEqual(
                dotslash.default_cache_root(), Path("/machine") / "codex-package"
            )


if __name__ == "__main__":
    unittest.main()
