#!/usr/bin/env python3
"""Actual default-discovery OMS CLI integration; an unavailable compiler must fail the selected case."""
import argparse
from pathlib import Path
import sys
from oms_edit_fixture import run_case
from oms_binding_cases import check_oms
from oms_recovery_cases import check_recovery,check_warning_recovery,CASES as RECOVERY_CASES
sys.path.insert(0,str(Path(__file__).resolve().parents[2]/"scripts"))
from lsp_jvm_dotnet_swift_smoke import CASES

def main():
    ap=argparse.ArgumentParser(description=__doc__)
    ap.add_argument("binary",type=Path);ap.add_argument("languages",nargs="+",choices=tuple(CASES))
    args=ap.parse_args()
    for lang in args.languages:
        name, source, good, bad=CASES[lang]
        # Exact one-based UTF-16 start positions, verified independently through all four compiler APIs.
        expected={"java":(2,27),"csharp":(2,39),"kotlin":(2,25),"swift":(2,14)}.get(lang)
        run_case(args.binary.resolve(),name,source%good,source%bad,expected_location=expected)
        check_oms(args.binary.resolve(),lang)
        if lang in RECOVERY_CASES:
            check_recovery(args.binary.resolve(),lang)
            check_warning_recovery(args.binary.resolve(),lang)
    return 0

if __name__=="__main__":raise SystemExit(main())
