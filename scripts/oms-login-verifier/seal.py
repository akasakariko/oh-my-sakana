"""Offline image preparation only. No paid API, network, Docker or candidate execution."""
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tomllib

BASE = "b1aded55c4a4c5844131ea8aecca6e2bb821983a"
TREE = "aa3a399cf59523499503e1c53e1c2d9f00e15ecfda232ce909667d54ccddc6bd"
LEAF = "cli/src/prefs.rs"
TOOLCHAIN = "f228f4ec032469c5c403f73a95733941f93d11aaf3219c32fa7866d7190e76d8"
VENDOR = "110ba5fd3ad3b1065bda0694086846a347386a23b4061116905d937383e44a6b"
PUBLIC = "a8fed8560fe2f2f7f89a5a34f433a6fbd2ef0fb393087609ccc93fff0d360461"
ORACLE = {
    "inline_grid.py": "c2ab0bc6b73d599e66f1e0fc987cbe11c1583e29d5e71cbcbb6dd844d121dc2f",
    "login_picker.py": "f3ead073f6cfc5a825a163143d32292da735c36449ebb86092510230f8415f99",
    "login_smoke.py": "f760fddd5269f0f93b7e653ecc990622245a0a9cf729079bec23ed9f49db1caf",
    "provider_presets.py": "48f97b52e28ee24c134c9de40c7607c053de8b58b8ac2245da30f74cb18d62a8",
    "provider_switch.py": "bcb1d5389ae600a594213aa244fbe3ad511d9503b489df05cd45eeb8f7bc2375",
    "pty_cleanup.py": "362ed1a6b74f397d1fa77140a162f25dbddca90f9e3efa79c4057ae0136fdde4",
}
MIB = 1024**2


def need(ok):
    if not ok:
        raise ValueError("fixed public image input differs")


def sha(data):
    return hashlib.sha256(data).hexdigest()


def sha_file(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def pack(obj):
    return json.dumps(obj, separators=(",", ":")).encode()


def source_tree(root):
    rows, total, dirs = [], 0, set()
    for p in sorted(root.rglob("*")):
        name = p.relative_to(root).as_posix()
        st = p.lstat()
        if stat.S_ISDIR(st.st_mode):
            dirs.add(name)
            continue
        if stat.S_ISLNK(st.st_mode):
            need(p.resolve(strict=True).is_relative_to(root.resolve(strict=True)))
            mode, data = "120000", os.fsencode(os.readlink(p))
        else:
            need(stat.S_ISREG(st.st_mode) and st.st_size <= 16 * MIB)
            mode, data = ("100755" if st.st_mode & 0o111 else "100644"), p.read_bytes()
        total += len(data)
        need(len(rows) < 780 and total <= 64 * MIB)
        rows.append([name, mode, sha(data)])
    need(len(rows) == 780 and sha(pack(rows)) == TREE)
    need(dirs == {str(d) for n, _, _ in rows for d in Path(n).parents if d != Path(".")})
    need(sha_file(root / LEAF) == PUBLIC)


def oracle_graph(root):
    need({p.name for p in root.iterdir()} == ORACLE.keys())
    for name, digest in ORACLE.items():
        p = root / name
        need(stat.S_ISREG(p.lstat().st_mode) and p.stat().st_size <= MIB and sha_file(p) == digest)


def dependency(root, max_total, max_file):
    # Same identity as the public two-control run: every ordinary file's name,
    # mode and SHA-256; only public traversable/readable inputs are eligible.
    h = hashlib.sha256()
    count = total = 0
    for p in sorted(root.rglob("*")):
        st = p.lstat()
        if stat.S_ISDIR(st.st_mode):
            need(st.st_mode & 0o001)
            continue
        need(stat.S_ISREG(st.st_mode) and st.st_nlink == 1 and st.st_mode & 0o004)
        count += 1
        total += st.st_size
        need(count <= 250000 and st.st_size <= max_file and total <= max_total)
        h.update(pack([p.relative_to(root).as_posix(), st.st_mode & 0o777, sha_file(p)]) + b"\n")
    need(count > 0)
    return h.hexdigest()


def packages(vendor, lock):
    expected = {}
    for p in tomllib.loads(lock.read_text())["package"]:
        if "source" in p:
            need(p["source"] == "registry+https://github.com/rust-lang/crates.io-index")
            expected[p["name"] + "-" + p["version"]] = p["checksum"]
    need(len(expected) == 548 and {p.name for p in vendor.iterdir()} == expected.keys())
    for name, digest in expected.items():
        need(json.loads((vendor / name / ".cargo-checksum.json").read_bytes())["package"] == digest)


def main():
    need(len(sys.argv) == 3 and sys.argv[1] in ("build", "oracle"))
    role, guest = sys.argv[1:]
    need(sha_file(Path("/probe.py")) == guest)
    proof = {"base": BASE, "tree": TREE, "guest": guest, "role": role}
    if role == "build":
        root, vendor, tools = map(Path, ("/source", "/vendor", "/toolchain"))
        source_tree(root)
        packages(vendor, root / "cli/Cargo.lock")
        # Version probes execute only the separately acquired public compiler,
        # never project code; image construction must use --network none.
        for name, args, prefix in (("rustc", ["-Vv"], b"rustc 1.100.1 "),
                                   ("cargo", ["-V"], b"cargo 1.100.1 ")):
            out = subprocess.check_output([str(tools / "bin" / name), *args], timeout=15)
            need(out.startswith(prefix))
            if name == "rustc":
                need(b"host: x86_64-unknown-linux-gnu\n" in out)
        proof["toolchain"] = dependency(tools, 2048 * MIB, 512 * MIB)
        proof["vendor"] = dependency(vendor, 4096 * MIB, 64 * MIB)
        need(proof["toolchain"] == TOOLCHAIN and proof["vendor"] == VENDOR)
    else:
        oracle_graph(Path("/oracle"))
    Path("/oms-image-proof.json").write_bytes(pack(proof) + b"\n")


if __name__ == "__main__":
    main()
