"""Exercise genuine default-discovered peers via the normal OMS CLI edit path.
Requires an explicitly provisioned native validation machine. Nothing is installed
or downloaded by this script; a missing peer must fail its test, not be skipped.
"""
from pathlib import Path

# name, good, bad, a distinctive substring from the pinned native checker
CASES = {
    "rust": ("value.rs", "pub fn value() -> i32 { 2 }\n", "pub fn value() -> i32 { true }\n", "expected i32, found bool"),
    "python": ("value.py", 'value: str = "ok"\n', "value: str = 42\n", "not assignable"),
    "javascript": ("value.js", "/** @type {number} */\nexport const value = 2;\n", '/** @type {number} */\nexport const value = "x";\n', "not assignable"),
    "typescript": ("value.ts", 'export const value: number = Math.abs(2);\n', 'export const value: number = Math.abs("x");\n', "not assignable"),
    "javascriptreact": ("view.jsx", "/** @param {{n:number}} p */\nfunction View(p){return p.n;}\nexport const view=<View n={2}/>;\n", '/** @param {{n:number}} p */\nfunction View(p){return p.n;}\nexport const view=<View n={"x"}/>;\n', "not assignable"),
    "typescriptreact": ("view.tsx", "function View(p: {n: number}) {return p.n;}\nexport const view=<View n={2}/>;\n", 'function View(p: {n: number}) {return p.n;}\nexport const view=<View n={"x"}/>;\n', "not assignable"),
    "go": ("value.go", 'package sample\nimport "strings"\nvar _ = strings.ToUpper("hello")\n', 'package sample\nimport "strings"\nvar _ = strings.ToUpper(42)\n', "as string value"),
}


# Stable native positions in the exact fixtures above (one-based UTF-16).
LOCATIONS = {"rust": (1,25), "python": (1,14), "javascript": (2,14), "typescript": (1,39),
             "javascriptreact": (3,25), "typescriptreact": (2,25), "go": (3,25)}


# These are actual native pull ranges observed with ty 1.5.0 and the packaged
# Go parser/types. The OMS path must correlate the old/new positions, not
# report the same error as a new error and an error cleared. Renaming the
# unresolved name still MUST produce a real new and cleared error (and a
# genuine fix then clears the remaining error). Go reports only one UTF-16
# unit of the unresolved identifier, whereas ty returns the whole identifier.
CORRELATION_CASES = {
    "python": [
        ("unicode.py", "x=10//名+1\n", "x = 10 // 名 + 2\n", "名", "別", (1,7), (1,11)),
        ("grouping.py", "x=10//(BAD)+1\n", "x = 10 // ( BAD ) + 2\n", "BAD", "NEW", (1,8), (1,13)),
        ("supplementary.py", "x=10//𠮷+1\n", "x = 10 // 𠮷 + 2\n", "𠮷", "名", (1,7), (1,11)),
    ],
    "go": [("name.go", "package p\nvar n=BAD+1\n", "package p\nvar n = BAD + 2\n", "BAD", "SAD", (2,7), (2,9))],
}


def run_correlations(binary, lang):
    from oms_edit_fixture import run_scripted, tool_output_counts
    import re
    for name, before, shifted, old, new, initial_pos, shifted_pos in CORRELATION_CASES.get(lang, []):
        renamed, repaired = shifted.replace(old, new), shifted.replace(old, "2")
        docs = [before, shifted, renamed, repaired]
        calls = [("write_file", {"path": name, "content": doc}) for doc in docs]
        outputs = run_scripted(binary, calls, {}, {name: repaired},
                               snapshots={i: {name: doc} for i, doc in enumerate(docs)})
        expected = [(1,0), (0,0), (1,1), (0,1)]
        if len(outputs) != len(expected): raise RuntimeError(f"{name}: missing edit outputs")
        for output, counts in zip(outputs, expected):
            if tool_output_counts(output, name) != counts:
                raise RuntimeError(f"{name}: expected correlation {counts}, got {output}")
        for i, identifier, pos in ((0, old, initial_pos), (2, new, shifted_pos)):
            msg = f"Name `{identifier}` used when not defined" if lang == "python" else f"undefined: {identifier}"
            line, col = pos
            if msg not in outputs[i] or not re.search(r"(?m)^  "+re.escape(name)+f":{line}:{col}-[^\n]+ error:", outputs[i]):
                raise RuntimeError(f"{name}: missing native diagnostic at {pos}: {outputs[i]}")
        print(f"OMS {name}: old native diagnostic → shifted unchanged → replaced → genuinely cleared", flush=True)


# A complete native report is not an edit history: the compiler returns the
# same diagnostic identity even though an expression's spelling/range changed.
# Require explicit uncertainty and show current findings, never fabricated
# new/cleared counts. Changing the actual diagnostic identity is not enough
# to certify a clear if the old exact range was left intact or only partly
# changed (annotation outside the reported value; operator inside expression).
# Show the new actual finding with uncertainty too. A clean repair is 0/1.
REFLOW_CASES = [
    ("reflow.py", ["x: int = [1, 2]\n", "x: int = [\n    1,\n    2]\n", "x: str = [\n    1,\n    2]\n", 'x: str = "ok"\n'],
     "Object of type `list[int]` is not assignable to `int`", "Object of type `list[int]` is not assignable to `str`", (1,10,3,7)),
    ("comma.py", ["x: int = [1, 2]\n", "x: int = [1, 2,]\n", "x: str = [1, 2,]\n", 'x: str = "ok"\n'],
     "Object of type `list[int]` is not assignable to `int`", "Object of type `list[int]` is not assignable to `str`", (1,10,1,17)),
    ("expression.py", ['x=("s"+1)\n', 'x=("s"\n   + 1)\n', 'x=("s"\n   - 1)\n', 'x=("s"\n   + "q")\n'],
     'Operator `+` is not supported between objects of type `Literal["s"]` and `Literal[1]`', 'Operator `-` is not supported between objects of type `Literal["s"]` and `Literal[1]`', (1,4,2,7)),
]


