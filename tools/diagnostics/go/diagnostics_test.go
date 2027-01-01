package main

import (
	"errors"
	"oms.local/diagnostics/peer"
	"strings"
	"testing"
)

func TestRealSDKIntroducesAndClearsTypeError(t *testing.T) {
	lib, err := loadLibrary()
	if err != nil {
		t.Fatal("packaged SDK is required; run build.py: ", err)
	}
	good := "package sample\nimport \"strings\"\nvar _ = strings.ToUpper(\"hello\")\n"
	bad := strings.Replace(good, "\"hello\"", "42", 1)
	for _, s := range []string{good, bad, good} {
		rs, e := diagnose(s, lib)
		if e != nil {
			t.Fatal(e)
		}
		if s == bad {
			if len(rs) != 1 || rs[0].Source != "go/types" || !strings.Contains(rs[0].Message, "string") || rs[0].Range.Start != (position{Line: 2, Character: 24}) {
				t.Fatalf("unexpected native checker response: %#v", rs)
			}
		} else if len(rs) != 0 {
			t.Fatalf("false diagnostics: %#v", rs)
		}
	}
}

func TestRejectModuleInsteadOfComparingMissingTypesAsClean(t *testing.T) {
	_, err := diagnose("package p\nimport _ \"example.invalid/module\"\n", library{})
	if !errors.Is(err, errOutsideSDK) {
		t.Fatalf("wanted unavailable: %v", err)
	}
}
func TestSyntaxAndUTF16UsePhysicalFileNotLineDirective(t *testing.T) {
	s := "//line invented.go:40000\r\npackage p\r\nvar _ = \"🐟\" + )\n"
	rs, err := diagnose(s, library{})
	if !errors.Is(err, peer.ErrIncomplete) || len(rs) == 0 {
		t.Fatalf("no parse finding: %v", err)
	}
	if rs[0].Range.Start != (position{Line: 2, Character: 15}) {
		t.Fatalf("wrong physical UTF-16 start: %#v", rs[0])
	}
	if p := linesOf("a\rb\r\n𠮷c\n").at(9); p != (position{Line: 2, Character: 2}) {
		t.Fatalf("wrong CR/CRLF/UTF-16 position: %#v", p)
	}
}

func TestMalformedDeclarationCannotCertifyAnEarlierTypeErrorCleared(t *testing.T) {
	lib, err := loadLibrary()
	if err != nil {
		t.Fatal(err)
	}
	bad := "package p\nvar N string = 1\n"
	good := strings.Replace(bad, "= 1", `= "ok"`, 1)
	broken := "var Unfinished =\n"
	fixed := "var Unfinished = 42\n"
	verify := func(src string, incomplete bool, expected string) {
		t.Helper()
		rs, e := diagnose(src, lib)
		if incomplete {
			if !errors.Is(e, peer.ErrIncomplete) {
				t.Fatalf("parse-only result unexpectedly complete: %v", e)
			}
		} else if e != nil {
			t.Fatal(e)
		}
		if expected == "" {
			if len(rs) != 0 {
				t.Fatalf("not cleared: %#v", rs)
			}
			return
		}
		if len(rs) == 0 {
			t.Fatal("real diagnostic disappeared")
		}
		for _, r := range rs {
			if r.Source != expected {
				t.Fatalf("unexpected diagnostic phase: %#v", r)
			}
		}
	}
	verify(bad, false, "go/types")
	verify(bad+broken, true, "go/parser")
	// Fix ONLY the unfinished syntax: the pre-existing native type error
	// must reappear in a complete check rather than having been cleared.
	verify(bad+fixed, false, "go/types")
	// Fix ONLY the type error while syntax is still unfinished; never claim
	// this phase has complete type information, despite the actual edit.
	verify(good+broken, true, "go/parser")
	verify(good+fixed, false, "")
}

func TestCappedTypeCheckCannotReportComplete(t *testing.T) {
	lib, err := loadLibrary()
	if err != nil {
		t.Fatal(err)
	}
	src := "package p\n" + strings.Repeat("var _ string = 1\n", 300)
	rs, e := diagnose(src, lib)
	if !errors.Is(e, peer.ErrIncomplete) || len(rs) != 256 {
		t.Fatalf("incomplete cap: rows=%d, err=%v", len(rs), e)
	}
}
