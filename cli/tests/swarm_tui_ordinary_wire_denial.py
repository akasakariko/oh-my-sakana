"""Negative counterpart to the private test twin: run the *ordinary* OMS build
with the same sealed 16 inherited loopback sockets. Explicitly approve both
local staging and the complete first counted Coordinator scope via its real
terminal. Kernel socket/connect denial is verified before exec. No peer
responses or provider credentials other than the fixed inert fixture key.

python3 -B cli/tests/swarm_tui_ordinary_wire_denial.py /abs/ordinary/oms
"""
import json
import os
from pathlib import Path
import re
import sys
import tempfile
from unittest.mock import patch

from fullscreen import ALT_ENTER, ALT_LEAVE, SHELL, Screen, caret_has, has
from swarm_board import ESC, empty_composer
from swarm_consent import composer_command, enter_code, receive_approval_view
from swarm_live_board import DRAFT, F9, MODEL, PROJECT_TITLE, ROLE_TITLE, pending
from swarm_live_board_driver import (
    BASE, KEY, OUTSIDE, UNSELECTED, active_terminal, envelope, oracle_hash, pages,
    role_disclosure, wait_pending,
)
from swarm_project import submit_project_command


def exercise(binary):
    with tempfile.TemporaryDirectory(prefix="oms199-ordinary-sealed-negative-") as temp:
        root = Path(temp)
        work, config, scratch = root/"project", root/"config", root/"temp"
        for directory in (work, config, scratch):
            directory.mkdir(mode=0o700)
        (work/".sakana").mkdir(mode=0o700)
        (work/".sakana/config.toml").write_text("[runtime.middleware_activation]\nenabled = false\n")
        original, unselected = work/"a.js", work/"unused.txt"
        original.write_text(BASE)
        unselected.write_text(UNSELECTED)
        # Same fixed synthetic environment as the active test twin. In
        # particular, do not retain a real HOME/config/credential or proxy.
        env = {"HOME":temp,"SAKANA_HOME":str(config),"TMPDIR":str(scratch),
               "TEMP":str(scratch),"TMP":str(scratch),"PATH":os.defpath,
               "TERM":"xterm-256color","CI":"1","SAKANA_THEME":"dark",
               "SAKANA_PROVIDER":"openai","OPENAI_API_KEY":KEY}
        command = ('/swarm --project-file a.js --check-js a.js [{"input":2,"expected":4}] '
                   '--budget 100 --agents 1 --rounds 2 repair synthetic functions')
        with patch.object(Screen,"receive",receive_approval_view):
            with active_terminal(binary,work,env) as (ui,wire):
                assert len(wire.sockets)==16
                ui.wait(empty_composer,"ordinary primary with synthetic key")
                submit_project_command(ui,command)
                _,body,code=pages(ui,PROJECT_TITLE)
                assert "Read and stage privately: a.js" in "".join(body)
                assert "Required pure JS function" in "".join(body)
                assert not list(scratch.glob("oms-swarm-tree-*"))
                enter_code(ui,code,before_enter=wire.assert_quiet)
                wait_pending(ui)
                trees=list(scratch.glob("oms-swarm-tree-*"))
                assert len(trees)==1 and set(trees[0].iterdir())=={trees[0]/"a.js"}
                assert (trees[0]/"a.js").read_text()==BASE
                assert original.read_text()==BASE
                original.write_text(OUTSIDE)
                ui.paste(DRAFT)
                ui.wait(caret_has(DRAFT),"preserve an unrelated draft")
                ui.key(F9)
                code,raw,payload,task_text=role_disclosure(ui,"coordinator")
                wire.bind_run(task_text["run_id"])
                # Exact scope/model/check/JSON shown and inspected, but do NOT
                # install our generated synthetic answer or write to any peer.
                envelope("repair","coordinator",payload,task_text,["a.js"],[],[])
                assert len(raw)==2
                enter_code(ui,code,before_enter=wire.assert_quiet)

                def blocked(state):
                    wire.assert_quiet()
                    return (has(state,"Swarm "+wire.run_id+" (blocked)")
                            and caret_has(DRAFT)(state) and not pending(state) and not has(state,ROLE_TITLE))
                ui.wait(blocked,"actual counted Coordinator after positive F9 confirmation must block")
                wire.assert_quiet()
                ui.key(b"\x03")
                ui.wait(empty_composer,"clear only the unrelated local draft")
                composer_command(ui,"/swarm status")
                state=ui.wait(lambda s:has(s,"Budget: 0 / 100 tokens") and has(s,"Blocked:")
                              and has(s,"TransportUnavailable"),"ordinary transport failure receipt, zero model usage")
                merged="".join(row.rstrip() for row in state["live"])
                assert f"Run {wire.run_id} · blocked · preset balanced · round 0/2" in merged
                assert f"Blocked: counted role blocked: TransportUnavailable (openai/{MODEL})" in merged
                assert "Budget: 0 / 100 tokens (in 0 · cached 0 · out 0)" in merged
                assert (f"[skipped] Pure JS vectors: a.js: builtin:pure-js a.js oracle-sha256:"
                        f"{oracle_hash('a.js')}") in merged
                assert not has(state,"tokens held") and not has(state,"verified")
                assert not has(state,"Usage by role:") and not has(state,"Tasks:")
                ui.key(ESC)
                ui.wait(empty_composer,"close completed-run status")
                composer_command(ui,"/swarm export")
                ui.wait(lambda s:has(s,"No verified private project patch is available"),"blocked run cannot export")
                assert not list(scratch.glob("oms-swarm-export-*"))
                assert (trees[0]/"a.js").read_text()==BASE and original.read_text()==OUTSIDE
                assert unselected.read_text()==UNSELECTED
                ended=ui.quit()
                # All 16 slots, including those not used, must receive EOF with
                # no bytes; assert_quiet alone before approval is insufficient.
                assert wire.cursor==0 and not wire.frames
                wire.finish()
                assert KEY.encode() not in ui.wire and UNSELECTED.encode() not in ui.wire
                assert b"\x1b[3J" not in ui.wire and ui.wire.count(ALT_ENTER)==ui.wire.count(ALT_LEAVE)
                markers=re.findall(r"PRE-OMS-SHELL-\d{2}","\n".join(ended["history"]+ended["live"]))
                assert markers==SHELL
                # Also verify after child shutdown, not merely while its run
                # report is visible.
                assert original.read_text()==OUTSIDE and unselected.read_text()==UNSELECTED
                assert not list(scratch.glob("oms-swarm-export-*"))
                print("ORDINARY_WIRE_NEGATIVE "+json.dumps({"inherited_streams":16,"http_frames":0,
                    "project_confirmed":True,"coordinator_confirmed":True,
                    "blocked":"TransportUnavailable","rounds_completed":0,"checks_skipped":1,
                    "confirmed_tokens":0,"export":False,
                    "concurrent_original_unchanged":True}),flush=True)


if __name__=="__main__":
    if not __debug__:
        raise SystemExit("assertions required")
    if sys.platform!="linux":
        raise SystemExit("Linux kernel egress witness required")
    exercise(str(Path(sys.argv[1]).resolve(strict=True)))
