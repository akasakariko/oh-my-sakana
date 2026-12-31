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
from contextlib import ExitStack, redirect_stdout
import ast
import re
import stat
from types import SimpleNamespace

import ci_native_lsp as ci
import ci_prepare_linux_fixture_root as fixture_root
import ci_run_linux_native_lanes as lanes
import oms_missing_preflight as preflight


def directory_stat(mode, ino, uid=0, gid=0, kind=stat.S_IFDIR):
    return SimpleNamespace(st_dev=1, st_ino=ino, st_mode=kind | mode,
                           st_uid=uid, st_gid=gid)


class RootFixture:
    """Fake metadata and command only. Never change the test machine's /opt."""
    def __init__(self):
        root, opt = directory_stat(0o755, 1), directory_stat(0o777, 2)
        self.names = {Path("/"): root, Path("/opt"): opt}
        self.held = {30: root, 31: opt}
        self.alias = None
        self.package = [FileNotFoundError(), FileNotFoundError()]
        self.mode_after = 0o755
        self.after = lambda: None
        self.stack = ExitStack()

    def __enter__(self):
        self.stack.__enter__()
        def change_mode(*_args, **_kwargs):
            secure = directory_stat(self.mode_after, 2)
            self.names[Path("/opt")] = self.held[31] = secure
            self.after()
        self.host = self.stack.enter_context(patch.object(fixture_root, "runner_indicators",
            return_value={"RUNNER_OS": "Linux", "RUNNER_ARCH": "X64"}))
        self.open = self.stack.enter_context(patch.object(os, "open", side_effect=[30, 31]))
        self.close = self.stack.enter_context(patch.object(os, "close"))
        self.stack.enter_context(patch.object(os, "fstat", side_effect=lambda fd: self.held[fd]))
        self.stack.enter_context(patch.object(Path, "lstat", lambda path: self.names[path]))
        self.stack.enter_context(patch.object(Path, "resolve",
            lambda path, **kw: self.alias if path == Path("/opt") and self.alias else path))
        self.stat = self.stack.enter_context(patch.object(os, "stat", side_effect=self.package))
        self.run = self.stack.enter_context(patch.object(subprocess, "run", side_effect=change_mode))
        self.stack.enter_context(redirect_stdout(io.StringIO()))
        return self

    def __exit__(self, *args):
        return self.stack.__exit__(*args)


