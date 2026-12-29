"""Native OMS.exe fresh sessions; invoked only on the isolated native credential test profile."""
import http.server
import json
import os
from pathlib import Path
import subprocess
import sys
import threading

from provider_presets import Loopback, ephemeral_tls


def run(binary, profile):
    assert os.name == "nt" and (profile / "fixture-228").is_file()
    cfg = profile / ".sakana"
    work = profile / "work"
    work.mkdir()
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Loopback) as mock:
        mock.hosts = ("opencode.ai", "api.openai.com")
        mock.keys = {"opencode.ai": "fixture-go", "api.openai.com": "fixture-openai"}
        mock.posts = []
        mock.tls = ephemeral_tls(profile, mock.hosts)
        threading.Thread(target=mock.serve_forever, daemon=True).start()
        try:
            # No actual account, provider variable, or credential inherited.
            env = {k: os.environ[k] for k in ("SystemRoot", "WINDIR", "PATH", "PATHEXT") if k in os.environ}
            env.update(USERPROFILE=str(profile), HOME=str(profile), SAKANA_HOME=str(cfg),
                       TMP=str(profile), TEMP=str(profile), SSL_CERT_FILE=str(profile / "ca.pem"),
                       HTTPS_PROXY=f"http://127.0.0.1:{mock.server_port}")
            ids, previous = set(), set()
            for provider, model in [("opencode-go", "kimi-k3"), ("openai", "gpt-5")]:
                # This is the non-secret preference a user's /model selection saves.
                (cfg / "state.json").write_text(json.dumps({
                    "provider": "builtin/" + provider, "model": model, "active": True,
                }))
                for n in range(3):
                    marker = f"fresh-{provider}-{n}"
                    before = len(mock.posts)
                    result = subprocess.run([binary, "--permission-mode", "read-only", "-p", marker],
                                            cwd=work, env=env, capture_output=True, timeout=65)
                    assert result.returncode == 0 and len(mock.posts) == before + 1, "no authenticated response"
                    target, payload, sid, *_ = mock.posts[-1]
                    body = json.dumps(payload["input"])
                    assert target == provider and payload["model"] == model
                    assert marker in body and all(m not in body for m in previous)
                    assert sid and sid not in ids and ("answer-" + provider).encode() in result.stdout
                    assert not any(k.encode() in result.stdout + result.stderr for k in mock.keys.values())
                    ids.add(sid)
                    previous.add(marker)
            assert not (cfg / "credentials.json").exists()
        finally:
            mock.shutdown()
    print("PASS: Windows OMS.exe, stored Go and OpenAI login, six fresh authenticated loopback sessions")


if __name__ == "__main__":
    run(str(Path(sys.argv[1]).resolve(strict=True)), Path(sys.argv[2]).resolve(strict=True))