def run_reflows(binary):
    from oms_edit_fixture import run_scripted, tool_output_counts
    import re
    for name, docs, original, changed, location in REFLOW_CASES:
        calls = [("write_file", {"path": name, "content": doc}) for doc in docs]
        first, reflow, replaced, repaired = run_scripted(binary, calls, {}, {name: docs[-1]},
                        snapshots={i: {name: doc} for i, doc in enumerate(docs)})
        if tool_output_counts(first,name) != (1,0) or original not in first:
            raise RuntimeError(f"{name}: missing original real error: {first}")
        msg = f"[LSP {name}: diagnostic locations ambiguous; new and cleared not determined; showing 1 current findings]"
        line,col,last_line,last_col = location
        row = f"  {name}:{line}:{col}-{last_line}:{last_col} error: {original}"
        if msg not in reflow or row not in reflow or re.search(r"\[LSP " + re.escape(name) + r": \d+ new, \d+ cleared\]",reflow):
            raise RuntimeError(f"{name}: must show current finding with uncertain changes, not hard counts: {reflow}")
        changed_row = f"  {name}:{line}:{col}-{last_line}:{last_col} error: {changed}"
        if msg not in replaced or changed_row not in replaced or re.search(r"\[LSP " + re.escape(name) + r": \d+ new, \d+ cleared\]", replaced):
            raise RuntimeError(f"{name}: changed identity without exact range removal proof must be visible, not hard counts: {replaced}")
        if tool_output_counts(repaired,name) != (0,1):
            raise RuntimeError(f"{name}: genuine clear was missed: {repaired}")
        print(f"OMS {name}: native error → explicit ambiguous current sample → changed identity still uncertain → genuinely cleared", flush=True)



def run_truncated_recovery(binary):
    """Actual ty full reports 1 -> 257 -> 1 -> 0 -> 257 -> 0 (<4 KiB).

    Only the parameter annotation changes. The 257 argument spans remain
    byte-for-byte unchanged. The OMS wire cap retains 256; a capped comparison
    must report honest omission counts and actual current rows, never a new
    lower bound or an exact clear (including the clean/truncated endpoints).
    """
    from oms_edit_fixture import run_scripted, tool_output_counts
    import re
    name = "sample_recovery.py"
    unknown = "def take(n: MissingType) -> None: print(n)\n" + 'take("wrong")\n' * 257
    bad, good = unknown.replace("MissingType", "int"), unknown.replace("MissingType", "str")
    docs = [unknown, bad, unknown, good, bad, good]
    if max(map(len, docs)) >= 4096: raise AssertionError("fixture is not the bounded native case")
    calls = [("write_file", {"path": name, "content": doc}) for doc in docs]
    outputs = run_scripted(binary, calls, {}, {name: good}, snapshots={i: {name: doc} for i, doc in enumerate(docs)})
    unresolved = "Name `MissingType` used when not defined"
    argument = 'Argument to function `take` is incorrect: Expected `int`, found `Literal["wrong"]`'
    if tool_output_counts(outputs[0], name) != (1,0) or unresolved not in outputs[0]:
        raise RuntimeError(f"{name}: initial native missing-type finding not observed: {outputs[0]}")
    # Cap direction, expected shown sample count, exact current native rows.
    samples = {
        1: ("current", [f"  {name}:{line}:6-{line}:13 error: {argument}" for line in range(2,10)]),
        2: ("baseline", [f"  {name}:1:13-1:24 error: {unresolved}"]),
        4: ("current", [f"  {name}:{line}:6-{line}:13 error: {argument}" for line in range(2,10)]),
        5: ("baseline", []),
    }
    for i, (direction, rows) in samples.items():
        output = outputs[i]
        headers = re.findall(r"\[LSP "+re.escape(name)+r": ([^\]]+)\]", output)
        if len(headers) != 1:
            raise RuntimeError(f"{name}: missing unique truncation report at step {i}: {output}")
        header = headers[0]
        if (not re.search(rf"{direction}(?: report)? truncated \(1 entries omitted\)", header)
                or "new and cleared not determined" not in header
                or f"showing {len(rows)} current diagnostics" not in header
                or re.search(r"(?:at least )?\d+ new|\d+ cleared", header)):
            raise RuntimeError(f"{name}: truncated comparison misrepresented at step {i}: {output}")
        actual = [line for line in output.splitlines() if line.startswith(f"  {name}:")]
        if sorted(actual) != sorted(rows):
            raise RuntimeError(f"{name}: expected {len(rows)} exact current rows at step {i}: {output}")
    if tool_output_counts(outputs[3], name) != (0,1):
        raise RuntimeError(f"{name}: real complete repaired report must clear one: {outputs[3]}")
    print(f"OMS {name}: partial current and baseline samples preserved; no fabricated new or cleared counts", flush=True)

def run(binary: Path, languages=None) -> None:
    from oms_edit_fixture import run_case
    for lang in languages or CASES:
        name, good, bad, message = CASES[lang]
        run_case(binary, name, good, bad, expected_location=LOCATIONS[lang], expected_message=message)
        run_correlations(binary, lang)
        if lang == "python":
            run_reflows(binary)
            run_truncated_recovery(binary)


if __name__ == "__main__":
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("languages", nargs="*")
    args = parser.parse_args()
    if not set(args.languages) <= CASES.keys(): parser.error("unknown language")
    run(args.binary, args.languages)
