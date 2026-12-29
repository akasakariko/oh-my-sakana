"""Default-profile ChatGPT continuity on Linux/macOS; synthetic saved grant, TLS loopback only."""
import http.server
import json
import os
from pathlib import Path
import tempfile
import threading
import time

from login_picker import terminal
from login_smoke import API, AUTH, Proxy, setup
from provider_presets import ephemeral_tls


def run(binary, root, fixture):
    work, capture, env = setup(root / "home", fixture)
    cfg = Path(env["HOME"]) / ".sakana"
    cfg.mkdir()
    env["SAKANA_HOME"] = str(cfg)
    # Bare launches must restore the saved provider, not a CLI or env override.
    (cfg / "state.json").write_text(json.dumps({"provider": "builtin/chatgpt", "active": True}))
    now = int(time.time())
    registration = {"client_id": "fixture", "subject": "fixture", "tokens": {
        "access_token": "fixture-access", "refresh_token": "fixture-unused",
        "expires_at": now + 3600, "refresh_expires_at": now + 86400,
        "scope": "chatgpt.tokens.use.direct",
    }}
    (cfg / "credentials.json").write_text(json.dumps({"version": 1, "credentials": {
        "system/chatgpt-account-default": json.dumps(registration),
    }}))
    markers, ids = set(), set()
    for launch in range(2):
        with terminal(binary, env, work) as (_, see, _, enter, _):
            see("fixture-model")
            for turn in range(3):
                if turn:
                    enter("/clear")
                    see("Ask OMS")
                marker = f"isolated-chat-{launch}-{turn}"
                count = len(fixture.posts)
                enter(marker)
                see("mock-answer")
                see("state=done:app=")
                assert len(fixture.posts) == count + 1
                post, sid = fixture.posts[-1], fixture.session_ids[-1]
                body = json.dumps(post["input"])
                assert post["model"] == "fixture-model" and sid and sid not in ids
                assert marker in body and all(old not in body for old in markers)
                ids.add(sid)
                markers.add(marker)
    # This guard must not inherit the first account's saved registration.
    before = len(fixture.posts)
    with terminal(binary, dict(env, SAKANA_CHATGPT_ACCOUNT="different"), work) as (_, see, _, _, _):
        see("Use /login")
    assert len(fixture.posts) == before and not capture.exists()


if __name__ == "__main__":
    import sys

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as fixture:
            fixture.tls = ephemeral_tls(root, [AUTH, API])
            fixture.posts, fixture.session_ids = [], []
            fixture.slugs, fixture.efforts = ["fixture-model"], ["low", "medium"]
            threading.Thread(target=fixture.serve_forever, daemon=True).start()
            try:
                run(os.path.abspath(sys.argv[1]), root, fixture)
            finally:
                fixture.shutdown()
    print("PASS: saved ChatGPT grant, six isolated conversations, two processes, account switch")
