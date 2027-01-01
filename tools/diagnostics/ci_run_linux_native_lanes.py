"""Collect every required native OMS language lane without masking failures."""
import subprocess
import sys
from pathlib import Path


HERE = Path(__file__).resolve().parent


def commands(binary):
    for script, flags, languages in (
        ("oms_crps_smoke.py", ("--lane",), ("cpp", "php", "ruby", "shell")),
        ("oms_rust_web_go_cases.py", (), ("rust", "python", "javascript", "typescript",
                                         "javascriptreact", "typescriptreact", "go")),
        ("oms_jvm_swift_cases.py", (), ("java", "kotlin", "csharp", "swift")),
        ("oms_compiler_phases.py", (), ("go", "java", "kotlin", "csharp", "swift")),
    ):
        for lang in languages:
            yield script, lang, [sys.executable, "-Bu", str(HERE / script), str(binary), *flags, lang]


def run(binary):
    # Every lane still invokes the original acceptance script with its actual
    # language and installed binary. No fixture mode or tolerated failure.
    failed = total = 0
    for script, lang, argv in commands(binary):
        total += 1
        label = f"{script}: {lang}"
        print(f"::group::{label}", flush=True)
        try:
            if subprocess.run(argv, check=False).returncode != 0:
                print(f"::error::{label} failed", flush=True)
                failed += 1
        except OSError:
            print(f"::error::{label} could not start", flush=True)
            failed += 1
        finally:
            print("::endgroup::", flush=True)
    print(f"Linux native acceptance lanes: {total - failed}/{total} passed", flush=True)
    return bool(failed)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: ci_run_linux_native_lanes.py PATH_TO_OMS")
    raise SystemExit(run(Path(sys.argv[1]).resolve(strict=True)))