class FixtureRoot(unittest.TestCase):
    def test_unmodified_installer_rejects_insecure_opt(self):
        root, loose, secure = (directory_stat(0o755,1), directory_stat(0o777,2),
                               directory_stat(0o755,2))
        for info in (loose,secure):
            with patch.object(Path,"lstat",lambda path: root if path == Path("/") else info), \
                    patch.object(os.path,"lexists",return_value=False), patch.object(subprocess,"run") as elevated:
                if info is loose:
                    with self.assertRaises(RuntimeError):
                        ci.fresh_prefix()
                else:
                    ci.fresh_prefix()
                elevated.assert_not_called()

    def test_hosted_only_and_nonroot_before_any_filesystem_or_sudo(self):
        expected = {"GITHUB_ACTIONS":"true", "CI":"true", "RUNNER_OS":"Linux",
                    "RUNNER_ARCH":"X64", "OMS_CI_RUNNER_ENVIRONMENT":"github-hosted"}
        with patch.object(sys, "platform", "linux"), patch("platform.machine", return_value="x86_64"):
            for key in expected:
                with patch.dict(os.environ, {**expected, key:"bad"}, clear=True), \
                        patch.object(os,"geteuid",return_value=1000), patch.object(os,"open") as opened, \
                        patch.object(subprocess,"run") as elevated, self.assertRaises(RuntimeError):
                    fixture_root.prepare()
                opened.assert_not_called()
                elevated.assert_not_called()
            with patch.dict(os.environ, expected, clear=True), patch.object(os,"geteuid",return_value=0), \
                    patch.object(os,"open") as opened, self.assertRaises(RuntimeError):
                fixture_root.prepare()
            opened.assert_not_called()
        with RootFixture() as fake:
            fake.host.return_value = {"RUNNER_OS":"macOS", "RUNNER_ARCH":"ARM64"}
            with self.assertRaises(RuntimeError):
                fixture_root.prepare()
            fake.open.assert_not_called()
            fake.run.assert_not_called()

    @unittest.skipUnless(sys.platform == "linux", "Linux descriptor flags")
    def test_only_known_mode_changes_one_fixed_directory_and_0755_is_noop(self):
        with RootFixture() as fake:
            fixture_root.prepare()
            fake.run.assert_called_once_with(
                ["/usr/bin/sudo", "-n", "/usr/bin/chmod", "0755", "--", "/opt"],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, check=True)
            flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
            self.assertEqual([((Path("/"),flags),{}), (("opt",flags),{"dir_fd":30})],
                             fake.open.call_args_list)
            self.assertEqual([((31,),{}), ((30,),{})], fake.close.call_args_list)
            self.assertEqual([(("oms",),{"dir_fd":31,"follow_symlinks":False})]*2,
                             fake.stat.call_args_list)
        with RootFixture() as fake:
            fake.names[Path("/opt")] = fake.held[31] = directory_stat(0o755,2)
            fixture_root.prepare()
            fake.run.assert_not_called()

    @unittest.skipUnless(sys.platform == "linux", "Linux descriptor flags")
    def test_reject_unknown_modes_owners_links_aliases_and_existing_packages(self):
        cases = [
            directory_stat(0o775,2), directory_stat(0o1777,2),
            directory_stat(0o777,2,uid=1000), directory_stat(0o777,2,gid=1000),
            directory_stat(0o777,2,kind=stat.S_IFLNK), directory_stat(0o777,2,kind=stat.S_IFREG),
        ]
        for bad in cases:
            with self.subTest(mode=bad.st_mode, uid=bad.st_uid, gid=bad.st_gid), RootFixture() as fake:
                fake.names[Path("/opt")] = fake.held[31] = bad
                with self.assertRaises(RuntimeError):
                    fixture_root.prepare()
                fake.run.assert_not_called()
        for change in (
            lambda f: setattr(f,"alias", Path("/somewhere")),
            lambda f: f.names.__setitem__(Path("/"), directory_stat(0o777,1)),
            lambda f: f.held.__setitem__(31, directory_stat(0o777,3)),
            lambda f: setattr(f.stat,"side_effect", [directory_stat(0o755,5)]),
            lambda f: setattr(f.stat,"side_effect", [directory_stat(0o777,5,kind=stat.S_IFLNK)]),
            lambda f: setattr(f.stat,"side_effect", [PermissionError()]),
            lambda f: setattr(f.open,"side_effect", [30, FileNotFoundError()]),
        ):
            with RootFixture() as fake:
                change(fake)
                with self.assertRaises((RuntimeError,OSError)):
                    fixture_root.prepare()
                fake.run.assert_not_called()

    @unittest.skipUnless(sys.platform == "linux", "Linux descriptor flags")
    def test_reject_failed_postconditions_or_elevation_without_retry(self):
        for change in (
            lambda f: setattr(f,"mode_after",0o777),
            lambda f: setattr(f,"after",lambda: f.names.__setitem__(Path("/opt"),directory_stat(0o755,3))),
            lambda f: setattr(f,"after",lambda: f.held.__setitem__(30,directory_stat(0o755,4))),
            lambda f: setattr(f,"after",lambda: f.names.__setitem__(Path("/opt"),directory_stat(0o755,2,uid=1000))),
            lambda f: setattr(f.stat,"side_effect",[FileNotFoundError(),directory_stat(0o755,3)]),
            lambda f: setattr(f.run,"side_effect",subprocess.CalledProcessError(1,"fixed chmod")),
        ):
            with RootFixture() as fake:
                change(fake)
                with self.assertRaises((RuntimeError,OSError,subprocess.SubprocessError)):
                    fixture_root.prepare()
                self.assertEqual(fake.run.call_count,1)


