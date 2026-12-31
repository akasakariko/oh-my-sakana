"""Portable controls of one-time component staging/result reporting; never sudo."""
from pathlib import Path
import os
import sys
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import ci_native_product_seal as stage
import ci_native_product_results as report


class Controls(unittest.TestCase):
    def test_only_exact_safe_root_temporary_names(self):
        parent = stage.STAGE / "diagnostics/1"
        name = parent / ".oms-bytes.01a2b3C4D5"
        self.assertEqual(stage.owned_temp(parent, (str(name) + "\n").encode()), name)
        for invalid in (str(name), str(name) + "\n\n", str(name) + "x\n",
                        str(parent / ".oms-bytes.abcdefghij/other") + "\n",
                        "/tmp/.oms-bytes.abcdefghij\n", "a" * 300 + "\n"):
            with self.subTest(invalid=invalid):
                with self.assertRaises((RuntimeError, ValueError)):
                    stage.owned_temp(parent, invalid.encode())

    def test_existing_oms_root_is_never_used_or_repaired(self):
        with patch.object(stage.meta, "system_directory") as check, \
             patch.object(stage.os.path, "lexists", return_value=True), \
             patch.object(stage, "run_root") as privileged:
            with self.assertRaises(RuntimeError):
                stage.prefix_clear()
            self.assertEqual([call.args[0] for call in check.call_args_list],
                             [Path("/"), Path("/opt")])
            privileged.assert_not_called()

    def test_existing_file_or_unlisted_target_is_rejected_before_copy(self):
        allowed = stage.STAGE / "diagnostics/1" / stage.NAMES[0]
        with patch.object(stage, "run_root") as privileged:
            with patch.object(stage.os.path, "lexists", return_value=True):
                with self.assertRaises(RuntimeError):
                    stage.copy_new(allowed, ())
            for invalid in (allowed.parent / "unexpected", stage.ROOT / stage.NAMES[0],
                            Path("/tmp/oms-sealed-lsp")):
                with self.assertRaises(RuntimeError):
                    stage.copy_new(invalid, ())
            privileged.assert_not_called()

    def test_mode_owner_link_count_and_no_symlink_even_for_held_files(self):
        from contextlib import ExitStack
        with tempfile.TemporaryDirectory() as raw, ExitStack() as held:
            base = Path(raw)
            good = base / "good"
            good.write_bytes(b"controlled synthetic artifact")
            good.chmod(0o555)
            with patch.object(stage.meta, "require_clean_metadata") as native_only:
                stream, _, digest = stage.held_regular(good, held, os.geteuid(), 0o555)
                self.assertEqual(stream.read(), b"controlled synthetic artifact")
                self.assertEqual(len(digest), 32)
                native_only.assert_called_once()
                (base / "symlink").symlink_to(good)
                for target, owner, mode in ((base / "symlink", os.getuid(), 0o555),
                                            (good, os.getuid() + 1, 0o555),
                                            (good, os.getuid(), 0o755)):
                    with self.assertRaises(RuntimeError):
                        stage.held_regular(target, held, owner, mode)
                os.link(good, base / "hardlink")
                with self.assertRaises(RuntimeError):
                    stage.held_regular(good, held, os.getuid(), 0o555)

    def test_exact_one_executed_test_never_a_zero_unknown_or_ignored_pass(self):
        name = report.PRODUCT[0][1]
        good = ("running 1 test\n" + f"test {name} ... ok\n" +
                "test result: ok. 1 passed; 0 failed; 0 ignored; 42 filtered out;\n").encode()
        self.assertEqual(report.verdict(0, good, name), (True, "pass"))
        for bad in (good.replace(b"running 1", b"running 0"), good.replace(b"0 ignored", b"1 ignored"),
                    good.replace(name.encode(), b"other"), b"successful test"):
            self.assertFalse(report.verdict(0, bad, name)[0])
        self.assertFalse(report.verdict(1, good, name)[0])

    def test_only_known_failure_buckets_can_escape_or_excess_output(self):
        name = report.PRODUCT[0][1]
        self.assertEqual(report.verdict(1, b'unrelated-private-value: 123\n', name),
                         (False, "fail:unclassified"))
        for field in report.STAGES:
            self.assertEqual(report.verdict(1, b"native-gate:" + field.encode() + b"\n", name),
                             (False, "fail:" + field))
        self.assertEqual(report.verdict(0, b"x" * (256 * 1024 + 1), name), (False, "fail:output-limit"))

    def test_finite_native_reasons_never_leak_unknown_or_raw_detail(self):
        name=report.PRODUCT[0][1]
        for marker,expected in [
            ("native-gate:own-rights-before-debug-query","own-rights-before-debug-query"),
            ("native-gate:own-rights-after-host-proof","own-rights-after-host-proof"),
            ("native-manifest:before-spawn:ancestor-permission:apple-sdk",
             "manifest-before-spawn-ancestor-permission-apple-sdk"),
            ("native-manifest:after-ready:identity-changed:component",
             "manifest-after-ready-identity-changed-component"),
            ("native-legacy:initialize:eof-header","legacy-initialize-eof-header"),
            ("native-legacy:repair:diagnostic-mismatch","legacy-repair-diagnostic-mismatch"),
            ("native-frame:product:body-limit","product-frame-body-limit"),
        ]:
            with self.subTest(marker=marker):
                self.assertEqual(report.verdict(1,("panic: "+marker+"; withheld-raw-detail").encode(),name),
                                 (False,"fail:"+expected))
                self.assertEqual(report.verdict(1,(marker+"-unknown").encode(),name),
                                 (False,"fail:unclassified"))
        for marker in ("native-manifest:before-spawn:ancestor-permission:/private/input",
                       "native-legacy:arbitrary:json",
                       "native-gate:own-rights-before-unknown"):
            self.assertEqual(report.verdict(1,marker.encode(),name),(False,"fail:unclassified"))

    def test_c_rust_renderer_failure_category_contract(self):
        import re
        ports=(HERE/"darwin-sealed/ports.h").read_text()
        status=re.findall(r"OMS_PORTS_([A-Z_]+)=(\d+)",ports)
        self.assertEqual(status[0],("OK","0"))
        self.assertEqual(tuple(name.lower().replace("_","-") for name,_ in status[1:]),report.PORT_REASONS)
        self.assertEqual([int(code) for _,code in status],list(range(24)))
        self.assertIn("#define OMS_PORTS_BEFORE_EXIT_BASE 40",ports)
        self.assertIn("#define OMS_PORTS_AFTER_EXIT_BASE 80",ports)
        rust=(HERE.parent.parent/"core/src/mcp/stdio/darwin_diagnostic.rs").read_text()
        for phase in ("before","after"):
            for reason in report.PORT_REASONS:
                self.assertIn(f'"native-gate:own-rights-{phase}-{reason}"',rust)
        name=report.PRODUCT[0][1]
        self.assertFalse(report.verdict(0,b"native-gate:own-rights-before-host-proof",name)[0])

    def test_static_probe_is_not_a_language_and_legacy_is_separate(self):
        self.assertEqual(len({name for _, name in report.PRODUCT}), 7)
        self.assertEqual([label for label, _ in report.PRODUCT[:2]], ["cold-C", "cold-Cpp"])
        self.assertEqual([label for label, _ in report.LEGACY], ["independent-stock-clangd"])
        self.assertNotIn(report.LEGACY[0], report.PRODUCT)
        self.assertIn("static-image-handshake-only", {label for label, _ in report.PRODUCT})

if __name__ == "__main__":
    unittest.main()
