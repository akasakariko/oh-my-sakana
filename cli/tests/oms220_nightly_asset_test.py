"""Inert test for the internal pinned Nightly resolver (requires jq)."""
import copy
import json
from pathlib import Path
import subprocess
import tempfile

RESOLVER = Path(__file__).resolve().parents[1] / "install_nightly_asset.sh"
TAG = "v1.2.3-nightly.20240229.10"
ASSET = "oms-linux-x86_64.tar.gz"
BASE = f"https://github.com/akasakariko/oh-my-sakana/releases/download/{TAG}"
GOOD = {
    "tag_name": TAG,
    "draft": False,
    "prerelease": True,
    "assets": [
        {"name": name, "state": "uploaded", "browser_download_url": f"{BASE}/{name}"}
        for name in (ASSET, ASSET + ".sha256")
    ],
}
OTHER = {**GOOD, "tag_name": "unrelated"}
WRONG = copy.deepcopy(GOOD)
WRONG["assets"][1]["browser_download_url"] = BASE.replace(TAG, "other") + "/" + ASSET + ".sha256"

with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    curl = root / "curl"
    curl.write_text(
        "#!/bin/sh\n"
        'writeout=no\nfor url do [ "$url" != -w ] || writeout=yes; done\n'
        'case "$url" in https://api.github.com/repos/akasakariko/oh-my-sakana/releases\\?per_page=20\\&page=*) ;; *) exit 98;; esac\n'
        'page=${url##*=}\nprintf "%s\n" "$page" >> "$HOME/queries"\n'
        'cat "$HOME/page.$page" || exit $?\n'
        'if [ "$writeout" = yes ]; then printf "\\n%s" "$(cat "$HOME/status.$page")"; fi\n'
    )
    curl.chmod(0o755)
    env = {"HOME": tmp, "PATH": f"{tmp}:/usr/bin:/bin"}
    cases = [
        (TAG, [[OTHER], [GOOD], []], True, 3),
        (TAG, [[GOOD], (302, [])], False, 2),
        (TAG, [[GOOD], (204, [])], False, 2),
        (TAG, [[GOOD], [GOOD]], False, 2),
        (TAG, [[GOOD], "["], False, 2),
        (TAG, [[WRONG], []], False, 1),
        (TAG, [[{**GOOD, "draft": True}]], False, 1),
        (TAG, [[{**GOOD, "prerelease": False}]], False, 1),
        (TAG, [[OTHER]] * 32, False, 32),
        ("v1.2.3-nightly.20230229.10", [], False, 0),
        (TAG + "\n", [], False, 0),
        (TAG.replace("v1.", "v18446744073709551616."), [], False, 0),
        (TAG + "1" * 258, [], False, 0),
    ]
    for tag, pages, ok, requests in cases:
        log = root / "queries"
        log.unlink(missing_ok=True)
        for i, page in enumerate(pages, 1):
            status, page = page if isinstance(page, tuple) else (200, page)
            (root / f"status.{i}").write_text(str(status))
            (root / f"page.{i}").write_text(
                page if isinstance(page, str) else json.dumps(page)
            )
        result = subprocess.run(
            ["sh", str(RESOLVER), tag, "linux-x86_64"],
            env=env, capture_output=True, text=True, timeout=15,
        )
        assert (result.returncode == 0) == ok, (tag, result)
        expected = [f"{BASE}/{ASSET}", f"{BASE}/{ASSET}.sha256"] if ok else []
        assert result.stdout.splitlines() == expected
        assert (len(log.read_text().splitlines()) if log.exists() else 0) == requests
print(f"{len(cases)} pinned Nightly resolver checks passed")
