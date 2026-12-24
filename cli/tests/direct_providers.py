"""Real CLI smoke for the direct Chat Completions presets; never contacts a provider."""
import http.server
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time

from login_picker import terminal, visible
from provider_presets import Loopback, ModelAPI, ephemeral_tls

# An existing deny-by-default CONNECT fixture terminates TLS inside this test.
AZURE = "fixture.openai.azure.com"
NIM = "nim.test"
SERVICES = {
    "xai": ("api.grok.com", "/v1", "XAI_API_KEY", "grok-4.7", "xAI / Grok API"),
    "mistral": ("api.mistral.ai", "/openai/v1", "MISTRAL_API_KEY", "mistral-small-latest", "Mistral API"),
    "groq": ("api.groq.com", "/openai/v1", "GROQ_API_KEY", "openai/gpt-oss-120b", "Groq API"),
    "nvidia-nim": (NIM, "/inference/v1", "NVIDIA_API_KEY", "team/fixture", "NVIDIA NIM"),
    "azure-openai": (AZURE, "/openai/v1", "AZURE_OPENAI_API_KEY", "my-deployment", "Azure OpenAI"),
}
KEYS = {p: "synthetic-direct-key-" + p for p in SERVICES}
PRIVATE = "fixture-private-thinking-must-not-persist"
HOSTED_NIM = "integrate.api.nvidia.com"
HOSTED_NIM_MODEL = "mistralai/mistral-large-4-1t-a52b"


class Proxy(Loopback):
    def do_CONNECT(self):
        self.server.connects.append(self.path)
        super().do_CONNECT()


