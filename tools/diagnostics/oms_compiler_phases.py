"""Exercise partial compiler phases through real, default-discovered OMS peers.

A temporarily unparseable document must not be evidence that an unchanged
type error was fixed. These are loopback scripted model turns; the editor,
real compiler, sandbox, write receipts and model-visible report are unmocked.
"""
from pathlib import Path
import re
import sys
from oms_edit_fixture import run_scripted, tool_output_counts

SCRIPTS = Path(__file__).resolve().parents[2] / "scripts"
sys.path.insert(0, str(SCRIPTS))
from lsp_jvm_dotnet_swift_smoke import CASES


def inputs(language):
    if language == "go":
        name = "phase.go"
        invalid = "package sample\nvar N string = 1\n"
        return name, invalid, invalid + "var Unfinished =\n", invalid.replace("= 1", '= "ok"')
    name, template, good, bad = CASES[language]
    invalid = template % bad
    if language in ("java", "csharp"):
        mixed = invalid.rsplit("}", 1)[0] + "int unfinished = ;\r\n}"
    else:
        mixed = invalid + ("val unfinished: Int =\n" if language == "kotlin" else "let unfinished: Int =\n")
    return name, invalid, mixed, template % good


def run(binary, language):
    name, invalid, incomplete, repaired = inputs(language)
    steps = (invalid, incomplete, invalid, repaired)
    calls = [("write_file", {"path": name, "content": text}) for text in steps]
    outputs = run_scripted(binary, calls, {}, {name: repaired},
                           snapshots={i: {name: text} for i, text in enumerate(steps)})
    initial, hidden, restored, final = outputs
    new, cleared = tool_output_counts(initial, name)
    if new < 1 or cleared != 0 or tool_output_counts(final, name) != (0, new):
        raise RuntimeError(f"{language}: actual type error was not introduced then cleared: {outputs}")
    for output in (hidden, restored):
        if ("partial compiler analysis; new and cleared not determined" not in output
                or not re.search(r"(?m)^  " + re.escape(name) + r":\d+:\d+-[^\n]+ error:", output)
                or re.search(r"\b\d+ new, \d+ cleared\b", output)):
            raise RuntimeError(f"{language}: incomplete evidence did not preserve findings without counts: {output}")
    print(f"OMS {language}: actual type error, partial syntax recovery, type error retained, repaired", flush=True)


if __name__ == "__main__":
    if len(sys.argv) < 2:
        raise SystemExit("usage: oms_compiler_phases.py PATH_TO_OMS [LANGUAGE ...]")
    chosen = sys.argv[2:] or ["go", "java", "kotlin", "csharp", "swift"]
    for requested in chosen:
        if requested not in {"go", *CASES}:
            raise SystemExit(f"unknown compiler phase fixture: {requested}")
        run(Path(sys.argv[1]).resolve(), requested)
