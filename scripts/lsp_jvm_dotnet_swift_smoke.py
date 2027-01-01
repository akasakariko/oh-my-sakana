#!/usr/bin/env python3
"""Drive a real pinned peer over LSP (not OMS sandbox coverage). Usage: LANG -- PROGRAM [ARGS]."""
import argparse
import json
import os
import pathlib
import select
import subprocess
import tempfile
import time

# For the type error, an emoji precedes the invalid expression on the same line.
# A syntax-only peer cannot pass these checks.
CASES = {
    "java": ("Example.java", 'public class Example {\r\n  String ok="🐟"; int n = %s;\r\n}', "7", '"broken"'),
    "csharp": ("Example.cs", 'class Example {\r\n  const string Ok="🐟"; const int N = %s;\r\n}', "7", '"broken"'),
    "kotlin": ("Example.kt", 'val flag = "🐟"\r\nval n: Int = "🐟".let { %s }\r\n', "7", '"broken"'),
    "swift": ("Example.swift", 'let ok = "🐟"\r\nlet n: Int = ("🐟", %s).1\r\n', "7", '"broken"'),
}

def encode(msg):
    b = json.dumps({"jsonrpc": "2.0", **msg}, ensure_ascii=False).encode("utf-8")
    return f"Content-Length: {len(b)}\r\n\r\n".encode() + b