class API(ModelAPI):
    def do_GET(self):
        self.server.errors.append("unexpected model or metadata lookup")
        self.send_error(404)

    def do_POST(self):
        state = self.server
        host = self.headers.get("Host", "").removesuffix(":443")
        provider = next((p for p, (h, *_) in SERVICES.items() if h == host), None)
        try:
            if host == HOSTED_NIM:
                provider, base, slug = "nvidia-nim", "/v1", HOSTED_NIM_MODEL
            else:
                assert provider is not None
                _, base, _, slug, _ = SERVICES[provider]
            assert self.path == base + "/chat/completions"
            assert self.headers.get("Authorization") == "Bearer " + KEYS[provider]
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert set(body) == {"model", "messages", "tools", "stream"}
            assert body["stream"] is True and body["model"] == slug
            assert any(t["type"] == "function" and t["function"]["name"] == "read_file" for t in body["tools"])
            state.posts.append((provider, body["model"]))
            if state.phase in (401, 429, 307):
                self.send_response(state.phase)
                self.send_header("Retry-After", "0")
                self.send_header("Location", "https://denied.invalid/test")
                self.end_headers()
                self.wfile.write(KEYS[provider].encode())  # synthetic reflected error must not surface
                return
            def event(delta, reason=None):
                return {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
            call = {"index": 0, "id": "Aa1234567", "type": "function",
                    "function": {"name": "read_file", "arguments": '{"path":'}}
            def sse(events):
                return "".join("data: " + json.dumps(v) + "\n\n" for v in events).encode()
            if state.phase == "cancel":
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                self.wfile.write(sse([event({"tool_calls": [call]})]))
                self.wfile.flush()
                state.pending.set()
                state.release.wait(20)
                return
            if state.phase == "private":
                complete_call = dict(call, function={"name": "read_file", "arguments": '{"path":"note.txt"}'})
                events = [event({"reasoning_content": PRIVATE}), event({"tool_calls": [complete_call]}, "tool_calls")]
            elif state.phase == "resume":
                assert any(m.get("tool_call_id") == call["id"] for m in body["messages"])
                events = [event({"content": "resumed "}), event({"content": "answer"}, "stop")]
            elif any(m["role"] == "tool" for m in body["messages"]):
                tool, = [m for m in body["messages"] if m["role"] == "tool"]
                assert tool["tool_call_id"] == call["id"] and "DIRECT-FILE-CONTENT" in tool["content"]
                assistant, = [m for m in body["messages"] if m.get("tool_calls")]
                assert assistant["tool_calls"][0]["id"] == tool["tool_call_id"]
                assert json.loads(assistant["tool_calls"][0]["function"]["arguments"]) == {"path": "note.txt"}
                assert "reasoning_content" not in assistant
                events = [event({"content": "direct "}), event({"content": "answer"}, "stop")]
            else:
                events = [event({"tool_calls": [call]}), event({"tool_calls": [
                    {"index": 0, "function": {"arguments": '"note.txt"}'}}]}, "tool_calls")]
            if provider == "azure-openai":
                events.insert(0, {"id":"", "object":"", "created":0, "model":"", "usage":None, "choices":[],
                                  "prompt_annotations":[{"prompt_index":0, "content_filter_results":{
                                      risk:{"filtered":False, "severity":"safe"}
                                      for risk in ("hate","self_harm","sexual","violence")}}]})
                events.append({"choices": [{"index": 0, "delta": {}, "content_filter_results": {}, "finish_reason": None}]})
            events.append({"choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 3, "total_tokens": 12}})
            self.body(sse(events) + b"data: [DONE]\n\n", "text/event-stream")
        except (KeyError, AssertionError, TypeError, ValueError) as error:
            state.errors.append(f"schema assertion line {error.__traceback__.tb_lineno}")
            self.send_error(400)


def run_suite(binary, root, server, only=None):
    home, work = root / "home", root / "work"
    home.mkdir()
    work.mkdir()
    (work / "note.txt").write_text("DIRECT-FILE-CONTENT")
    env = {"TERM": "xterm-256color", "HOME": str(home), "PATH": os.defpath,
           "SAKANA_MAX_RETRIES": "0", "SAKANA_BASE_URL": "http://127.0.0.1:9/unused",
           "HTTPS_PROXY": f"http://127.0.0.1:{server.server_port}", "SSL_CERT_FILE": str(root / "ca.pem"),
           "XDG_CACHE_HOME": os.environ.get("OMS_TEST_WASM_CACHE", str(root / "cache")),
           **{service[2]: KEYS[p] for p, service in SERVICES.items()},
           "NVIDIA_NIM_BASE_URL": f"https://{NIM}/inference/v1", "NVIDIA_NIM_MODELS": "team/fixture",
           "OMS_NVIDIA_KEY_ENDPOINT": f"https://{NIM}/inference/v1",
           "AZURE_OPENAI_ENDPOINT": f"https://{AZURE}", "AZURE_OPENAI_DEPLOYMENT": "my-deployment",
           "OMS_AZURE_KEY_ENDPOINT": f"https://{AZURE}"}

    def check(e, *args, ok=True, expected_error=None):
        proc = subprocess.run([binary, "--json", *args], cwd=work, capture_output=True, env=e, timeout=65)
        data = proc.stdout + proc.stderr
        assert all(key.encode() not in data for key in [*KEYS.values(), PRIVATE])
        assert (proc.returncode == 0) == ok, (args, proc.returncode, data[-1200:], server.errors)
        if expected_error is not None:
            rows = [json.loads(row) for row in proc.stdout.splitlines()]
            assert not ok and rows[-1]["type"] == "turn.failed", rows
            assert expected_error in rows[-1]["error"]["message"], rows[-1]
        return [json.loads(row) for row in proc.stdout.splitlines()] if ok else []

    # Observe visible selection instead of fixed indexes, allowing future rows.
    def select_service(send, see, submit, label):
        see("composer",matches=lambda f:visible(f,"Use /login") or visible(f,"Ask OMS"))
        submit("/login")
        see("Sign in to OMS")
        send(b"\x1b[B");time.sleep(.12);send(b"\r")
        see("API key provider")
        for _ in range(40):
            try:
                see("› "+label,timeout=.25)
                break
            except AssertionError:
                send(b"\x1b[B");time.sleep(.06)
        else:raise AssertionError("Missing login row: "+label)
        send(b"\r")

    # A providers.json row opts into Azure, but does not bind a resource.
    # Exercise the preconfigured registry rather than the empty-registry wizard.
    if only in (None, "azure-first-login"):
        p = "azure-openai"
        host, _, keyvar, slug, label = SERVICES[p]
        cfg = root / "azure-placeholder-home" / ".sakana"
        cfg.mkdir(parents=True)
        entry = cfg / "providers.json"
        entry.write_text(json.dumps({"providers": [{"builtin": p}, {"builtin": "groq"}]}))
        original = entry.read_bytes()
        fresh = {k: v for k, v in env.items() if k not in
                 (keyvar, "AZURE_OPENAI_ENDPOINT", "AZURE_OPENAI_DEPLOYMENT", "OMS_AZURE_KEY_ENDPOINT")}
        fresh["HOME"] = str(cfg.parent)
        route = cfg / "provider-routes/azure-openai.json"
        def reach_key(io, endpoint):
            send, see, paste, submit, _ = io
            select_service(send, see, submit, label)
            see("HTTPS resource / inference endpoint")
            paste(endpoint); send(b"\r")
            see("Tool-capable deployment or model IDs")
            paste(slug); send(b"\r")
            see("API key (hidden)", timeout=12)

        with terminal(binary, fresh, work) as io:
            reach_key(io, "https://" + host)
            send, see, _, _, _ = io
            send(b"\x1b"); see("Sign-in cancelled")
        assert entry.read_bytes() == original
        assert not route.exists() and not (cfg / "credentials.json").exists()

        # The second process opened its wizard before any binding existed.
        # Its later confirmation must not overwrite the winning route or key.
        with terminal(binary, fresh, work) as stale:
            reach_key(stale, "https://other.openai.azure.com")
            with terminal(binary, fresh, work) as io:
                reach_key(io, "https://" + host)
                send, see, paste, submit, _ = io
                paste(KEYS[p]); send(b"\r")
                see("Use /model to select a model.")
                submit("/model " + p + "/" + slug)
                see("Model")
            committed = {path: path.read_bytes() for path in (route, cfg / "credentials.json")}
            send, see, paste, _, _ = stale
            paste("synthetic-unused-key"); send(b"\r")
            see("remember selected provider route")
            assert all(path.read_bytes() == data for path, data in committed.items())
        assert entry.read_bytes() == original
        assert json.loads(route.read_text()) == ["https://" + host + "/openai/v1", slug]
        state = json.loads((cfg / "state.json").read_text())
        assert (state["provider"], state["model"]) == ("builtin/" + p, slug)
        server.phase = "tools"
        start = len(server.posts)
        check(fresh, "exec", "Read note.txt.")
        assert server.posts[start:] == [(p, slug)] * 2 and not server.errors
        before = len(server.connects)
        check(dict(fresh, AZURE_OPENAI_ENDPOINT="https://other.openai.azure.com",
                   AZURE_OPENAI_DEPLOYMENT=slug), "exec", "Refuse unrelated resource", ok=False)
        assert len(server.connects) == before
        if only is not None:
            return

    for p, (host, _, keyvar, slug, _) in SERVICES.items():
        if only is not None and p != only:
            continue
        e = dict(env, SAKANA_PROVIDER=p, SAKANA_HOME=str(root / p))
        # Keep a second authenticated route available while making the first default.
        # No new session should silently inherit that other route on resume.
        alternate = "groq" if p != "groq" else "xai"
        config = Path(e["SAKANA_HOME"])
        config.mkdir()
        (config / "providers.json").write_text(json.dumps({"providers":[{"builtin":p},{"builtin":alternate}]}))
        server.phase = "tools"
        start = len(server.posts)
        events = check(e, "--model", p + "/" + slug, "exec", "Read note.txt.")
        assert server.posts[start:] == [(p, slug)] * 2
        if only is not None:
            # Focused wire contract case: exactly the same real CLI + two-POST assertion
            # as the full suite. Allows independent, attributable red/green evidence.
            assert not server.errors, server.errors
            return
        sid = next(row["thread_id"] for row in events if row["type"] == "thread.started")
        server.phase = "resume"
        mark = len(server.posts)
        check(dict(e, SAKANA_PROVIDER=alternate), "exec", "--resume", sid, "What did it say?")
        assert server.posts[mark:] == [(p, slug)], "resume followed the new default"
        before = len(server.connects)
        check(dict(e, **{keyvar:"rotated-fixture-key"}, SAKANA_PROVIDER=alternate),
              "exec", "--resume", sid, "Do not rebind a different credential", ok=False)
        assert len(server.connects) == before, "mismatched account received old conversation"
        start = len(server.connects)
        check({k:v for k,v in e.items() if k != keyvar}, "exec", "No active key", ok=False)
        check(e, "--model", p + "/unsupported-image", "exec", "Do not send", ok=False)
        assert len(server.connects) == start
        if p in ("azure-openai","nvidia-nim"):
            endpoint_var = "AZURE_OPENAI_ENDPOINT" if p=="azure-openai" else "NVIDIA_NIM_BASE_URL"
            new = "https://other.openai.azure.com" if p=="azure-openai" else f"https://{NIM}/other/v1"
            check(dict(e, **{endpoint_var:new}), "exec", "Do not forward", ok=False)
            assert len(server.connects)==start
        for status in (401, 429, 307):
            server.phase = status
            mark = len(server.posts)
            check(e, "exec", "No retries or redirect", ok=False)
            assert server.posts[mark:] == [(p, slug)]
        server.phase = "cancel"
        server.pending.clear()
        server.release.clear()
        mark = len(server.posts)
        with subprocess.Popen([binary,"--json","exec","Cancel the pending read."],env=e,cwd=work,
                              stdout=subprocess.PIPE,stderr=subprocess.PIPE) as process:
            try:
                assert server.pending.wait(35), "did not reach streaming inference for cancellation"
                process.send_signal(signal.SIGINT)
                output,_=process.communicate(timeout=15)
                rows = [json.loads(line) for line in output.splitlines()]
                assert process.returncode == 130 and rows[-1]["type"] == "turn.failed" and "interrupted" in rows[-1]["error"]["message"]
                assert b'"item.started"' not in output and b'"item.completed"' not in output
            finally:
                if process.poll() is None: process.kill()
                server.release.set()
        assert server.posts[mark:] == [(p,slug)]
        if p=="nvidia-nim":
            server.phase="private"
            mark = len(server.posts)
            check(e, "exec", "Refuse private replay model", ok=False,
                  expected_error="NVIDIA NIM returned private reasoning")
            assert server.posts[mark:] == [(p, slug)]
    # Hosted NIM is not a configurable route alias, and uses no self-hosted key by default.
    hosted = {k:v for k,v in env.items() if k not in
              ("NVIDIA_NIM_BASE_URL","NVIDIA_NIM_MODELS","OMS_NVIDIA_KEY_ENDPOINT")}
    server.phase = "tools"
    before = len(server.posts)
    check(dict(hosted,SAKANA_PROVIDER="nvidia-nim",SAKANA_HOME=str(root/"hosted-nim")),
          "exec","Read note.txt.")
    assert server.posts[before:] == [("nvidia-nim", HOSTED_NIM_MODEL)] * 2
    assert not server.errors, server.errors
    assert set(server.connects) <= {service[0] + ":443" for service in SERVICES.values()} | {HOSTED_NIM + ":443"}
    for path in (work/".sakana").rglob("*.jsonl"):
        assert all(word.encode() not in path.read_bytes() for word in [*KEYS.values(), PRIVATE])

    home=root/"interactive-home"
    home.mkdir()
    env=dict(env,HOME=str(home))
    for p, (host, _, _, slug, label) in SERVICES.items():
        with terminal(binary,env,work) as (send,see,_,submit,_):
            select_service(send,see,submit,label)
            see("environment key")
            send(b"\r")
            see("Use /model to select a model.")
            submit("/model "+p+"/"+slug)
            see("Model")
        state=json.loads((home/".sakana/state.json").read_text())
        assert (state["provider"],state["model"]) == ("builtin/"+p,slug),state

    # Fresh Azure/NIM login with no provider variables: enter actual endpoint,
    # deployment/model and masked key, then reopen with *no* ambient API key.
    for p, variables in [("azure-openai",("AZURE_OPENAI_ENDPOINT","AZURE_OPENAI_DEPLOYMENT","OMS_AZURE_KEY_ENDPOINT")),
                         ("nvidia-nim",("NVIDIA_NIM_BASE_URL","NVIDIA_NIM_MODELS","OMS_NVIDIA_KEY_ENDPOINT"))]:
        host, base, keyvar, slug, label=SERVICES[p]
        newhome=root/("wizard-"+p)
        newhome.mkdir()
        fresh={k:v for k,v in env.items() if k not in (*variables,keyvar)}
        fresh["HOME"]=str(newhome)
        endpoint=f"https://{host}" + (base if p=="nvidia-nim" else "")
        with terminal(binary,fresh,work) as (send,see,paste,submit,_):
            select_service(send,see,submit,label)
            see("HTTPS resource / inference endpoint")
            paste(endpoint);send(b"\r")
            see("Tool-capable deployment or model IDs")
            paste(slug);send(b"\r")
            see("API key (hidden)")
            send(b"\x1b")
            see("Sign-in cancelled")
        assert not (newhome/".sakana/provider-routes"/(p+".json")).exists()
        with terminal(binary,fresh,work) as (send,see,paste,submit,_):
            select_service(send,see,submit,label)
            see("HTTPS resource / inference endpoint")
            paste(endpoint);send(b"\r")
            see("Tool-capable deployment or model IDs")
            paste(slug);send(b"\r")
            see("API key (hidden)")
            paste(KEYS[p]);send(b"\r")
            see("Use /model to select a model.")
            submit("/model "+p+"/"+slug)
            see("Model")
        server.phase="tools"
        before=len(server.posts)
        check(fresh,"exec","Read note.txt.")
        assert server.posts[before:]==[(p,slug)]*2
        # Reconfiguring just the destination cannot borrow that saved key.
        other="https://other.openai.azure.com" if p=="azure-openai" else f"https://{NIM}/elsewhere/v1"
        before=len(server.connects)
        check(dict(fresh,**{variables[0]:other,variables[1]:slug}),"exec","No forwarding",ok=False)
        assert len(server.connects)==before

    # Two independent local write failures. Keep a previously selected xAI
    # profile intact across a failed login and the next process. No directory
    # permissions or actual user credential files are involved.
    p="azure-openai"
    host,_,keyvar,slug,label=SERVICES[p]
    for broken,notice in [("credentials.lock","open credentials lock"),("provider-routes","remember selected provider route")]:
        h=root/("broken-"+broken)
        cfg=h/".sakana"
        cfg.mkdir(parents=True)
        (cfg/"state.json").write_text(json.dumps({"provider":"builtin/xai","model":"grok-4.7","active":True}))
        prefs=(cfg/"state.json").read_bytes()
        if broken=="credentials.lock": (cfg/broken).mkdir()
        else: (cfg/broken).write_text("not a directory")
        fresh={k:v for k,v in env.items() if k not in
               (keyvar,"AZURE_OPENAI_DEPLOYMENT","AZURE_OPENAI_ENDPOINT","OMS_AZURE_KEY_ENDPOINT")}
        fresh["HOME"]=str(h)
        with terminal(binary,fresh,work) as (send,see,paste,submit,_):
            select_service(send,see,submit,label)
            see("HTTPS resource / inference endpoint")
            paste("https://"+host);send(b"\r")
            see("Tool-capable deployment or model IDs")
            paste(slug);send(b"\r")
            see("API key (hidden)")
            paste(KEYS[p]);send(b"\r")
            see(notice)
        assert (cfg/"state.json").read_bytes()==prefs
        assert not (cfg/"provider-routes/azure-openai.json").exists()
        assert not (cfg/"enabled-providers/azure-openai").exists()
        server.phase="tools"
        mark=len(server.posts)
        check(fresh,"exec","Read note.txt.")
        assert server.posts[mark:]==[("xai","grok-4.7")]*2


if __name__=="__main__":
    with tempfile.TemporaryDirectory() as tmp:
        root=Path(tmp)
        with http.server.ThreadingHTTPServer(("127.0.0.1",0),Proxy) as s:
            s.hosts={v[0] for v in SERVICES.values()} | {HOSTED_NIM}
            s.tls=ephemeral_tls(root,s.hosts)
            s.posts,s.errors,s.connects,s.model_api=[],[],[],API
            s.pending,s.release=threading.Event(),threading.Event()
            threading.Thread(target=s.serve_forever,daemon=True).start()
            try:
                only = sys.argv[2] if len(sys.argv) > 2 else None
                if only is not None and only not in {*SERVICES, "azure-first-login"}:
                    raise ValueError("unknown provider test case")
                run_suite(os.path.abspath(sys.argv[1]),root,s,only)
            finally:s.release.set();s.shutdown()
    print("PASS:", only + " direct CLI function wire contract" if only else
          "five direct-provider CLI tool/resume, login, error, cancellation and isolation fixtures")
