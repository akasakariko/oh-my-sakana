"""Real compiler error-recovery regressions. Compiler completeness flags alone
cannot prove that an earlier diagnostic was fixed while other errors remain.
The untouched second invalid argument remains until the actual final repair.
"""
import re

from oms_edit_fixture import run_scripted, tool_output_counts

CASES={
    "java":(
        "Example.java",
        'class Example {\n  static void use(int first, boolean second) {}\n'
        '  static void run() { use(77777, "bad"); }\n}\n',
        "true",
        ("incompatible types: java.lang.String cannot be converted to boolean",(3,34)),
        ("incompatible types: java.lang.String cannot be converted to int",(3,27)),
    ),
    "csharp":(
        "Example.cs",
        'using System;\nclass Example {\n  static void Use(Action first, int second) {}\n'
        '  static void Run() { Use(() => { int n = 77777; Console.WriteLine(n); }, "bad"); }\n}\n',
        "7",
        ("Argument 2: cannot convert from 'string' to 'int'",(4,75)),
        ("Cannot implicitly convert type 'string' to 'int'",(4,43)),
    ),
}


def documents(lang):
    name,body,correct,first,second=CASES[lang]
    hidden=body.replace("77777",'"old"')
    fixed=body.replace('"bad"',correct)
    assert len(hidden)==len(body) and body.index('"bad"')==hidden.index('"bad"')
    return name,[body,hidden,body,fixed],[first,second,first]


def check_recovery(binary,lang):
    name,docs,expected=documents(lang)
    outputs=run_scripted(binary,[("write_file",{"path":name,"content":doc}) for doc in docs],
                         {},{name:docs[-1]},snapshots={i:{name:doc} for i,doc in enumerate(docs)})
    if len(outputs)!=len(docs) or tool_output_counts(outputs[0],name)!=(1,0):
        raise RuntimeError(f"{lang}: missing initial real compiler error: {outputs}")
    for i,(msg,(line,col)) in enumerate(expected):
        output=outputs[i]
        if msg not in output or not re.search(r"(?m)^  "+re.escape(name)+f":{line}:{col}-[^\\n]+ error:",output):
            raise RuntimeError(f"{lang}: wrong actual compiler recovery finding: {output}")
        if i==1 and ("new and cleared not determined" not in output or
                     re.search(r"\b\d+ new, \d+ cleared\b",output)):
            raise RuntimeError(f"{lang}: an untouched invalid argument was reported cleared: {output}")
    # Restoring the first argument exposes the old diagnostic, not a proved
    # clearance of the untouched second argument. Its status may be uncertain
    # or a definite change at the token just edited, but must remain visible.
    if tool_output_counts(outputs[-1],name)!=(0,1):
        raise RuntimeError(f"{lang}: final real repair did not clear the remaining error: {outputs[-1]}")
    print(f"OMS {lang}: an unchanged bad second argument was hidden by first-argument recovery, "
          "then restored and actually repaired",flush=True)

# One-sided recovery: fixing the invalid expression reveals a compiler
# warning about a token that was already present and never edited.
WARNING_CASES={
    "java":(
        "Example.java",
        'class Legacy { @Deprecated(forRemoval=true) static void use(int n) {} }\n'
        'class Example { void run() { Legacy.use("bad"); } }\n',
        '"bad"',
        ("incompatible types: java.lang.String cannot be converted to int",(2,41),1,
         "compiler.err.prob.found.req"),
        ("use(int) in Legacy has been deprecated and marked for removal",(2,30),2,
         "compiler.warn.has.been.deprecated.for.removal"),
    ),
    "csharp":(
        "Example.cs",
        'class Example { static void Run() { int n = "old"; } }\n',
        '"old"',
        ("Cannot implicitly convert type 'string' to 'int'",(1,45),1,"CS0029"),
        ("The variable 'n' is assigned but its value is never used",(1,41),2,"CS0219"),
    ),
}


def warning_documents(lang):
    name,bad,expression,error,warning=WARNING_CASES[lang]
    visible=bad.replace(expression,"77777")
    assert len(visible)==len(bad)
    if lang=="java":
        fixed=visible.replace("@Deprecated(forRemoval=true) ","")
    else:
        fixed='class Example { static int Run() { int n = 77777; return n; } }\n'
    return name,[bad,visible,bad,fixed],[error,warning,error]


def check_warning_recovery(binary,lang):
    name,docs,expected=warning_documents(lang)
    outputs=run_scripted(binary,[("write_file",{"path":name,"content":doc}) for doc in docs],
                         {},{name:docs[-1]},snapshots={i:{name:doc} for i,doc in enumerate(docs)})
    if len(outputs)!=len(docs) or tool_output_counts(outputs[0],name)!=(1,0):
        raise RuntimeError(f"{lang}: missing initial real compiler error: {outputs}")
    for i,(msg,(line,col),severity,_) in enumerate(expected):
        output=outputs[i]
        kind="error" if severity==1 else "warning"
        if msg not in output or not re.search(r"(?m)^  "+re.escape(name)+f":{line}:{col}-[^\\n]+ {kind}:",output):
            raise RuntimeError(f"{lang}: wrong actual compiler warning-recovery finding: {output}")
        # Neither direction proves a hard delta: the disappearing error or
        # warning was on an edited token, but the newly visible finding was
        # on an untouched token (or vice versa). Both snapshots are genuine.
        if i and ("new and cleared not determined" not in output or
                  re.search(r"\b\d+ new, \d+ cleared\b",output)):
            raise RuntimeError(f"{lang}: a newly revealed/hidden warning was counted as a proved edit delta: {output}")
    if tool_output_counts(outputs[-1],name)!=(0,1):
        raise RuntimeError(f"{lang}: the final clean source did not clear the remaining error: {outputs[-1]}")
    print(f"OMS {lang}: real error → warning on untouched token → restored error → actually clean",flush=True)
