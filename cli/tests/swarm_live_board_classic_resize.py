"""Classic live Worker PTY + resize probe for the sealed non-shipping twin.

Run:
  python3 -B cli/tests/swarm_live_board_classic_resize.py /abs/twin [/abs/@xterm/headless]
Old chat is a synthetic *persisted transcript* replayed normally by OMS,
not manufactured runtime SwarmEvents. On machines without the optional
xterm emulator, the native grid can prove committed historical rows survived
but cannot prove a user's actual non-bottom viewport position.
"""
import contextlib
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import struct
import sys
import tempfile
import termios
from unittest.mock import patch

import swarm_live_board_driver as d
from classic_layout import Session as ClassicSession
from fullscreen import Screen, has, caret_has, ALT_ENTER, ALT_LEAVE, SHELL
from pty_cleanup import close_pty_child
from swarm_tui_wire import SealedLoopbackPool

HISTORY_ROWS = [f"PAST-CHAT-ANCHOR-{i:02d}" for i in range(1, 85)]
SESSION = "1777777777777-c0ffee19"
WIDE = (120,48)
NARROW = (36,18)


class HistoryWire(d.Wire):
    def take(self,path,body):
        # The ordinary prior transcript and unsent main draft must never
        # be mistaken for the separately selected private project payload.
        assert b"PAST-CHAT-ANCHOR-" not in body
        return super().take(path,body)


def seed_history(work):
    directory=work/".sakana/sessions"
    directory.mkdir(mode=0o700)
    messages=[
        {"type":"message","ts":1,"role":"user","content":"Original synthetic chat history, already recorded."},
        {"type":"message","ts":2,"role":"assistant","content":"\n\n".join(HISTORY_ROWS)},
        {"type":"message","ts":3,"role":"user","content":"Continue fixture history later"},
        {"type":"message","ts":4,"role":"assistant","content":"Already-recorded prior answer."},
    ]
    path=directory/(SESSION+".jsonl")
    path.write_text("".join(json.dumps(row)+"\n" for row in messages))
    return path


@contextlib.contextmanager
def classic_terminal(binary,work,env,emulator):
    cols,height=WIDE
    with SealedLoopbackPool(count=16) as pool:
        pid,fd=pty.fork()
        if pid==0:
            try:
                fcntl.ioctl(0,termios.TIOCSWINSZ,struct.pack("HHHH",height,cols,0,0))
                os.chdir(work)
                pool.install_child()
                os.write(1,("\n".join(SHELL)+"\n").encode())
                args=["--classic","--deny-network","--no-web-search","--permission-mode","workspace-write",
                      "--model","openai/"+d.MODEL,"resume",SESSION]
                os.execve(binary,[binary,*args],env)
            except BaseException as exc:
                os.write(2,("guarded classic fixture startup blocked: "+str(exc)).encode())
                os._exit(119)
        ui=None
        try:
            wire=HistoryWire(pool.parent_after_fork())
            ui=Screen(fd,cols,height,emulator)
            yield ui,wire
        finally:
            close_pty_child(pid,fd)
            if ui and ui.term is not None:
                ui.term.stdin.close()
                ui.term.wait(timeout=5)


def markers(rows):
    return re.findall(r"PAST-CHAT-ANCHOR-\d{2}","\n".join(rows))


def old_history(state):
    return markers(state.get("history",[]))


def prior_rows(state):
    return markers(state.get("history",[])+state["live"])


