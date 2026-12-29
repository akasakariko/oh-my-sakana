"""Actual interactive UI + actual private scheduler, using the non-shipping
inherited-stream test twin. This harness never creates events/check results
or issues approval out-of-band: it observes terminal receipts and supplies
only synthetic provider HTTP replies on the sealed stream pool.

python3 -B cli/tests/swarm_live_board_driver.py /abs/nonshipping-twin [case...]
"""
import contextlib
import hashlib
import json
import os
from pathlib import Path
import pty
import re
import select
import socket
import struct
import sys
import tempfile
import termios
import time
import fcntl
from unittest.mock import patch

from fullscreen import ALT_ENTER, ALT_LEAVE, PAGE_DOWN, SHELL, Screen, caret_has, has
from pty_cleanup import close_pty_child
from swarm_board import F7, ESC, empty_composer
from swarm_consent import composer_command, enter_code, receive_approval_view
from swarm_headless_driver import unquote
from swarm_live_board import (F9, MODEL, PROJECT_TITLE, ROLE_TITLE, DRAFT, rows_text,
                              pending, quiet, setup_open, setup_field, setup_choice, setup_review)
from swarm_project import submit_project_command
from swarm_tui_wire import SealedLoopbackPool

KEY = "inert-oms199-tui-never-a-provider-key"
CHECK_TITLE = "Approve one exact enrolled built-in check"
EXPORT_TITLE = "Swarm reviewed private patch export"
BASE = "raw => raw\n"
BAD = "raw => JSON.stringify(9)\n"
A = "raw => JSON.stringify(JSON.parse(raw) * 2)\n"
B = "raw => JSON.stringify(JSON.parse(raw) * 3)\n"
A_CORRECTED = A + "// correction-marker-199\n"
CORRECTION = "A only: append correction-marker-199"
UNSELECTED = "UNSELECTED_ACTIVE_BOARD_199"
CANCELLED_CORRECTION = "cancelled-draft-local-199"
OUTSIDE = BASE + "// outside original edit survives\n"
CASES = ("targeted", "repair", "reject", "stop_inflight")
COUNT_PATH, GENERATION_PATH = "/v1/responses/input_tokens", "/v1/responses"
BUDGET = 100
COUNT, OUTPUT = 3, 2
CAP = BUDGET // 4


def digest(data):
    return hashlib.sha256(data).hexdigest()


def packed(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=True).encode()