class NativeGates(unittest.TestCase):
    def test_all_original_lanes_are_mandatory_even_after_independent_failure(self):
        binary = Path("/fixed/oms")
        expected = [("oms_crps_smoke.py", ("--lane",lang)) for lang in ("cpp","php","ruby","shell")]
        expected += [("oms_rust_web_go_cases.py", (lang,)) for lang in
                     ("rust","python","javascript","typescript","javascriptreact","typescriptreact","go")]
        expected += [("oms_jvm_swift_cases.py", (lang,)) for lang in ("java","kotlin","csharp","swift")]
        expected += [("oms_compiler_phases.py", (lang,)) for lang in ("go","java","kotlin","csharp","swift")]
        self.assertEqual(len(expected),20)
        for failure in [None,*range(20)]:
            outputs = [SimpleNamespace(returncode=int(i==failure)) for i in range(20)]
            with patch.object(subprocess,"run",side_effect=outputs) as called, redirect_stdout(io.StringIO()):
                self.assertEqual(lanes.run(binary), failure is not None)
            self.assertEqual(called.call_count,20)
            for call,(script,flags) in zip(called.call_args_list,expected):
                self.assertEqual(call.args[0], [sys.executable,"-Bu",str(lanes.HERE/script),str(binary),*flags])
                self.assertEqual(call.kwargs,{"check":False})
        with patch.object(subprocess,"run",
                          side_effect=[OSError(),*[SimpleNamespace(returncode=0)]*19]) as called, \
                redirect_stdout(io.StringIO()):
            self.assertTrue(lanes.run(binary))
        self.assertEqual(called.call_count,20)

    def test_workflow_prerequisites_and_job_failure_truth_table(self):
        # Interpret only the fixed boolean grammar used by this workflow, no
        # execution of workflow code or third-party YAML dependency.
        content = (ci.REPO / ".github/workflows/rust_codehealth.yml").read_text()
        steps = {}
        for block in re.split(r"(?m)^    - name: ",content)[1:]:
            match = re.search(r"(?m)^      id: (native_diag_\w+)\s*$",block)
            if match:
                ident = match.group(1)
                self.assertNotIn("continue-on-error:",block)
                steps[ident] = block
        ids = ["native_diag_"+name for name in ("host","c","root","missing","stage","languages")]
        self.assertEqual(list(steps),ids)
        def condition(ident,cli,cancelled,outcomes,job_failed):
            value = re.search(r"(?m)^      if: (.+)$",steps[ident]).group(1)
            if value == "matrix.dir == 'cli'":
                return cli and not cancelled and not job_failed
            self.assertTrue(value.startswith("${{ !cancelled()") and value.endswith(" }}"))
            value = value[3:-2].replace("!cancelled()",str(not cancelled))
            value = value.replace("matrix.dir == 'cli'",str(cli))
            value = re.sub(r"steps\.(native_diag_\w+)\.outcome == '(success|failure)'",
                           lambda m: str(outcomes.get(m.group(1))==m.group(2)),value)
            value = value.replace("&&","and").replace("||","or").strip()
            def boolean(node):
                if isinstance(node,ast.Constant) and type(node.value) is bool:
                    return node.value
                if isinstance(node,ast.BoolOp) and isinstance(node.op,(ast.And,ast.Or)):
                    values = [boolean(v) for v in node.values]
                    return all(values) if isinstance(node.op, ast.And) else any(values)
                raise AssertionError("unexpected workflow expression")
            return boolean(ast.parse(value, mode="eval").body)
        def simulate(failed=(),cancel_before=None,cli=True,prior_failed=False):
            outcomes = {}
            job_failed = prior_failed
            for ident in ids:
                cancelled = cancel_before is not None and ids.index(ident)>=ids.index(cancel_before)
                if condition(ident,cli,cancelled,outcomes,job_failed):
                    outcomes[ident] = "failure" if ident in failed else "success"
                    job_failed |= ident in failed
                else:
                    outcomes[ident] = "skipped"
            return [i for i in ids if outcomes[i]!="skipped"], job_failed
        h,c,r,m,s,l = ids
        self.assertEqual(simulate(), (ids,False))
        self.assertEqual(simulate(cli=False), ([],False))
        self.assertEqual(simulate(prior_failed=True), ([],True))
        self.assertEqual(simulate([h]), ([h],True))
        self.assertEqual(simulate([c]), (ids,True))
        self.assertEqual(simulate([r]), ([h,c,r],True))
        self.assertEqual(simulate([m]), (ids,True))
        self.assertEqual(simulate([s]), ([h,c,r,m,s],True))
        self.assertEqual(simulate([l]), (ids,True))
        for i,ident in enumerate(ids):
            with self.subTest(cancel_before=ident):
                self.assertEqual(simulate(cancel_before=ident),(ids[:i],False))
        self.assertFalse(condition(s,True,False,{r:"success",m:"skipped"},False))
        self.assertFalse(condition(s,True,False,{r:"success",m:"cancelled"},False))
        self.assertFalse(condition(l,True,False,{s:"skipped"},False))


