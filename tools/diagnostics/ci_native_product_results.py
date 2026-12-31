"""Render only finite results for individually executed, exact, ignored gates."""
import re
import subprocess
import sys
import tempfile

MODULE = "mcp::stdio::darwin_diagnostic::product_tests::"
COLD = "lsp::discovery::native_cold::default_"
PRODUCT = (
    ("cold-C", COLD + "c_cold_registry_meets_ready_budget"),
    ("cold-Cpp", COLD + "cpp_cold_registry_meets_ready_budget"),
    ("Apple-offline-signature-SDK", "sandbox::macos::sealed::apple::tests::offline_signature_flags_match_installed_apple_sdk"),
    ("actual-host-fence", MODULE + "sealed_capability_closes_ambient_fds"),
    ("static-image-handshake-only", MODULE + "strict_same_image_static_handshake_after_ready"),
    ("actual-Apple-CIndex-C", MODULE + "sealed_cindex_c_reports_and_clears_with_admitted_headers"),
    ("actual-Apple-CIndex-Cpp", MODULE + "sealed_cindex_cpp_reports_and_clears_with_admitted_headers"),
)
LEGACY = (("independent-stock-clangd", MODULE + "legacy_stock_clangd_direct_strict_intro_clear"),)
PORT_REASONS = ("bootstrap-query", "bootstrap-reduce", "bootstrap-recheck",
                "access-query", "access-present", "debug-query", "debug-present",
                "resource-query", "resource-present", "slot-definitions",
                "registered-query", "registered-present", "exception-query", "exception-present",
                "thread", "host-slot", "host-proof", "host-type", "enumeration",
                "reply-identity", "reply-shape", "ambient-right", "reply-absent")
STAGES = ("entry", "strict-seal", "apple-compiler-map", "control-fence",
          "own-rights-before", "own-rights-after", "child-signaled", "readiness-unavailable") + tuple(
              f"own-rights-{phase}-{reason}" for phase in ("before","after") for reason in PORT_REASONS)
MANIFEST_REASONS = ("stat-unavailable", "identity-changed", "owner-mode-changed",
                    "size-links-changed", "change-time-changed", "ancestor-type",
                    "ancestor-permission", "progress-refused")
MANIFEST_FAMILIES = ("root","component","apple-sdk","apple-toolchain","apple-ancestor","other","none")
FRAME_REASONS = ("encode","write-header","write-body","flush","read-header","eof-header",
                 "header-prefix","header-newline","header-length","body-limit","invalid-extra-header",
                 "header-terminator","read-body","json","frame-timeout")
LEGACY_REASONS = FRAME_REASONS + ("response-limit","response-timeout","identity","version",
                                  "invalid-diagnostic-batch","diagnostic-mismatch")
# Exact finite labels only. The matching boundary prevents an unknown suffix
# from accidentally being accepted as a shorter known category.
MARKERS = {f"native-gate:{stage}": stage for stage in STAGES}
MARKERS.update({
    f"native-manifest:{phase}:{reason}:{family}": f"manifest-{phase}-{reason}-{family}"
    for phase in ("before-spawn","after-ready") for reason in MANIFEST_REASONS for family in MANIFEST_FAMILIES
})
MARKERS.update({
    f"native-legacy:{phase}:{reason}": f"legacy-{phase}-{reason}"
    for phase in ("initialize","initialized","introduce","repair","shutdown","exit") for reason in LEGACY_REASONS
})
MARKERS.update({f"native-frame:product:{reason}": f"product-frame-{reason}" for reason in FRAME_REASONS})
MARKER_PATTERN = re.compile(r"(?<![A-Za-z0-9_:-])(?:" + "|".join(map(re.escape,MARKERS)) + r")(?![A-Za-z0-9_:-])")
KNOWN = {
    "native installed resource metadata unavailable": "manifest",
    "native sealed resource materialization failed": "materialization-or-Apple-signature",
    "first default installed Apple diagnostic preflight was not ready": "cold-unavailable",
    "first default Apple diagnostic preflight exceeded 500 ms": "cold-budget",
    "local Apple signature flags diverged from installed SDK": "offline-signature-SDK",
    "sealed diagnostic hardened library validation unavailable": "hardened-live-identity",
    "native installed resource manifest changed": "revalidation",
    "sealed peer retained an ambient descriptor": "descriptor-fence",
    "native compiler did not isolate the intended error with admitted headers": "overlay-or-SDK",
    "native compiler did not isolate the corresponding type or syntax error": "compiler-case",
    "native compiler did not report the synthetic unadmitted include as unavailable": "outside-canary",
    "legacy trusted Apple clangd unavailable": "legacy-tool",
    "not the legacy direct strict path": "legacy-profile",
    "legacy direct strict clangd response timed out": "legacy-timeout",
    "legacy strict direct sandbox unavailable": "legacy-preflight",
    "legacy strict clangd launch failed": "legacy-launch",
}


def verdict(rc, raw, name):
    if len(raw) > 256 * 1024:
        return False, "fail:output-limit"
    lines = [line.strip() for line in raw.decode("utf-8", "replace").splitlines()]
    if (rc == 0 and "running 1 test" in lines and f"test {name} ... ok" in lines and
            any(line.startswith("test result: ok. 1 passed; 0 failed; 0 ignored;") for line in lines)):
        return True, "pass"
    for line in lines:
        marker = MARKER_PATTERN.search(line)
        if marker:
            return False, "fail:" + MARKERS[marker.group()]
    for key, bucket in KNOWN.items():
        if any(key in line for line in lines):
            return False, "fail:" + bucket
    return False, "fail:unclassified"


def run(lanes):
    ok = True
    for label, name in lanes:
        with tempfile.TemporaryFile() as log:
            try:
                result = subprocess.run(
                    ["cargo", "test", "--locked", "--offline", "--color", "never",
                     "--manifest-path", "core/Cargo.toml", "--lib", name, "--",
                     "--exact", "--ignored", "--test-threads=1"],
                    stdout=log, stderr=subprocess.STDOUT, check=False,
                )
                log.seek(0)
                passed, status = verdict(result.returncode, log.read(256 * 1024 + 1), name)
            except OSError:
                passed, status = False, "fail:runner-execution"
        print(f"{label}:{status}", flush=True)
        ok = ok and passed
    return 0 if ok else 1


if __name__ == "__main__":
    if sys.argv[1:] == ["product"]:
        sys.exit(run(PRODUCT))
    if sys.argv[1:] == ["legacy"]:
        sys.exit(run(LEGACY))
    sys.exit(2)
