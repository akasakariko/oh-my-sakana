"""Offline input-provenance tests; these do not substitute for native diagnostics CI."""
import hashlib
import io
import os
from pathlib import Path
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch
from types import SimpleNamespace

import crps_archive
import provision_crps_fixture as provision
from ruby import build as prism


def archive(member, content, mode):
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode=mode) as tar:
        info = tarfile.TarInfo(member)
        info.size = len(content)
        tar.addfile(info, io.BytesIO(content))
    return out.getvalue()


def digest(data):
    return hashlib.sha256(data).hexdigest()


class ArchiveProvenance(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.out = self.root / "out"
        self.go = self.root / "sdk/bin/go"
        self.go.parent.mkdir(parents=True)
        self.go.touch()  # selected_go checks the path; no compiler is executed.
        self.items = provision.plan("linux-x86_64")
        self.src = b"static int prism_fixture(void) { return 7; }"
        self.archives = {
            "mago": archive(self.items["mago"]["member"], b"mago fixture", "w:gz"),
            "shuck": archive(self.items["shuck"]["member"], b"shuck fixture", "w:xz"),
            "ruby-prism": archive("data.tar.gz", archive("src/fixture.c", self.src, "w:gz"), "w"),
        }
        for name, content in self.archives.items():
            self.items[name]["sha256"] = digest(content)
            self.input(name).write_bytes(content)

    def input(self, name):
        return self.root / self.items[name]["filename"]

    def check_build_inputs_after_name_removed(self, *, standalone):
        opened, compiled, destinations = [], [], []
        read = crps_archive._read_snapshot

        def snapshot(path):
            data = read(path)
            # Deterministically retire the fixture name. A later pathname read
            # is a test failure; extraction must use its own immutable bytes.
            Path(path).unlink()
            opened.append(path)
            return data

        def record_command(argv, **_kwargs):
            if argv[0] == "/usr/bin/cc":
                compiled.append(Path(argv[argv.index("-c") + 1]).read_bytes())
            elif argv[1] == "build":
                destinations.append(Path(argv[argv.index("-o") + 1]))

        with patch.object(crps_archive, "_read_snapshot", side_effect=snapshot), \
                patch.object(prism, "DIGEST", self.items["ruby-prism"]["sha256"]), \
                patch.object(subprocess, "run", side_effect=record_command):
            if standalone:
                prism.build(self.input("ruby-prism"), self.out, self.go)
                self.assertEqual(opened, [self.input("ruby-prism")])
            else:
                # A caller may choose a relative staging path. Go receives an
                # absolute output, since the compiler runs in the peer cwd.
                provision.stage(self.items, self.root, Path(os.path.relpath(self.out)), self.go)
                self.assertCountEqual(opened, [self.input(name) for name in self.items])
                for name in ("mago", "shuck"):
                    self.assertEqual((self.out / name).read_bytes(), (name + " fixture").encode())
                    self.assertEqual(stat.S_IMODE((self.out / name).stat().st_mode), 0o755)
                self.assertEqual(stat.S_IMODE(self.out.stat().st_mode), 0o700)
        self.assertEqual(compiled, [self.src])
        self.assertEqual(destinations, [self.out if standalone else self.out / "oms-ruby-prism"])

    def test_stage_extracts_only_admitted_snapshots(self):
        self.check_build_inputs_after_name_removed(standalone=False)

    def test_standalone_prism_extracts_only_admitted_snapshot(self):
        self.check_build_inputs_after_name_removed(standalone=True)

    def test_bad_digest_in_each_lane_rejected_before_any_outputs_or_compiler(self):
        for name in self.items:
            with self.subTest(name=name), patch.dict(self.items[name], sha256="0" * 64), \
                    patch.object(subprocess, "run") as run:
                with self.assertRaisesRegex(ValueError, "digest mismatch"):
                    provision.stage(self.items, self.root, self.out, self.go)
                run.assert_not_called()
                self.assertFalse(self.out.exists())

    def test_standalone_prism_cli_rejects_wrong_gem_before_build(self):
        result = subprocess.run([sys.executable, "-B", str(Path(prism.__file__)),
                                 str(self.input("ruby-prism")), str(self.out),
                                 "--go", str(self.go)], capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("archive digest mismatch", result.stderr)
        self.assertFalse(self.out.exists())

    def test_exact_byte_ceiling_on_disk_and_in_memory(self):
        path = self.root / "size-fixture"
        with patch.object(crps_archive, "MAX_ARCHIVE_BYTES", 8):
            for data in (b"", b"a" * 8, b"a" * 9):
                path.write_bytes(data)
                for src in (path, data):
                    with self.subTest(length=len(data), form=type(src).__name__):
                        if len(data) == 8:
                            self.assertEqual(crps_archive.verified_archive(src, digest(data)), data)
                        else:
                            with self.assertRaisesRegex(ValueError, "bounded regular archive"):
                                crps_archive.verified_archive(src, digest(data))

    def test_inconsistent_file_length_is_rejected(self):
        path = self.root / "length-fixture"
        path.write_bytes(b"1234")
        for measured_size in (3, 5):
            # Deterministic metadata-only fixture: exercise overflow/short reads
            # without any concurrent modification of a real archive.
            with self.subTest(measured_size=measured_size), \
                    patch.object(os, "fstat", return_value=SimpleNamespace(
                        st_mode=stat.S_IFREG, st_size=measured_size)), \
                    self.assertRaisesRegex(ValueError, "length changed"):
                crps_archive.verified_archive(path, digest(b"1234"))

    def test_rejects_nonregular_archive(self):
        fifo = self.root / "nonregular"
        os.mkfifo(fifo)
        with self.assertRaisesRegex(ValueError, "bounded regular archive"):
            crps_archive.verified_archive(fifo, digest(b""))

    def test_native_member_validation_remains_in_force(self):
        # Valid container and checksum, but a zero-byte native binary is not an admissible member.
        empty = archive(self.items["mago"]["member"], b"", "w:gz")
        self.input("mago").write_bytes(empty)
        self.items["mago"]["sha256"] = digest(empty)
        with self.assertRaisesRegex(ValueError, "unexpected native archive entry"):
            provision.stage(self.items, self.root, self.out, self.go)
        self.assertFalse((self.out / "mago").exists())


if __name__ == "__main__":
    unittest.main()