class MissingPreflight(unittest.TestCase):
    def test_only_one_exact_missing_record_is_actionable(self):
        expected = ("[LSP diagnostics unavailable: python: installed language server unavailable "
                    "(not installed in a supported system location); edit kept]")
        written = "wrote 6 bytes to missing.py"
        receipt = written + "\n" + expected
        truncated = "[LSP: additional files not checked (per-edit limit)]"
        for entry in (receipt, written + "\r\n\r\n" + expected + "\r\n"):
            preflight.require_missing(entry)
        for reply, reason in [
            ("private text", "no-diagnostic-record"),
            (expected, "other-or-conflicting-diagnostic"),
            (expected + "\n" + written, "other-or-conflicting-diagnostic"),
            ("wrote 5 bytes to missing.py\n" + expected, "other-or-conflicting-diagnostic"),
            ("wrote 6 bytes to other.py\n" + expected, "other-or-conflicting-diagnostic"),
            (receipt + "\n" + expected, "other-or-conflicting-diagnostic"),
            (receipt + "\nno errors, no warnings, diagnostic clean, checks complete",
             "other-or-conflicting-diagnostic"),
            (written + "\n" + truncated + "\n" + expected, "other-or-conflicting-diagnostic"),
            (receipt + "\n" + truncated, "other-or-conflicting-diagnostic"),
            ("no errors\n" + receipt, "other-or-conflicting-diagnostic"),
            (receipt + "\nsudo apt install", "other-or-conflicting-diagnostic"),
            ("source-echo: " + expected, "no-diagnostic-record"),
            (receipt + "\nInstall Now", "unexpected-install-action"),
            ("[LSP diagnostics unavailable: language server timed out; edit kept]", "deadline"),
            ("[LSP diagnostics unavailable: python: installed server or pin is not trusted; edit kept]",
             "untrusted-package"),
            ("[LSP diagnostics unavailable: python: server, sandbox or file snapshot unavailable; edit kept]",
             "server-sandbox-or-snapshot-unavailable"),
        ]:
            with self.subTest(reason=reason), self.assertRaises(SystemExit) as failure:
                preflight.require_missing(reply)
            self.assertIn("status=" + reason, str(failure.exception))
        with self.assertRaises(SystemExit) as redacted:
            preflight.require_missing(receipt + "\nprivate-test-marker")
        self.assertNotIn("private-test-marker", str(redacted.exception))

    def test_driver_failures_stay_failures_without_raw_stderr_payload_or_path(self):
        for error, label in (
            (subprocess.TimeoutExpired("private-test-command", 1), "oms-process-timeout"),
            (OSError("private-test-path"), "fixture-io"),
            (RuntimeError("private-test-stderr-or-payload"), "unverified-tool-result"),
        ):
            with self.subTest(label=label), patch.object(preflight, "run_scripted", side_effect=error):
                with self.assertRaises(SystemExit) as failure:
                    preflight.committed_output(sys.executable)
                self.assertEqual(str(failure.exception),
                                 f"missing-server fixture did not verify the edit (status={label})")
                self.assertIsNone(failure.exception.__cause__)

    def test_leaf_labels_do_not_follow_a_link_or_print_its_target(self):
        with tempfile.TemporaryDirectory() as tmp:
            entry = Path(tmp) / "entry"
            self.assertEqual(preflight.leaf_kind(entry), "absent")
            entry.symlink_to("private-dangling-target")
            self.assertEqual(preflight.leaf_kind(entry), "symlink")
            entry.unlink()
            entry.touch()
            self.assertEqual(preflight.leaf_kind(entry), "regular-single-link")
            os.link(entry, Path(tmp) / "other")
            self.assertEqual(preflight.leaf_kind(entry), "regular-multiple-links")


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
