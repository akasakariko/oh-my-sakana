#!/usr/bin/env python3
"""Strict real default-install Linux/macOS test; missing tools are a FAILURE.

Run after provisioning the fixed package paths on a native runner:
python3 tools/diagnostics/oms_crps_smoke.py /absolute/path/to/oms
It uses an isolated workspace and an offline local model protocol double,
not mocked language services or output from an external model.
"""
import argparse
import re
from pathlib import Path

from oms_edit_fixture import run_case, run_scripted, tool_output_counts
from test_crps_protocol import CASES

HEADER_LINE = "template<class T> T identity(T value) { return value; }"
HEADER = f"#pragma once\n#ifdef __cplusplus\n{HEADER_LINE}\n#else\nint c_only(void);\n#endif\n"


def mixed_header(binary):
    name,_,_,_,good,_=CASES["cpp"]
    body=good.splitlines()[-1]
    other=HEADER_LINE.replace(" identity("," other(")
    marker="// validate recompiled C++ header"
    restore="// validate restored C++ header"
    first=(f"*** Begin Patch\n*** Update File: values.h\n@@\n-{HEADER_LINE}\n+{other}\n"
           f"*** Update File: {name}\n@@\n-{body}\n+{marker}\n+{body}\n*** End Patch")
    second=(f"*** Begin Patch\n*** Update File: values.h\n@@\n-{other}\n+{HEADER_LINE}\n"
            f"*** Update File: {name}\n@@\n-{marker}\n+{restore}\n*** End Patch")
    calls=[("read_file",{"path":name}),("read_file",{"path":"values.h"}),
           ("apply_patch",{"input":first}),("apply_patch",{"input":second})]
    _,_,broken,fixed=run_scripted(binary,calls,{name:good,"values.h":HEADER},
                                  {name:good.replace(body,restore+"\n"+body),"values.h":HEADER},
                                  snapshots={2:{name:good.replace(body,marker+"\n"+body),
                                                "values.h":HEADER.replace(HEADER_LINE,other)}})
    new,cleared=tool_output_counts(broken,name)
    if new<=0 or cleared or "identity" not in broken or " error:" not in broken:
        raise RuntimeError(f"mixed C++ source/header rename was not observed: {broken}")
    if tool_output_counts(fixed,name)!=(0,new):
        raise RuntimeError(f"mixed C++ declaration restoration not observed: {fixed}")
    # A standalone .h remains C; its guarded C declaration never changed.
    if tool_output_counts(broken,"values.h")!=(0,0) or tool_output_counts(fixed,"values.h")!=(0,0):
        raise RuntimeError("ambiguous .h leaked C++ mode into the isolated C epoch")
    print(f"OMS {name} + values.h: {new} introduced/cleared, standalone C unchanged",flush=True)


def transitive_dependency_gap(binary):
    # The editor supplies this ordinary local header as a VFS buffer. No tool
    # installation is changed. The genuinely absent transitive system header
    # must invalidate all clangd rows, including any cascading type errors.
    name = "coverage.cpp"
    hdr = '#include <oms_uninstalled_sdk_detail.h>\n'
    good = "int main() { return 0; }\n"
    gap = '#include "view.h"\n' + good
    bad = good.replace("return 0", "return missing_user_value")
    states = [good, gap, good, bad, good]
    calls = [("write_file", {"path":name, "content":good}), ("read_file", {"path":name})]
    snapshots = {0:{name:good}}
    for before,after in zip(states, states[1:]):
        snapshots[len(calls)] = {name:after}
        calls.append(("edit_file", {"file_path":name, "old_string":before, "new_string":after}))
    created, _, broken, restored, typed, repaired = run_scripted(
        binary, calls, {"view.h":hdr}, {name:good,"view.h":hdr}, snapshots=snapshots)
    if tool_output_counts(created,name)!=(0,0):
        raise RuntimeError("initial C++ source not clean")
    for output in (broken,restored):
        if ("LSP diagnostics unavailable: local or installed header outside the bounded compiler view"
                not in output or "edit kept" not in output or re.search(r"\b\d+ new, \d+ cleared",output)):
            raise RuntimeError(f"incomplete transitive compiler view produced unverified results: {output}")
    if tool_output_counts(typed,name)!=(1,0) or tool_output_counts(repaired,name)!=(0,1):
        raise RuntimeError(f"view did not recover after the include was removed: {typed}, {repaired}")
    print("OMS C++: unresolved transitive include withholds counts, genuine type error still tracked", flush=True)


def main(binary, lanes):
    for case in lanes:
        name,_,_,_,good,bad=CASES[case]
        row,mark={"cpp":(2,"absent_name"),"php":(1,"; }"),"ruby":(0," )"),"shell":(1,None)}[case]
        line=bad.splitlines()[row]
        prefix=line if mark is None else line[:line.rindex(mark)]
        if case=="ruby": prefix+=" "
        column=len(prefix.encode("utf-16-le"))//2
        expected={"cpp":"absent_name","ruby":"unexpected","php":"Semicolon","shell":"expected 'fi'"}[case]
        run_case(binary,name,good,bad,{"values.h":HEADER} if case=="cpp" else {},
                 expected_location=(row+1,column+1),expected_message=expected)
        if case=="cpp":
            mixed_header(binary)
            transitive_dependency_gap(binary)


if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("oms",type=Path)
    p.add_argument("--lane",action="append",choices=sorted(CASES))
    args=p.parse_args()
    main(args.oms,args.lane or ["php","shell","ruby","cpp"])