def check_anchor(ui,before,emulator):
    """Observe an actual native history anchor, not an invented input stream."""
    committed=old_history(before)
    assert len(committed)>16 and committed==HISTORY_ROWS[:len(committed)]
    anchor=committed[len(committed)//2]
    if emulator is None:
        # This grid models committed scrollback, not native terminal reflow
        # or user scroll offset. The anchored record is truly off-screen,
        # but a real non-bottom viewport cannot be asserted.
        assert not has(before,anchor),before
        return anchor,None
    # Use xterm.js's actual normal buffer viewport. This scroll action is
    # terminal-side: it is not a key sent to the app or a fake App event.
    top=next(i for i,row in enumerate(before["history"]) if anchor in row)
    state=ClassicSession.exchange(ui.term,scroll=top-before["viewport"],exactVisible=True)
    assert state["viewport"] == top < state["base"] and anchor in state["visible"][0],state
    return anchor,state


def assert_restored(ui, label, anchor, scrolled, state):
    # A record can move between scrollback and the live grid during native
    # reflow. The invariant is its content, order and uniqueness across both.
    assert prior_rows(state)==HISTORY_ROWS,(label,prior_rows(state))
    assert state["type"]=="normal" and caret_has(d.DRAFT)(state)
    if scrolled is not None:
        state=ClassicSession.exchange(ui.term,exactVisible=True)
        assert state["viewport"]==scrolled["viewport"]<state["base"], (
            label, "native viewport shifted", scrolled["viewport"],state["viewport"],state["base"])
        assert anchor in state["visible"][0] and state["exactVisible"]==scrolled["exactVisible"], (
            label,"visible history changed",scrolled["visible"],state["visible"])
        assert (state["cursor"],state["column"])==(scrolled["cursor"],scrolled["column"]), (
            label,"main caret shifted",scrolled["cursor"],state["cursor"])


def held_classic_board(ui,wire,emulator):
    # The generation HTTP body has arrived, but no terminal response has
    # been supplied. The real producer and UI are both active.
    wire.held_open()
    before=d.settled(ui,ui.parse(b""))
    assert before["type"]=="normal" and caret_has(d.DRAFT)(before)
    assert prior_rows(before)==HISTORY_ROWS,before
    anchor,scrolled=check_anchor(ui,before,emulator)
    if scrolled is not None:
        # Paired control on this same actual held Worker, not a mock board.
        mark=len(ui.wire)
        fixed=d.board(ui,lambda s:has(s,"worker_a") and has(s,"x stop"))
        assert fixed["type"]=="alternate" and not has(fixed,d.DRAFT)
        wire.held_open()
        ui.key(d.ESC)
        fixed=d.settled(ui,ui.wait(lambda s:s["type"]=="normal" and caret_has(d.DRAFT)(s),
                                  "return from unchanged-size Classic board"))
        assert_restored(ui,"fixed geometry",anchor,scrolled,fixed)
        seq=ui.wire[mark:]
        assert seq.count(ALT_ENTER)==seq.count(ALT_LEAVE)==1 and b"\x1b[3J" not in seq
        wire.held_open()
    entry_offset=len(ui.wire)
    ui.key(d.F7)
    board=d.settled(ui,ui.wait(lambda s:has(s,"Swarm Board") and has(s,"worker_a"),
                               "actual classic Board while Worker generation is still in flight"))
    assert board["type"]=="alternate" and not has(board,d.DRAFT)
    wire.held_open()
    # Resize the physical PTY and the external terminal emulator, not the
    # application's synthetic state. The board remains the sole key owner.
    ui.resize(*NARROW)
    narrow=d.settled(ui,ui.wait(lambda s:len(s["live"])==NARROW[1] and has(s,"Swarm Board")
                                and has(s,"esc back"),"narrow actual active classic Board"))
    assert narrow["type"]=="alternate" and not has(narrow,d.DRAFT)
    assert has(narrow,"x stop"),narrow
    wire.held_open()
    ui.resize(*WIDE)
    wide=d.settled(ui,ui.wait(lambda s:len(s["live"])==WIDE[1] and has(s,"Swarm Board")
                              and has(s,"worker_a") and has(s,"x stop"),
                              "enlarged actual active classic Board"))
    assert wide["type"]=="alternate" and not has(wide,d.DRAFT)
    wire.held_open()
    d.quiet(ui)
    ui.key(d.ESC)
    returned=d.settled(ui,ui.wait(lambda s:s["type"]=="normal" and caret_has(d.DRAFT)(s),
                                  "Esc restores exact unsent classic draft after resize"))
    delta=ui.wire[entry_offset:]
    assert delta.count(ALT_ENTER)==delta.count(ALT_LEAVE)==1
    assert b"\x1b[3J" not in delta, "Board purged prior history"
    assert_restored(ui,"narrow and restore",anchor,scrolled,returned)
    if scrolled is not None:
        print(f"native viewport {scrolled['viewport']} preserved; anchor {anchor} remains row 0; "
              f"all {len(scrolled['visible'])} visible rows match both round trips",flush=True)
    else:
        print(f"committed off-screen history anchor retained exactly: {anchor}; "
              "native viewport position NOT measured (no xterm emulator)",flush=True)
    # Prove that restored draft still owns its input and remains unsent.
    ui.key(b"Z")
    ui.wait(caret_has(d.DRAFT+"Z"),"type once in restored classic draft")
    ui.key(b"\x7f")
    ui.wait(lambda s:caret_has(d.DRAFT)(s) and not has(s,d.DRAFT+"Z"),"remove only the new draft character")
    wire.held_open()
    wire.release()


def exercise(binary,emulator=None):
    with tempfile.TemporaryDirectory(prefix="oms199-classic-live-") as temporary:
        root=Path(temporary);work=root/"project";config=root/"config";scratch=root/"temp"
        for directory in (work,config,scratch):
            directory.mkdir(mode=0o700)
        (work/".sakana").mkdir(mode=0o700)
        (work/".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
        seed_history(work)
        source=work/"a.js"
        source.write_text(d.BASE)
        (work/"unused.txt").write_text(d.UNSELECTED)
        env={"HOME":temporary,"SAKANA_HOME":str(config),"TMPDIR":str(scratch),"TEMP":str(scratch),
             "TMP":str(scratch),"PATH":os.defpath,"TERM":"xterm-256color","CI":"1",
             "SAKANA_THEME":"dark","SAKANA_PROVIDER":"openai","OPENAI_API_KEY":d.KEY}
        command='/swarm --project-file a.js --check-js a.js [{"input":2,"expected":4}] --budget 100 --agents 1 --rounds 2 repair synthetic functions'
        workers=[];reviews=[]
        with patch.object(Screen,"receive",d.receive_approval_view):
            with classic_terminal(binary,work,env,emulator) as (ui,wire):
                old=d.settled(ui,ui.wait(lambda s:s["type"]=="normal" and d.empty_composer(s)
                                 and prior_rows(s)==HISTORY_ROWS,"actual resumed classic chat transcript"))
                assert old_history(old), "prior chat must actually occupy terminal scrollback"
                d.submit_project_command(ui,command)
                _,body,code=d.pages(ui,d.PROJECT_TITLE)
                assert "Read and stage privately: a.js" in "".join(body)
                assert "Required pure JS function" in "".join(body)
                wire.assert_quiet()
                assert not list(scratch.glob("oms-swarm-tree-*"))
                d.enter_code(ui,code,before_enter=wire.assert_quiet)
                d.wait_pending(ui)
                source.write_text(d.OUTSIDE)
                ui.paste(d.DRAFT)
                ui.wait(caret_has(d.DRAFT),"unsent Chinese main composer draft")
                d.verify_frame_gate(ui,wire,"repair","coordinator",["a.js"],workers,reviews)
                d.verify_frame_gate(ui,wire,"repair","worker",["a.js"],workers,reviews,hold=True)
                held_classic_board(ui,wire,emulator)
                # Nothing about the history/resize probe fakes a check or
                # role result. Resume the exact previously approved Worker
                # (first response is the deliberately wrong edit).
                d.check_gate(ui,wire,["a.js"],1)
                d.wait_pending(ui)
                first=d.board(ui,lambda s:has(s,"r1 checks:") and has(s,"1 fail") and d.historical_failure(s))
                assert d.historical_failure(first)
                ui.key(d.ESC)
                ui.wait(caret_has(d.DRAFT),"draft after actual failed check")
                d.verify_frame_gate(ui,wire,"repair","reviewer",["a.js"],workers,reviews)
                d.wait_pending(ui)
                second=d.board(ui,lambda s:has(s,"r2 checks pending") and d.historical_failure(s))
                assert d.historical_failure(second) and not has(second,"r2 checks:")
                ui.key(d.ESC)
                ui.wait(caret_has(d.DRAFT),"draft after repair status")
                d.verify_frame_gate(ui,wire,"repair","worker",["a.js"],workers,reviews)
                d.check_gate(ui,wire,["a.js"],2)
                d.verify_frame_gate(ui,wire,"repair","reviewer",["a.js"],workers,reviews)
                ui.wait(lambda s:has(s,"Reviewed private patch ready") and caret_has(d.DRAFT)(s),
                        "classic run verified only after new check and Reviewer")
                # Match the frozen export driver's real transition: it waits
                # for the next chat paint produced by leaving the verified
                # Board. Without this F7/Esc round-trip we had already read
                # the idle verified chat frame, and no new byte was expected.
                verified=d.board(ui,lambda s:has(s,"verified") and has(s,"1 pass") and has(s,"0 fail"))
                assert verified["type"]=="alternate"
                ui.key(d.ESC)
                d.export_patch(ui,wire,scratch,d.desired_patch({"a.js":d.A}))
                assert len(wire.frames)==10 and len(set(reviews))==2
                assert workers==[(1,"a.js"),(2,"a.js")] and wire.checked==[(1,"a.js"),(2,"a.js")]
                assert source.read_text()==d.OUTSIDE and (work/"unused.txt").read_text()==d.UNSELECTED
                ended=ui.quit()
                wire.finish()
                assert ui.wire.count(ALT_ENTER)==ui.wire.count(ALT_LEAVE)
                assert b"\x1b[3J" not in ui.wire and d.KEY.encode() not in ui.wire
                assert prior_rows(ended)==HISTORY_ROWS
                print("classic held-worker narrow/enlarge/escape repair PASS; 10 exact HTTP frames, "
                      "2 real native checks, 2 fresh reviewers, separate export",flush=True)
                print("CLASSIC_WIRE "+json.dumps({"frames":wire.frames,"review_sha256":reviews,
                    "worker_rounds":workers,"approved_native_checks":wire.checked,
                    "export_sha256":wire.export_sha,"native_viewport_measured":emulator is not None}),flush=True)


if __name__=="__main__":
    if not __debug__:
        raise SystemExit("assertions required")
    binary=str(Path(sys.argv[1]).resolve(strict=True))
    module=str(Path(sys.argv[2]).resolve(strict=True)) if len(sys.argv)>2 else None
    exercise(binary,module)
