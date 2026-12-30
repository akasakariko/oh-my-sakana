"""Validation of CI staging only; these tests do not count as native LSP passes."""
import hashlib
import io
import os
import subprocess
import sys
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import ci_native_lsp as ci


class Fixtures(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="oms-ci-inventory-")
        self.addCleanup(self.scratch.cleanup)
        self.stage = Path(self.scratch.name)
        self.root = self.stage / "set/opt/oms/diagnostics"
        self.root.mkdir(parents=True)
        self.name = "peer/1/bin/helper"

    def write(self, rel, data):
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        return path

    def inventory(self, *names):
        return ci.inventory(self.stage, {"set": set(names)})

    def test_precise_inventory_accepts_only_the_one_zero_length_marker(self):
        p = self.write(self.name, b"native bytes")
        empty = self.write(ci.MARKER, b"")
        self.assertEqual({self.name:p, ci.MARKER:empty}, self.inventory(self.name, ci.MARKER))
        p.write_bytes(b"")
        with self.assertRaises(ValueError):
            self.inventory(self.name, ci.MARKER)
        p.write_bytes(b"a")
        empty.write_bytes(b"context")
        with self.assertRaises(ValueError):
            self.inventory(self.name, ci.MARKER)

    def test_no_additional_file_or_directory_and_no_missing_member(self):
        self.write(self.name, b"a")
        with self.assertRaises(ValueError):
            self.inventory(self.name, "peer/1/missing")
        extra = self.write("peer/1/preferences.json", b"{}")
        with self.assertRaises(ValueError):
            self.inventory(self.name)
        extra.unlink()
        (self.root/"peer/2").mkdir()
        with self.assertRaises(ValueError):
            self.inventory(self.name)

    def test_only_single_link_ordinary_files_and_real_directories(self):
        p = self.write(self.name, b"helper")
        foreign = self.stage/"elsewhere"
        os.link(p, foreign)
        with self.assertRaises(ValueError):
            self.inventory(self.name)
        p.unlink()
        p.symlink_to(foreign)
        with self.assertRaises(ValueError):
            self.inventory(self.name)
        p.unlink()
        p.parent.rmdir()
        p.parent.symlink_to(self.stage, target_is_directory=True)
        with self.assertRaises(RuntimeError):
            self.inventory(self.name)

    def test_only_canonical_relative_filenames(self):
        for bad in ("../some", ".hidden", "/elsewhere/file", "dir//file", "dir/./file", "a/../b",
                    "name\n", "-strange", "dir/with space", ""):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                ci.check_relative(bad)
        self.assertEqual("a/1.0/lib-test_c++.so", ci.check_relative("a/1.0/lib-test_c++.so"))

    def test_shared_digest_is_exact_size_and_never_chases_growth(self):
        class Stream(io.BytesIO):
            def __init__(self, payload):
                super().__init__(payload)
                self.requests = []
            def read(self, n=-1):
                self.requests.append(n)
                if n < 0 or n > 1024**2:
                    raise AssertionError("unbounded read")
                return super().read(n)

        for data, expected in [(b"", 0), (b"safe", 4), (b"x"*(1024**2+17), 1024**2+17)]:
            with self.subTest(expected=expected):
                stream = Stream(data)
                self.assertEqual(ci.digest(stream, expected), hashlib.sha256(data).digest())
                self.assertEqual(stream.requests[-1], 1)
        overflow = Stream(b"abcde" + b"padding" * 4096)
        with self.assertRaisesRegex(ValueError, "grew"):
            ci.digest(overflow, 4)
        self.assertEqual((overflow.tell(), overflow.requests), (5, [4, 1]))
        short = Stream(b"x")
        with self.assertRaisesRegex(ValueError, "length changed"):
            ci.digest(short, 4)
        invalid = Stream(b"")
        for size in [-1, 1024**3+1, True]:
            with self.assertRaises(ValueError): ci.digest(invalid,size)
        self.assertEqual(invalid.requests, [])

    @unittest.skipUnless(sys.platform == "linux", "Linux sealed handoff")
    def test_clean_and_growing_runner_source_cannot_change_install_input(self):
        path = self.write(self.name, b"approved bytes")
        with path.open("rb", buffering=0) as source:
            with ci.sealed_input(source, 14) as (payload, digest):
                path.write_bytes(b"changed later!")
                installed = self.stage / "unprivileged-installed-fixture"
                subprocess.run(["/usr/bin/install","-T","-m","0444","--","/dev/stdin",str(installed)],stdin=payload,check=True)
                self.assertEqual(installed.read_bytes(),b"approved bytes")
                payload.seek(0)
                self.assertEqual(payload.read(14), b"approved bytes")
                self.assertEqual(digest, hashlib.sha256(b"approved bytes").digest())
                with self.assertRaises(OSError):
                    os.write(payload.fileno(), b"x")
                with self.assertRaises(OSError):
                    os.ftruncate(payload.fileno(), 0)
        with path.open("rb", buffering=0) as source:
            with self.assertRaisesRegex(ValueError, "grew"), ci.sealed_input(source, 4):
                self.fail("oversized input reached the installer")

    def test_install_is_not_an_ordinary_project_command(self):
        with patch.dict(os.environ, {}, clear=True), self.assertRaises(RuntimeError):
            ci.check_host()
        # Even an explicit CI=true does not authorize a self-hosted install.
        with patch.dict(os.environ, {"GITHUB_ACTIONS":"true", "CI":"true", "RUNNER_OS":"Linux",
                                     "RUNNER_ARCH":"X64", "OMS_CI_RUNNER_ENVIRONMENT":"self-hosted"},
                        clear=True), self.assertRaises(RuntimeError):
            ci.check_host()


if __name__ == "__main__":
    unittest.main()
