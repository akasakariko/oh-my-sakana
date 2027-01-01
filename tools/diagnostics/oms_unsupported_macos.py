"""Native Apple runner regression for the Linux-only diagnostics rollout.

The real edit tools talk only to the existing local scripted model fixture.
Verify committed bytes and ordinary receipts; an unsupported platform is
neither a working LSP nor an installable missing peer.
"""
import sys
from pathlib import Path
from oms_edit_fixture import run_scripted


def check(binary):
    if sys.platform != "darwin":
        raise RuntimeError("native macOS is required")
    names = ("sample.c", "sample.cpp", "sample.rs", "sample.py", "sample.js",
             "sample.jsx", "sample.ts", "sample.tsx", "sample.go", "Sample.java",
             "sample.cs", "sample.php", "sample.rb", "sample.sh", "sample.kt", "sample.swift")
    content = "ordinary edit\n"
    for start in range(0, len(names), 4):
        files = names[start:start+4]
        calls = [("write_file", {"path": name, "content": content}) for name in files]
        outputs = run_scripted(binary, calls, {}, dict.fromkeys(files, content),
                               snapshots={n: {name: content} for n, name in enumerate(files)})
        if len(outputs) != len(files):
            raise RuntimeError("missing model-visible edit receipts")
        for name, result in zip(files, outputs):
            if result != f"wrote {len(content.encode())} bytes to {name}":
                raise RuntimeError(f"unexpected write receipt for {name}")
    # An explicit opt-in and an actual installed executable still cannot enable
    # an unsupported host. Also check component edit and patch receipts.
    source = "int before;\n"
    change = "int after;\n"
    final = "int final;\n"
    patch = "*** Begin Patch\n*** Update File: sample.c\n@@\n-int after;\n+int final;\n*** End Patch"
    calls = [("read_file", {"path": "sample.c"}),
             ("edit_file", {"file_path": "sample.c", "old_string": "before", "new_string": "after"}),
             ("apply_patch", {"input": patch})]
    _, edited, patched = run_scripted(binary, calls, {"sample.c": source}, {"sample.c": final},
                                      snapshots={1: {"sample.c": change}, 2: {"sample.c": final}},
                                      explicit_clangd_pin=Path("/bin/cat"))
    if ("has been updated." not in edited or "int after;" not in edited
            or "[LSP" in edited or patched.splitlines() != ["Success. Updated the following files:", "M sample.c"]):
        raise RuntimeError("unexpected component edit or patch receipt")
    print("macOS: all 16 file kinds committed without diagnostic trailers; explicit pin did not activate LSP")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: oms_unsupported_macos.py PATH_TO_OMS")
    check(Path(sys.argv[1]))
