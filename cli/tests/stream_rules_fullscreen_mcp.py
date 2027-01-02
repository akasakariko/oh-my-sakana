"""Default fullscreen OMS: a real MCP decision survives exactly one streamed correction."""
import json
from pathlib import Path
import re
import sys
import tempfile
import threading
import traceback

from fullscreen import ALT_ENTER, SYNC_END, Responses, setup, user_prompts
from inline_grid import InlineGrid
from login_picker import terminal
from mcp_session import journal_rows, listener
from mcp_session_fixture import HttpMcp
from stream_rules_fixture_auth import (
    bind_loopback_fixture_key, has_loopback_fixture_auth, require_files_backend_flag,
    rewrite_fixture_config, verify_loopback_fixture_key,
)

require_files_backend_flag(sys.argv)

RULE, PATTERN = "public-fish", "禁🐟STOP"
CUE = "Keep only the verified fixture outcome."
DRAFT = "uncommitted fixture tail"
OLD_PARAGRAPH = "DiscardedOriginalParagraph"
BAD_PARAGRAPH, BAD_TAIL = "DiscardedCorrectionParagraph", "DiscardedCorrectionTail"
HIDDEN = "hidden-title-fixture"
DRAFT_MARKERS = (OLD_PARAGRAPH, DRAFT, BAD_PARAGRAPH, BAD_TAIL, HIDDEN, PATTERN)
FIRST, FOLLOW = "Check the fixture echo.", "Continue the fixture."
CALL_ID = "call_fullscreen_fixture"
FRESH = "Fresh human turn completed."
ACCEPTED_STEP = "SettledStepBeforeMcp"
LIMIT, COLUMNS = 45, 132


def exchange(body):
    return [item for item in body["input"]
            if item.get("type") in ("function_call", "function_call_output")]


def reported_outcome(body):
    """Generate the reply only from what OMS actually sent back to the model."""
    result = json.dumps(exchange(body)[-1]["output"])
    match = re.search(r"http says ping / ([a-f0-9]{24})", result)
    if match:
        return "Confirmed receipt " + match.group(1)
    assert "mcp request denied" in result.lower(), result
    return "Confirmed no call: denied."


