"""Actual compiler regressions: a change in imported names must not clear an untouched bad expression.
This module has no build or project input. The OMS gate uses only the actual CLI, saved edit bytes and
its default-discovered peers. Reuse the same snippets for the direct native protocol regression.
"""
from pathlib import Path
import re
import sys

# preambles only change binding. Each invalid expression is byte-for-byte unchanged until the final repair.
def inputs(lang):
    if lang=="java":
        body='class Example { static void f(List<Integer> xs) { xs.add("broken"); } }\n'
        imports=["import java.util.List;\n","import com.sun.tools.javac.util.List;\n",
                 "import java.util.*;\nimport java.awt.*;\n"]
        return "Example.java",imports,body,body.replace('"broken"',"7")
    if lang=="csharp":
        body='class Example { static int Run() => Math.Abs("broken"); }\n'
        return "Example.cs",["using System;\n","","using System.Math;\n"],body,body.replace('"broken"',"7")
    if lang=="kotlin":
        body='val n: D = "broken"\n'
        return "Example.kt",["import java.util.Date as D\n","",
           "import java.util.Date as D\nimport java.sql.Date as D\n"],body,body.replace('"broken"',"D()")
    if lang=="swift":
        body='let n: Active = "broken"\n'
        return "Example.swift",["typealias Active = Swift.Int\n","typealias Active = Absent\n",
                       "import struct Swift.Absent\ntypealias Active = Absent\n"],body,body.replace('"broken"',"7")
    raise ValueError("unknown language")


def documents(lang):
    name,preambles,bad,good=inputs(lang)
    return name,[preambles[0]+bad,*[p+bad for p in preambles[1:]],preambles[0]+bad,preambles[0]+good]


# Actual pinned compiler phrases, independent of count and position. In particular an unrelated
# setup diagnostic must not make a transition look like the requested semantic regression.
EXPECT={
    "java":("cannot be converted","is not visible","is ambiguous"),
    "csharp":("cannot convert from","The name 'Math' does not exist","'using namespace'"),
    "kotlin":("Initializer type mismatch","Unresolved reference 'D'","Conflicting import"),
    "swift":("cannot convert value","cannot find type 'Absent'","does not exist in module 'Swift'"),
}

def check_oms(binary,lang):
    from oms_edit_fixture import run_scripted,tool_output_counts
    name,docs=documents(lang)
    calls=[("write_file",{"path":name,"content":text}) for text in docs]
    outputs=run_scripted(binary,calls,{}, {name:docs[-1]},snapshots={i:{name:s} for i,s in enumerate(docs)})
    if len(outputs)!=len(docs):raise RuntimeError("missing model-visible edit output")
    new,cleared=tool_output_counts(outputs[0],name)
    if new<=0 or cleared!=0 or tool_output_counts(outputs[-1],name)!=(0,new):
        raise RuntimeError(f"{lang}: missing real original type error or actual final clearance: {outputs}")
    phrases=(*EXPECT[lang],EXPECT[lang][0])
    if any(phrase not in out for phrase,out in zip(phrases,outputs[:-1])):
        raise RuntimeError(f"{lang}: missing the actual expected type/binding diagnostic: {outputs}")
    for out in outputs[1:-1]:
        if ("partial compiler analysis; new and cleared not determined" not in out or
                re.search(r"\b\d+ new, \d+ cleared\b",out) or not re.search(r"(?m)^  "+re.escape(name)+r":\d+:\d+-[^\n]+ error:",out)):
            raise RuntimeError(f"{lang}: invalid/ambiguous import or restored expression inflated counts: {out}")
    print(f"OMS {lang}: real type error → unbound and conflicting imports/receivers → same error restored → repaired",flush=True)

if __name__=="__main__":
    if len(sys.argv)<2:raise SystemExit("usage: oms_binding_cases.py OMS [java|kotlin|csharp|swift ...]")
    for requested in (sys.argv[2:] or ["java","kotlin","csharp","swift"]):
        check_oms(Path(sys.argv[1]).resolve(),requested)