class Wire:
    """The peer is an independent byte observer, never a scheduler adapter."""
    def __init__(self, sockets):
        self.sockets = sockets
        self.cursor = 0
        self.frames = []
        self.held = None
        self.run_id = None
        self.correction_seq = None
        self.checked = []
        self.export_sha = None

    def bind_run(self, run_id):
        assert re.fullmatch("project-[a-f0-9]{32}",run_id)
        if self.run_id is None:
            self.run_id=run_id
        assert run_id==self.run_id, "request from a different private-project run"

    def assert_quiet(self):
        for sock in self.sockets[self.cursor:]:
            if select.select([sock], [], [], 0)[0]:
                assert not sock.recv(1, socket.MSG_PEEK), "unapproved request reached peer"

    def take(self, path, expected_body):
        assert self.cursor < len(self.sockets), "sealed stream pool exhausted"
        sock = self.sockets[self.cursor]
        # Any frame on a later slot is an unauthorized/reordered exchange.
        until = time.monotonic() + 8
        data = bytearray()
        head_end, length = None, None
        while length is None or len(data) < head_end + length:
            left = until - time.monotonic()
            assert left > 0, ("HTTP request did not reach expected slot", self.cursor, path)
            readable = select.select(list(self.sockets[self.cursor:]), [], [], min(.1, left))[0]
            for other in readable:
                if other is not sock:
                    assert not other.recv(1, socket.MSG_PEEK), "out-of-order HTTP exchange"
            if sock not in readable:
                continue
            part = sock.recv(65536)
            assert part, "approved exchange closed before its exact request"
            data.extend(part)
            assert len(data) <= 140_000
            if head_end is None and b"\r\n\r\n" in data:
                header, _, _ = data.partition(b"\r\n\r\n")
                head_end = len(header) + 4
                first, *lines = header.decode("ascii").split("\r\n")
                assert first == f"POST {path} HTTP/1.1", first
                headers = {}
                for line in lines:
                    name, value = line.split(":", 1)
                    name, value = name.lower(), value.strip()
                    assert name not in headers, "duplicate outbound header"
                    headers[name] = value
                assert headers["host"] == "localhost"
                assert headers["authorization"] == "Bearer "+KEY
                assert headers["content-type"] == "application/json"
                assert "transfer-encoding" not in headers
                length = int(headers["content-length"])
                assert 0 < length <= 131072
        assert head_end is not None and len(data) == head_end+length
        body = bytes(data[head_end:])
        assert body == expected_body, (path, digest(body), digest(expected_body))
        for sentinel in (KEY, DRAFT.split("界")[0], UNSELECTED, CANCELLED_CORRECTION, OUTSIDE.strip()):
            assert sentinel.encode() not in body
        self.frames.append((path, digest(body)))
        self.cursor += 1
        return sock, json.loads(body)

    @staticmethod
    def reply(sock, value):
        body = packed(value)
        head = (f"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n"
                f"content-length: {len(body)}\r\nconnection: close\r\n\r\n").encode()
        sock.sendall(head+body)

    def role(self, raw, response, *, hold=False):
        first, count = self.take(COUNT_PATH, raw[0])
        generation = json.loads(raw[1])
        assert count["model"] == generation["model"] == MODEL
        assert count["input"] == generation["input"] and generation["max_output_tokens"] == CAP
        self.reply(first, {"object":"response.input_tokens","input_tokens":COUNT})
        second, sent = self.take(GENERATION_PATH, raw[1])
        assert sent == generation
        body = {"object":"response","service_tier":"default","id":f"synthetic-{self.cursor}", "model":MODEL,"status":"completed",
                "output":[{"type":"message","role":"assistant","status":"completed",
                           "content":[{"type":"output_text","text":json.dumps(response)}]}],
                "usage":{"input_tokens":COUNT,"output_tokens":OUTPUT,"total_tokens":COUNT+OUTPUT,
                         "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0}}}
        if hold:
            assert self.held is None
            self.held = (second, body)
        else:
            self.reply(second,body)

    def release(self):
        assert self.held is not None
        sock, body = self.held
        self.held = None
        self.reply(sock,body)

    def held_open(self):
        assert self.held is not None
        sock, _ = self.held
        assert not select.select([sock], [], [], 0)[0], "generation already ended before explicit stop/release"

    def held_closed(self):
        assert self.held is not None
        sock, _ = self.held
        assert select.select([sock], [], [], 2)[0] and sock.recv(1) == b"", "held generation did not close after stop"
        self.held = None

    def finish(self):
        # After quit, no unused descriptor may contain an unauthorized frame.
        self.assert_quiet()
        for sock in self.sockets:
            assert select.select([sock], [], [], 2)[0]
            assert sock.recv(1)==b"", "extra HTTP bytes or unretired child descriptor after exit"


@contextlib.contextmanager
def active_terminal(binary, work, env, classic=False):
    cols, height = 120, 48
    with SealedLoopbackPool(count=16) as pool:
        pid, fd = pty.fork()
        if pid == 0:
            try:
                fcntl.ioctl(0,termios.TIOCSWINSZ,struct.pack("HHHH",height,cols,0,0))
                os.chdir(work)
                pool.install_child()
                os.write(1, ("\n".join(SHELL)+"\n").encode())
                args=["--deny-network","--no-web-search","--permission-mode","workspace-write",
                      "--model","openai/"+MODEL]
                if classic:
                    args.append("--classic")
                os.execve(binary,[binary,*args],env)
            except BaseException as err:
                os.write(2, ("fixture startup blocked: "+str(err)).encode())
                os._exit(119)
        try:
            peers=pool.parent_after_fork()
            yield Screen(fd,cols,height,None),Wire(peers)
        finally:
            close_pty_child(pid,fd)


def settled(ui, current):
    # Approval drawing flushes direct writes; wait out a split PTY read instead
    # of letting a partially repainted Page number stand for the whole view.
    deadline=time.monotonic()+2
    while time.monotonic()<deadline:
        pos=len(ui.wire)
        next_state=ui.receive(.045)
        if next_state is not None:
            current=next_state
        if pos==len(ui.wire):
            return current
    raise AssertionError("approval page did not settle")


def pages(ui, title):
    """Capture only actual complete displayed pages. No reads of internal
    approval objects, no fake code, no inference about omitted bytes."""
    view=ui.wait(lambda s:has(s,title) and has(s,"Esc cancels"),title)
    body=[];header=None;current=1
    while True:
        view=settled(ui,view)
        rows=view["live"]
        index=next(i for i,row in enumerate(rows) if re.fullmatch(r"Page \d+/\d+",row.strip()))
        page,total=map(int,re.fullmatch(r"Page (\d+)/(\d+)",rows[index]).groups())
        assert page==current and title in rows[0]
        if header is None:
            header=rows[:index]
        assert rows[:index]==header
        body.extend(rows[index+1:-3])
        if page==total:
            challenge=re.fullmatch(r"Type (\d+) and press Enter to (approve|export) once.",rows[-3])
            assert challenge and "Esc cancels" in rows[-2],view
            return header,body,challenge.group(1)
        assert rows[-3]=="PageDown: next exact scope page" and "Esc cancels" in rows[-2]
        ui.key(PAGE_DOWN)
        current+=1
        view=ui.wait(lambda s:has(s,f"Page {current}/{total}"),"exact next native page")


def role_disclosure(ui, want):
    _,rows,code=pages(ui,ROLE_TITLE)
    text="".join(rows)
    assert f"Role: {want}Provider: openai at https://api.openai.com/v1" in text
    assert f"Selected OpenAI model ID: {MODEL} (provider-managed, not an immutable snapshot)." in text
    assert "Current main model (unchanged): "+'"'+MODEL+'"' in text
    assert f"This role max output: {CAP} tokens." in text
    count_label="Exact count JSON (escaped for safe terminal display):"
    invoke_label="Exact generation JSON (escaped for safe terminal display):"
    first,second=text.split(count_label,1)[1].split(invoke_label,1)
    raw=[unquote(first.encode()),unquote(second.split("One-use local consent.",1)[0].encode())]
    request=json.loads(raw[1])
    payload=json.loads(request["input"][1]["content"])
    return code, raw,payload,json.loads(payload["task"])


def task(file, name):
    return {"id":"repair-"+name,"worker_name":"worker-"+name,"title":"repair "+file,
            "instructions":"repair only the selected function","owned_files":[file],"context_files":[]}


def desired_patch(changes):
    result=[]
    for file,text in sorted(changes.items()):
        lines=text.rstrip("\n").split("\n")
        result.append(f"diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n"
                      f"@@ -1,1 +1,{len(lines)} @@\n-{BASE}"
                      + "".join("+"+line+"\n" for line in lines))
    return "".join(result)


def oracle_hash(name):
    return digest(packed([{"input":2,"expected":4 if name=="a.js" else 6}]))


def expected_checks(files):
    return {f"Pure JS vectors: {file}":f"builtin:pure-js {file} oracle-sha256:{oracle_hash(file)}" for file in files}


def envelope(mode,role,payload,task_text,files,worker_history,reviews,expected_seq=None):
    if role=="coordinator":
        decision=task_text["decision"]
        assert decision["kind"]=="private-project-coordinator-v1"
        assert decision["request"] == "repair synthetic functions"
        assert sorted(decision["selected_paths"])==sorted(files)
        checks=decision["required_check_descriptions"]
        assert {check["name"]:check["command"] for check in checks}==expected_checks(files)
        assert len(checks)==len(files)
        return {"summary":"synthetic plan","tasks":[task(file,file[0]) for file in files],"checks":checks}
    if role=="worker":
        assert task_text["kind"]=="private-project-worker-v1"
        selected=payload["selected_private_files"]
        assert len(selected)==1
        file=selected[0];name=file["name"];round_=task_text["round"]
        assert name in files and task_text["task"]["owned_files"]==[name]
        # The Coordinator intentionally proposes hyphenated worker names.
        # The real host normalizes them to safe underscore roster identities;
        # task IDs keep their hyphen, so assert both independently.
        assert task_text["task"]["worker_name"]=="worker_"+name[0]
        assert task_text["task"]["id"]=="repair-"+name[0]
        before=BASE if round_==1 else (BAD if mode=="repair" else A)
        assert file["text"]==before and file["sha256"]==digest(b"\x01\x00"+before.encode())
        assert not file["executable"] and not file["mode_change_allowed"] and not file["deletion_allowed"]
        assert file["version"]==round_-1
        updates=task_text["board_updates"]
        corrections=[e for e in updates if e["kind"]=="user_correction"]
        if mode=="targeted" and round_==2:
            assert name=="a.js" and len(corrections)==1
            c=corrections[0]
            assert c["target"]=="worker_a" and c["summary"]==c["detail"]==CORRECTION
            assert c["seq"]==expected_seq and c["round"]==1
            after=A_CORRECTED
        else:
            assert not corrections and CORRECTION not in json.dumps(updates)
            after=(BAD if mode=="repair" and round_==1 else (A if name=="a.js" else B))
        worker_history.append((round_,name))
        return {"summary":"synthetic private edit "+name,"handoff_note":None,"edits":[{
            "name":name,"file_id":file["file_id"],"version":file["version"],
            "before_sha256":file["sha256"],"text":after
        }]}
    decision=task_text["decision"]
    assert decision["kind"]=="private-project-reviewer-v1"
    round_=decision["round"]
    assert round_==len(reviews)+1
    statuses={row["name"]:row["status"] for row in decision["check_records"]}
    assert len(statuses)==len(files)
    assert {check["name"]:check["command"] for check in decision["check_records"]}==expected_checks(files)
    assert set(statuses.values())==({"failed"} if mode=="repair" and round_==1 else {"passed"})
    assert all(row.get("exit_code") is None for row in decision["check_records"])
    assert "actual host built-in checks" in decision["check_evidence"]
    exact=decision["exact_diff"]
    changes={name:(BAD if mode=="repair" and round_==1 else
                   A_CORRECTED if mode=="targeted" and round_==2 and name=="a.js" else
                   A if name=="a.js" else B) for name in files}
    assert exact==desired_patch(changes), (exact,desired_patch(changes))
    fingerprint=decision["evidence_sha256"]
    assert re.fullmatch("[a-f0-9]{64}",fingerprint) and fingerprint not in reviews
    reviews.append(fingerprint)
    if mode=="targeted" and round_==2:
        c=[e for e in decision["user_corrections"] if e["summary"]==CORRECTION]
        assert len(c)==1 and c[0]["target"]=="worker_a" and c[0]["seq"]==expected_seq
    return {"approved":True,"summary":"independent synthetic reviewer saw exact check and diff","findings":[]}


def verify_frame_gate(ui,wire,mode,role,files,workers,reviews,*,hold=False,reject=False):
    wait_pending(ui)
    ui.key(F9)
    code,raw,payload,task_text=role_disclosure(ui,role)
    wire.assert_quiet()
    wire.bind_run(task_text["run_id"])
    if reject:
        # Inspect the disclosed offer without recording an execution: only
        # actual subsequently observed HTTP belongs in the witness.
        envelope(mode,role,payload,task_text,files,list(workers),list(reviews),wire.correction_seq)
        ui.key(ESC)
        return
    response=envelope(mode,role,payload,task_text,files,workers,reviews,wire.correction_seq)
    enter_code(ui,code,before_enter=wire.assert_quiet)
    wire.role(raw,response,hold=hold)


def wait_pending(ui):
    # A completed approval can expose a momentary old chat frame while the
    # real successor is still being queued. Observe a settled current frame.
    state=settled(ui,ui.parse(b""))
    return state if pending(state) else ui.wait(pending,"native approval pending")


def check_gate(ui,wire,files,round_):
    wait_pending(ui)
    ui.key(F9)
    _,rows,code=pages(ui,CHECK_TITLE)
    text="".join(rows)
    assert f'Private run: "{wire.run_id}"' in text
    name=re.search(r'Required pure JS function: "([ab]\.js)"',text).group(1)
    assert name in files and (round_,name) not in wire.checked
    assert f"Independent immutable host oracle (1 cases): SHA256 {oracle_hash(name)}" in text
    wire.checked.append((round_,name))
    assert "fresh isolated QuickJS-Wasm" in text and "No imported modules" in text
    assert "Exact generation JSON" not in text
    wire.assert_quiet()
    enter_code(ui,code,before_enter=wire.assert_quiet)


def board(ui,predicate=lambda _: True):
    ui.key(F7)
    ready=lambda s:has(s,"Swarm Board") and predicate(s)
    view=settled(ui,ui.wait(ready,"live board"))
    # Ratatui may write the header before the lower feed. Demand all
    # predicates of interest in the same observed settled terminal image.
    if not ready(view):
        view=settled(ui,ui.wait(ready,"settled live board"))
    assert ready(view),view
    return view


def historical_failure(state):
    return any(re.search(r"r1 .*\(check fail\)",line) for line in state["live"])


def targeted_correction(ui):
    view=board(ui,lambda s:has(s,"worker_a") and has(s,"worker_b"))
    quiet(ui)
    def filtered(state):
        match=re.search(r"filter: ?([a-z_-]+)",rows_text(state))
        return match.group(1) if match else None
    for _ in range(8):
        prior=filtered(view)
        if prior=="worker_a":
            break
        ui.key(b"f")
        view=settled(ui,ui.wait(lambda s:has(s,"Swarm Board") and filtered(s) not in (None,prior),
                     "cycle visible worker filter"))
    assert filtered(view)=="worker_a",view
    ui.key(b"c")
    view=ui.wait(lambda s:has(s,"worker_a") and has(s,"enter send"),"correction to worker_a")
    ui.paste(CANCELLED_CORRECTION)
    ui.wait(lambda s:has(s,CANCELLED_CORRECTION),"unsubmitted correction")
    ui.key(ESC)
    ui.wait(lambda s:has(s,"Swarm Board") and not has(s,CANCELLED_CORRECTION),"discard that correction")
    ui.key(b"c")
    ui.wait(lambda s:has(s,"enter send") and has(s,"worker_a"),"new targeted correction")
    ui.paste(CORRECTION)
    ui.wait(lambda s:has(s,CORRECTION),"visible correction")
    ui.key(b"\r")
    view=settled(ui,ui.wait(lambda s:has(s,"correction queued for worker_a") and has(s,"not yet applied")
                 and has(s,CORRECTION),"targeted real board queue receipt"))
    assert sum(CORRECTION in line for line in view["live"])==1
    seq=int(re.search(r"correction queued for worker_a \(#(\d+)\); not yet applied",rows_text(view)).group(1))
    assert has(view,f"#{seq} r1 user (correction) -> worker_a: {CORRECTION}")
    ui.key(ESC)
    ui.wait(caret_has(DRAFT),"Esc keeps ordinary draft while reviewer in flight")
    return seq


def export_patch(ui,wire,scratch,expected):
    ui.wait(caret_has(DRAFT),"main draft restored after the completed run")
    ui.key(b"\x03")
    ui.wait(empty_composer,"clear unsent draft before separate export request")
    composer_command(ui,"/swarm export")
    header,body,code=pages(ui,EXPORT_TITLE)
    header="".join(header)
    digest_shown=re.search(r"SHA-256: ([a-f0-9]{64})",header).group(1)
    dst=Path(os.fsdecode(unquote(header.split("Create new private patch file: ",1)[1]
                    .split("No original checkout writes.",1)[0].encode())))
    # The exported patch pages use Rust escape_default, with literal ASCII
    # spaces. Our fixture patch is ASCII and contains no ambiguous line ends.
    quoted="".join(body).replace(" ",r"\x20")
    data=unquote(('"'+quoted+'"').encode())
    assert data==expected.encode() and digest_shown==digest(data)
    assert dst.parent.parent==scratch and dst.name=="changes.patch"
    assert not dst.exists() and not dst.parent.exists()
    wire.assert_quiet()
    enter_code(ui,code,before_enter=lambda: (wire.assert_quiet(), assert_absent(dst)))
    ui.wait(lambda s:has(s,"Saved private reviewed patch"),"separately confirmed patch export")
    assert dst.read_bytes()==data
    wire.export_sha=digest(data)


def assert_absent(path):
    assert not path.exists() and not path.parent.exists()


def exercise(binary,mode):
    files=["a.js","b.js"] if mode=="targeted" else ["a.js"]
    workers=[]; reviews=[]
    with tempfile.TemporaryDirectory(prefix="oms199-active-ui-") as temp:
        root=Path(temp);work=root/"project";config=root/"config";scratch=root/"temp"
        for directory in (work,config,scratch):
            directory.mkdir(mode=0o700)
        (work/".sakana").mkdir(mode=0o700)
        (work/".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
        for file in files:
            (work/file).write_text(BASE)
        (work/"unused.txt").write_text(UNSELECTED)
        env={"HOME":temp,"SAKANA_HOME":str(config),"TMPDIR":str(scratch),"TEMP":str(scratch),"TMP":str(scratch),
             "PATH":os.defpath,"TERM":"xterm-256color","CI":"1","SAKANA_THEME":"dark",
             "SAKANA_PROVIDER":"openai","OPENAI_API_KEY":KEY}
        if mode=="repair":
            # An ordinary operator can type only the task: these are the
            # user's inert local test-profile limits, not preselected checks.
            (config/"config.toml").write_text(
                "[runtime.swarm]\ndefault_preset = 'balanced'\n"
                "[runtime.swarm.presets.balanced]\nmax_agents = 1\nmax_rounds = 2\ntoken_budget = 100\n")
        cmd="/swarm "+" ".join(f"--project-file {file}" for file in files)+" "+" ".join(
            f'--check-js {file} [{{"input":2,"expected":{4 if file=="a.js" else 6}}}]' for file in files)
        cmd+=" --budget 100 --agents 1 --rounds 2 repair synthetic functions"
        with patch.object(Screen,"receive",receive_approval_view):
            with active_terminal(binary,work,env) as (ui,wire):
                ui.wait(empty_composer,"local selected synthetic primary")
                if mode in ("repair", "targeted"):
                    # Positive runs start from the ordinary no-manifest entry.
                    # Explicit-manifest coverage stays in both denial cases.
                    setup_open(ui, "/swarm repair synthetic functions" if mode=="repair" else
                               "/swarm --budget 100 --agents 1 --rounds 2 repair synthetic functions")
                    setup_field(ui, " ".join(files))
                    for file in files:
                        setup_choice(ui, file)
                        ui.key(b"s")
                        ui.wait(lambda s: has(s, "Your JS cases for "+file+":"), "user-owned test cases")
                        setup_field(ui, packed([{"input":2,"expected":4 if file=="a.js" else 6}]).decode())
                    wire.assert_quiet()
                    setup_review(ui)
                else:
                    submit_project_command(ui,cmd)
                _,body,code=pages(ui,PROJECT_TITLE)
                for file in files:
                    assert "Read and stage privately: "+file in "".join(body)
                assert "Required pure JS function" in "".join(body)
                wire.assert_quiet()
                assert not list(scratch.glob("oms-swarm-tree-*"))
                enter_code(ui,code,before_enter=wire.assert_quiet)
                wait_pending(ui)
                (work/"a.js").write_text(OUTSIDE)
                ui.paste(DRAFT)
                ui.wait(caret_has(DRAFT),"ordinary draft while plan queued")
                verify_frame_gate(ui,wire,mode,"coordinator",files,workers,reviews)
                wait_pending(ui)
                if mode=="reject":
                    verify_frame_gate(ui,wire,mode,"worker",files,workers,reviews,reject=True)
                elif mode=="stop_inflight":
                    verify_frame_gate(ui,wire,mode,"worker",files,workers,reviews,hold=True)
                    board(ui,lambda s:has(s,"worker_a"))
                    quiet(ui)
                    wire.held_open()
                    ui.key(b"x")
                    ui.wait(lambda s:has(s,"cancelled") and has(s,"Swarm Board")
                            and has(s,"Stopped run accounting") and has(s,"5 confirmed tok")
                            and has(s,"28 held unconfirmed") and has(s,"1 submitted / 0 reserved"),
                            "joined cancellation separates settled and held tokens")
                    wire.held_closed()
                    ui.key(ESC)
                else:
                    for _ in files:
                        verify_frame_gate(ui,wire,mode,"worker",files,workers,reviews)
                    for _ in files:
                        check_gate(ui,wire,files,1)
                    wait_pending(ui)
                    first_board=board(ui,lambda s:has(s,"r1 checks:") and has(s,"Approval pending")
                        and (has(s,"1 fail") and historical_failure(s) if mode=="repair" else has(s,"2 pass")))
                    assert has(first_board,"1 fail" if mode=="repair" else "2 pass"),first_board
                    if mode=="repair":
                        assert historical_failure(first_board),first_board
                    ui.key(ESC)
                    ui.wait(caret_has(DRAFT),"restore unsent draft before first review")
                    verify_frame_gate(ui,wire,mode,"reviewer",files,workers,reviews,hold=(mode=="targeted"))
                    if mode=="targeted":
                        wire.held_open()
                        wire.correction_seq=targeted_correction(ui)
                        wire.held_open()
                        wire.release()
                    wait_pending(ui)
                    state=board(ui,lambda s:has(s,"worker_a") and has(s,"Approval pending")
                        and has(s,"r2 checks pending") and (mode!="repair" or historical_failure(s)))
                    assert has(state,"r2 checks pending"),state
                    if mode=="repair":
                        assert historical_failure(state),state
                        assert not has(state,"r2 checks:"),state
                    ui.key(ESC)
                    ui.wait(caret_has(DRAFT),"repair approval leaves draft intact")
                    verify_frame_gate(ui,wire,mode,"worker",files,workers,reviews)
                    for _ in files:
                        check_gate(ui,wire,files,2)
                    verify_frame_gate(ui,wire,mode,"reviewer",files,workers,reviews)
                    ui.wait(lambda s:has(s,"Reviewed private patch ready") and caret_has(DRAFT)(s),"verified after new check/reviewer")
                    state=board(ui,lambda s:has(s,"verified") and has(s,f"{len(files)} pass") and has(s,"0 fail"))
                    assert has(state,f"{len(files)} pass") and has(state,"0 fail"),state
                    assert len(reviews)==2 and len(set(reviews))==2
                    assert sorted(workers)==sorted([(1,file) for file in files]+[(2,"a.js")]),workers
                    assert sorted(wire.checked)==sorted((r,file) for r in (1,2) for file in files)
                    ui.key(ESC)
                    assert len(wire.frames)==(12 if mode=="targeted" else 10)
                    expected=desired_patch({file:(A_CORRECTED if mode=="targeted" and file=="a.js" else A if file=="a.js" else B) for file in files})
                    export_patch(ui,wire,scratch,expected)
                if mode in ("reject","stop_inflight"):
                    ui.wait(lambda s:has(s,"cancelled") and caret_has(DRAFT)(s),"cancellation preserved draft")
                    wire.assert_quiet()
                    assert not list(scratch.glob("oms-swarm-export-*"))
                    assert len(wire.frames)==(2 if mode=="reject" else 4)
                    ui.key(b"\x03")
                    ui.wait(empty_composer,"clear only the ordinary draft")
                    composer_command(ui,"/swarm status")
                    labels = (
                        ("Budget limit: 100 tokens", "5 confirmed tok", "28 held unconfirmed",
                         "1 submitted / 0 reserved", "Held tokens are reservations, not confirmed billed usage.",
                         "Confirmed breakdown: in 3 · cached 0 · out 2",
                         "coordinator: 5 confirmed tok", "worker: 28 held unconfirmed")
                        if mode=="stop_inflight" else
                        ("Budget: 5 / 100 tokens", "coordinator: 5 tok (1 req)")
                    )
                    # The previous compact chat row can already show the
                    # settled totals. Wait for the actual status panel and
                    # every requested row, not a partial synchronized paint.
                    status=ui.wait(lambda s:has(s,"Swarm status") and has(s,"cancelled")
                                   and all(has(s,label) for label in labels),
                                   "actual cancelled status panel retains accounting")
                    status=settled(ui,status)
                    assert all(has(status,label) for label in labels),status
                    if mode=="reject":
                        assert not has(status,"tokens held"),status
                    ui.key(ESC)
                    ui.wait(empty_composer,"close status before exiting")
                for file in files:
                    assert (work/file).read_text()==(OUTSIDE if file=="a.js" else BASE)
                assert (work/"unused.txt").read_text()==UNSELECTED
                ended=ui.quit()
                wire.finish()
                assert KEY.encode() not in ui.wire
                assert b"\x1b[3J" not in ui.wire and ui.wire.count(ALT_ENTER)==ui.wire.count(ALT_LEAVE)
                markers=re.findall(r"PRE-OMS-SHELL-\d{2}","\n".join(ended["history"]+ended["live"]))
                assert markers==SHELL
                print(f"active native driver PTY: {mode}; {len(wire.frames)} exact HTTP frames; {len(reviews)} fresh reviewer digests",flush=True)
                # Synthetic correlation evidence only: never print approval
                # codes, raw bodies, local paths, key or original source.
                print("ACTIVE_WIRE "+json.dumps({"mode":mode,"frames":wire.frames,
                    "review_sha256":reviews,"observed_worker_generation":workers,"approved_native_checks":wire.checked,
                    "correction_seq":wire.correction_seq,"export_sha256":wire.export_sha}),flush=True)


if __name__=="__main__":
    if not __debug__:
        raise SystemExit("assertions required")
    binary=str(Path(sys.argv[1]).resolve(strict=True))
    for mode in sys.argv[2:] or CASES:
        assert mode in CASES
        exercise(binary,mode)