class Model(Responses):
    def start_stream(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Connection", "close")
        self.end_headers()

    def frame(self, kind, **fields):
        payload = json.dumps(dict(type=kind, **fields), ensure_ascii=False)
        self.wfile.write(("data: " + payload + "\n\n").encode())
        self.wfile.flush()

    def delta(self, *parts):
        for part in parts:
            self.frame("response.output_text.delta", delta=part)

    def wait_for_client_close(self, done):
        # No response.completed, DONE or EOF from the fixture. The old
        # generation must close its connection without another incoming byte.
        self.connection.settimeout(LIMIT)
        try:
            assert self.connection.recv(1) == b"", "unexpected data on held stream"
        except ConnectionResetError:
            pass
        done.set()

    def authorized(self):
        if has_loopback_fixture_auth(self.headers, self.server):
            return True
        self.server.errors.append("synthetic model fixture authorization mismatch")
        self.send_error(401)
        return False

    def do_GET(self):
        if self.path == "/models" and not self.authorized():
            return
        super().do_GET()

    def do_POST(self):
        if self.path != "/responses":
            return self.send_error(404)
        if not self.authorized():
            return
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        server = self.server
        with server.lock:
            index = len(server.posts)
            server.posts.append(body)
        try:
            self.start_stream()
            if index == 0:
                # Ask only for a tool actually offered by this OMS instance.
                [name] = [t["name"] for t in body["tools"] if t.get("name", "").startswith("mcp_")]
                call = {"type": "function_call", "call_id": CALL_ID, "name": name,
                        "arguments": json.dumps({"text": "ping"}), "status": "completed"}
                # Positive control: a previously accepted assistant step and
                # its actual tool exchange must survive removal of later drafts.
                message = {"type": "message", "role": "assistant", "status": "completed",
                           "content": [{"type": "output_text", "text": ACCEPTED_STEP}]}
                self.delta(ACCEPTED_STEP)
                self.frame("response.output_item.done", output_index=0, item=message)
                self.frame("response.output_item.done", output_index=1, item=call)
                self.frame("response.completed", response={"output": [message, call]})
            elif index == 1:
                self.delta("<!", "--pr", 'agma[@std/session-title] {"title":"',
                           HIDDEN + " 禁", "🐟ST", 'OP"}-', "-> ", OLD_PARAGRAPH + "\n\n", DRAFT)
                assert server.release_match.wait(LIMIT), "no user-visible draft after hidden pragma"
                self.delta(" 禁", "🐟ST", "OP")
                self.wait_for_client_close(server.original_closed)
            elif index == 2:
                server.correction_request.set()
                assert server.release_answer.wait(LIMIT), "named retry was not displayed"
                if server.repeat:
                    self.delta(BAD_PARAGRAPH + "\n\n", BAD_TAIL + " 禁", "🐟S", "TOP")
                    self.wait_for_client_close(server.correction_closed)
                else:
                    self.delta(reported_outcome(body))
                    self.frame("response.completed", response={})
            elif index == 3:
                self.delta(FRESH)
                self.frame("response.completed", response={})
            else:
                raise AssertionError(f"unexpected model request {index + 1}")
        except Exception:
            server.errors.append(traceback.format_exc())
            self.close_connection = True


def install(root, model, mcp):
    work, env = setup(root, model)  # synthetic HOME/provider; outbound proxies terminate on loopback
    bind_loopback_fixture_key(env, model)
    declaration = f'transport="streamable-http"\nurl="http://127.0.0.1:{mcp.server_port}/mcp"\n'
    project_default = b"[runtime.middleware_activation]\nenabled = false\n"
    rewrite_fixture_config(work / ".sakana/config.toml", project_default,
                           project_default + ("[runtime.mcp.servers.lake]\n" + declaration).encode())
    user_default = b"[runtime.client]\nweb_search = false\n"
    rule_config = f'''[runtime.stream_rules]
enabled = true
[[runtime.stream_rules.rules]]
name = "{RULE}"
pattern = "{PATTERN}"
correction = "{CUE}"
'''
    rewrite_fixture_config(Path(env["SAKANA_HOME"]) / "config.toml", user_default,
                           user_default + rule_config.encode())
    # The operator profile must be outside both the workspace and shared tmp.
    # No pre-approved argument grants: every operation needs the real modal.
    profile = root / "operator.toml"
    rewrite_fixture_config(profile, None,
                           ('[[server]]\nscope="workspace"\nname="lake"\ntools=["echo"]\n' + declaration).encode())
    profile.chmod(0o600)
    return work, env, profile


def fullscreen(see, wire, label, *, present=(), absent=(), composer=None, modal=False):
    """Inspect current alternate-screen cells, not text left in the raw history."""
    last = []

    def ready(_new_bytes):
        end = len(wire)
        if not modal:
            # Ordinary OMS frames are synchronized. The actionable modal
            # explicitly ends synchronization *before* painting its key hint.
            stop = wire.rfind(SYNC_END)
            if stop == -1:
                return False
            end = stop + len(SYNC_END)
        grid = InlineGrid(36, COLUMNS, keep_history=True)
        grid.feed(wire[:end])
        lines = grid.lines()
        last[:] = [line for line in lines if line]
        if grid.buffer_type != "alternate":
            return False
        return (all(any(word in row for row in lines) for word in present)
                and not any(word in row for word in absent for row in lines)
                and (composer is None or composer in lines[grid.r]))

    try:
        see(label, timeout=LIMIT, matches=ready)
    except AssertionError as err:
        raise AssertionError((label, last)) from err
    return last


def run(binary, allow, repeat):
    # Private fixture under the owner's home, as required by profile admission;
    # not the real home or a real workspace. Peers have no stdio/shell or accounts.
    with tempfile.TemporaryDirectory(dir=Path.home(), prefix=".oms-rule-test-") as tmp, \
            listener(HttpMcp) as mcp, listener(Model) as model:
        root = Path(tmp)
        mcp.journal = root / "journal"
        model.repeat, model.posts, model.errors = repeat, [], []
        model.lock = threading.Lock()
        model.release_match, model.release_answer = threading.Event(), threading.Event()
        model.original_closed, model.correction_closed = threading.Event(), threading.Event()
        model.correction_request = threading.Event()
        work, env, profile = install(root, model, mcp)
        verify_loopback_fixture_key(env, model)
        args = ("--permission-mode", "read-only", "--no-web-search", "--mcp-profile", str(profile))

        def calls():
            return [r for r in journal_rows(mcp.journal) if r.get("method") == "tools/call"]

        try:
            with terminal(binary, env, work, *args, columns=COLUMNS) as (key, see, paste, _, wire):
                def screen(label, **kwargs):
                    return fullscreen(see, wire, label, **kwargs)

                def human(prompt):
                    paste(prompt)
                    screen("fresh draft: " + prompt, composer=prompt)
                    key(b"\r")

                screen("initial fullscreen composer", composer="Ask OMS")
                assert ALT_ENTER in wire
                human(FIRST)
                screen("exact MCP approval", modal=True, present=("MCP tool approval", "lake",
                       "Tool: echo", 'Arguments: {"text":"ping"}', "F8 allow once", "enter/esc deny"))
                assert any(r.get("method") == "tools/list" and r.get("transport") == "http"
                           for r in journal_rows(mcp.journal)), "MCP discovery never reached the local peer"
                assert len(model.posts) == 1 and not calls(), "MCP executed before the keyboard decision"
                key(b"\x1b[19~" if allow else b"\r")

                # The title contains the *same* literal, split across SSE events.
                # Seeing subsequent visible text while its stream remains open
                # proves the hidden match did not trigger the retry.
                screen("hidden pragma did not interrupt streaming", present=(OLD_PARAGRAPH, DRAFT, "esc interrupt"),
                       absent=(RULE, HIDDEN, PATTERN, "MCP tool approval"))
                assert len(model.posts) == 2 and not model.correction_request.is_set()
                original, after_tool = model.posts
                assert list(user_prompts(original)) == list(user_prompts(after_tool)) == [FIRST]
                assert original["tools"] == after_tool["tools"] and not exchange(original)
                prior = exchange(after_tool)
                assert [(e["type"], e["call_id"]) for e in prior] == [
                    ("function_call", CALL_ID), ("function_call_output", CALL_ID)], prior
                assert prior[0]["name"].startswith("mcp_") and json.loads(prior[0]["arguments"]) == {"text": "ping"}
                observed = calls()
                if allow:
                    [entry] = observed
                    assert (entry["transport"], entry["name"], entry["args"]) == ("http", "echo", {"text": "ping"})
                    receipt = entry["receipt"]
                    assert re.fullmatch(r"http says ping / [a-f0-9]{24}", receipt)
                    assert receipt in json.dumps(prior[1]["output"])
                else:
                    assert not observed and "mcp request denied" in json.dumps(prior[1]["output"]).lower()

                model.release_match.set()
                retry_rows = screen("named rule before correction answer",
                                    present=(f"Stream rule '{RULE}'", "text-only correction"),
                                    absent=("MCP tool approval",))
                assert model.correction_request.wait(LIMIT) and model.original_closed.wait(LIMIT)
                assert len(model.posts) == 3
                correction = model.posts[2]
                assert not correction.get("tools") and exchange(correction) == prior
                first, control = user_prompts(correction)
                assert first == FIRST and CUE in control and RULE in control
                correction_input = json.dumps(correction["input"], ensure_ascii=False)
                assert all(tag not in correction_input for tag in DRAFT_MARKERS)
                expected = reported_outcome(correction)
                model.release_answer.set()
                terminal_text = (f"Stream rule '{RULE}': stopped",) if repeat else (expected,)
                settled_rows = screen("correction settled", present=terminal_text, composer="Ask OMS",
                                      absent=("esc interrupt", "MCP tool approval"))
                if repeat:
                    assert model.correction_closed.wait(LIMIT)
                assert len(model.posts) == 3 and calls() == observed, "unrequested retry or tool replay"

                human(FOLLOW)
                follow_rows = screen("second physical human turn completed", present=(FRESH,),
                                     composer="Ask OMS", absent=("esc interrupt", "MCP tool approval"))
                assert len(model.posts) == 4 and not model.errors, (len(model.posts), model.errors)
                follow = model.posts[3]
                assert follow["tools"] == original["tools"] and list(user_prompts(follow)) == [FIRST, FOLLOW]
                assert exchange(follow) == prior and calls() == observed
                history = json.dumps(follow["input"], ensure_ascii=False)
                assert all(tag not in history for tag in (*DRAFT_MARKERS, CUE, RULE))
                assert (expected in history) == (not repeat)
                assert history.count(ACCEPTED_STEP) == 1 and correction_input.count(ACCEPTED_STEP) == 1
                for rows in (retry_rows, settled_rows, follow_rows):
                    assert sum(row.count(ACCEPTED_STEP) for row in rows) == 1, (
                        "lost or duplicated the earlier completed assistant step", rows)
                # A blank line commits ordinary Markdown before the turn ends;
                # a rejected draft must not remain as a settled assistant reply.
                # Check each completed frame, not previously printed PTY bytes.
                # Defer these assertions until the wire/history checks above so
                # a rendering regression is distinguishable from a real replay.
                stale = [(stage, marker) for stage, rows in (("named retry", retry_rows),
                         ("terminal outcome", settled_rows), ("following human turn", follow_rows))
                         for marker in DRAFT_MARKERS if any(marker in row for row in rows)]
                assert not stale, ("discarded draft left as assistant output on screen", stale)
        finally:
            model.release_match.set()
            model.release_answer.set()


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: stream_rules_fullscreen_mcp.py OMS --files-backend")
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    for allow, repeat in [(True, False), (False, False), (True, True)]:
        run(binary, allow, repeat)
        print(f"fullscreen MCP: {'F8 allow' if allow else 'Enter deny'}, "
              f"{'repeat stopped' if repeat else 'corrected'}, 4 model POSTs / 2 human turns", flush=True)