def run(lang, argv):
    name, sample, good, bad = CASES[lang]
    uri = "file:///__oms_c_lsp_buffers/" + name
    def doc(v, s):
        return {"uri": uri, "version": v, "languageId": lang, "text": s}
    header = {"textDocument": {"uri": uri}}
    def change(v, text):
        return {"method": "textDocument/didChange", "params": {
            "textDocument": {"uri": uri, "version": v}, "contentChanges": [{"text": text}]}}
    with tempfile.TemporaryDirectory() as d, subprocess.Popen(argv, cwd=d, stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=None, bufsize=0) as proc:
        def exchange(msg, response=False):
            proc.stdin.write(encode(msg)); proc.stdin.flush()
            if not response: return None
            until = time.monotonic() + 25  # harness bound, not the OMS edit deadline
            def read(n):
                result=bytearray()
                while len(result)<n:
                    left=until-time.monotonic()
                    if left<=0 or not select.select([proc.stdout], [], [], left)[0]:
                        raise TimeoutError("real compiler did not produce a bounded reply")
                    chunk=os.read(proc.stdout.fileno(),n-len(result))
                    if not chunk: raise EOFError("real peer stopped")
                    result.extend(chunk)
                return bytes(result)
            head=b""
            while not head.endswith(b"\r\n\r\n"):
                assert len(head)<4096
                head+=read(1)
            sizes=[int(s.split(b":",1)[1]) for s in head.split(b"\r\n") if s.lower().startswith(b"content-length:")]
            assert len(sizes)==1 and 0 < sizes[0] <= 2*1024*1024
            r=json.loads(read(sizes[0])); assert r["id"]==msg["id"],r
            assert "error" not in r,r
            return r["result"]
        try:
            caps=exchange({"id":1,"method":"initialize",
                "params":{"processId":None,"rootUri":"file:///__oms_c_lsp_buffers/","capabilities":{}}},True)["capabilities"]
            assert caps["diagnosticProvider"] is not None and caps["textDocumentSync"]["change"]==1
            exchange({"method":"initialized","params":{}})
            exchange({"method":"textDocument/didOpen","params":{"textDocument":doc(1,sample%good)}})
            def findings(i,partial=False):
                out=exchange({"id":i,"method":"textDocument/diagnostic","params":header},True)
                assert out["kind"]=="full"
                assert out.get("omsIncomplete",False) is partial,(lang,partial,out)
                return out["items"]
            def errors(i,partial=False):
                return [r for r in findings(i,partial) if r["severity"]==1]
            assert not errors(2),"clean baseline returned errors"
            exchange(change(2,sample%bad)); rows=errors(3); assert rows,"missing genuine type error"
            assert any(r["range"]["start"]["line"]==1 for r in rows),rows
            # Accept expression-wide spans as well as an exact literal underline. Every offset is UTF-16 in LSP.
            line=(sample%bad).splitlines()[1]; width=len(line.encode("utf-16-le"))//2
            assert all(0<=r["range"]["start"]["character"]<=width for r in rows if r["range"]["start"]["line"]==1),rows
            exchange(change(3,sample%good)); assert not errors(4),"stale diagnostics after fix"
            # Mixed semantic+syntax errors must preserve real findings but cannot establish a definitive clear.
            mixed=sample%bad
            if lang in ("java","csharp"):
                mixed=mixed.rsplit("}",1)[0]+"int unfinished = ;\r\n}"
            else:
                mixed+=("val unfinished: Int =\n" if lang=="kotlin" else "let unfinished: Int =\n")
            exchange(change(4,mixed)); assert errors(5,partial=True),"no visible findings for broken syntax"
            exchange(change(5,sample%good)); assert not errors(6),"partial state stuck after valid fix"
            missing={
                "java":"import oms.unavailable.ExternalType;\n",
                "kotlin":"import oms.unavailable.ExternalType\n",
                "csharp":"using OmsUnavailableExternalAssembly;\n",
                "swift":"import OMSUnavailableExternalModule\n",
            }[lang]
            exchange(change(6,missing+sample%bad)); assert errors(7,partial=True),"missing project dependency looked complete"
            exchange(change(7,sample%good)); assert not errors(8),"unresolved module stuck after repair"
            import sys
            sys.path.insert(0,str(pathlib.Path(__file__).resolve().parents[1]/"tools/diagnostics"))
            from oms_binding_cases import documents,EXPECT
            _,steps=documents(lang)
            for i,contents in enumerate(steps):
                exchange(change(8+i,contents))
                partial=0<i<len(steps)-2
                rr=errors(9+i,partial=partial)
                assert bool(rr)==(i!=len(steps)-1),(lang,i,rr)
                if i<len(steps)-1:
                    phrase=(*EXPECT[lang],EXPECT[lang][0])[i]
                    assert any(phrase in r["message"] for r in rr),(lang,i,phrase,rr)
            from oms_recovery_cases import CASES as recovery,documents as recovery_documents
            if lang in recovery:
                _,steps,expected=recovery_documents(lang)
                for i,contents in enumerate(steps):
                    exchange(change(20+i,contents));rr=errors(30+i)
                    if i==len(steps)-1:
                        assert not rr,(lang,i,rr)
                    else:
                        phrase,(line,col)=expected[i]
                        assert len(rr)==1 and phrase==rr[0]["message"] and rr[0]["range"]["start"]=={
                            "line":line-1,"character":col-1},(lang,i,rr)
            from oms_recovery_cases import WARNING_CASES,warning_documents
            if lang in WARNING_CASES:
                _,steps,expected=warning_documents(lang)
                for i,contents in enumerate(steps):
                    exchange(change(40+i,contents));rr=findings(50+i)
                    if i==len(steps)-1:
                        assert not rr,(lang,i,rr)
                    else:
                        phrase,(line,col),severity,code=expected[i]
                        assert len(rr)==1 and phrase==rr[0]["message"] and rr[0]["range"]["start"]=={
                            "line":line-1,"character":col-1} and rr[0]["severity"]==severity and rr[0]["code"]==code,(lang,i,rr)
            exchange({"method":"textDocument/didClose","params":header})
            exchange({"id":99,"method":"shutdown"},True); exchange({"method":"exit"})
            assert proc.wait(timeout=5)==0
            assert list(pathlib.Path(d).iterdir())==[], "peer wrote to the empty working directory"
            print(f"{lang}: real type error introduced and cleared ({rows[0].get('code','')}, {rows[0]['range']}); no output files")
        finally:
            if proc.poll() is None: proc.kill()

if __name__=="__main__":
    ap=argparse.ArgumentParser(description=__doc__)
    ap.add_argument("lang",choices=CASES); ap.add_argument("cmd",nargs=argparse.REMAINDER)
    args=ap.parse_args(); run(args.lang,args.cmd[1:] if args.cmd[:1]==["--"] else args.cmd)
