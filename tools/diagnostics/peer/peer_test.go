package peer

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"testing"
)

func TestInvalidLengthAndDuplicateLengthRejected(t *testing.T) {
	for _, h := range []string{"Content-Length: -2\r\n\r\n", "Content-Length: 8\r\nContent-Length: 8\r\n\r\n", "Content-Length: 2097153\r\n\r\n"} {
		if _, e := frame(bufio.NewReader(strings.NewReader(h))); e == nil {
			t.Fatal("accepted invalid frame")
		}
	}
}
func TestStaleVersionCannotRetainPriorResults(t *testing.T) {
	var input, out bytes.Buffer
	uri := "file:///__oms_c_lsp_buffers/a.go"
	enc := func(m any) {
		b, e := json.Marshal(m)
		if e != nil {
			t.Fatal(e)
		}
		fmt.Fprintf(&input, "Content-Length: %d\r\n\r\n", len(b))
		input.Write(b)
	}
	enc(object{"jsonrpc": "2.0", "method": "initialize", "id": 1, "params": object{}})
	enc(object{"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": object{"textDocument": object{"uri": uri, "version": 1, "languageId": "go", "text": "package p\n"}}})
	enc(object{"jsonrpc": "2.0", "method": "textDocument/didChange", "params": object{"textDocument": object{"uri": uri, "version": 1}, "contentChanges": []object{{"text": "package p\nvar _=oops\n"}}}})
	enc(object{"jsonrpc": "2.0", "method": "textDocument/diagnostic", "id": 9, "params": object{"textDocument": object{"uri": uri}}})
	if e := Serve(&input, &out, Config{Name: "test", Version: "1", Language: "go", Suffix: ".go", Diagnose: func(string) ([]Diagnostic, error) { t.Fatalf("unexpected stale request"); return nil, nil }}); e == nil || strings.Contains(out.String(), `"id":9`) {
		t.Fatal("responded on a stale epoch")
	}
}

func TestIncompleteIsExplicitCorrelatedReportAndOrdinaryErrorsStayUnavailable(t *testing.T) {
	var input, out bytes.Buffer
	uri := "file:///__oms_c_lsp_buffers/a.go"
	enc := func(m any) {
		b, e := json.Marshal(m)
		if e != nil {
			t.Fatal(e)
		}
		fmt.Fprintf(&input, "Content-Length: %d\r\n\r\n", len(b))
		input.Write(b)
	}
	enc(object{"jsonrpc": "2.0", "method": "initialize", "id": 1, "params": object{}})
	for i, text := range []string{"partial", "error", "clean", "empty-partial"} {
		v := i + 1
		if i == 0 {
			enc(object{"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": object{"textDocument": object{"uri": uri, "version": v, "languageId": "go", "text": text}}})
		} else {
			enc(object{"jsonrpc": "2.0", "method": "textDocument/didChange", "params": object{"textDocument": object{"uri": uri, "version": v}, "contentChanges": []object{{"text": text}}}})
		}
		enc(object{"jsonrpc": "2.0", "id": 10 + i, "method": "textDocument/diagnostic", "params": object{"textDocument": object{"uri": uri}}})
	}
	enc(object{"jsonrpc": "2.0", "method": "exit"})
	err := Serve(&input, &out, Config{Name: "test", Version: "1", Language: "go", Suffix: ".go", Diagnose: func(text string) ([]Diagnostic, error) {
		switch text {
		case "partial":
			return []Diagnostic{{Message: "actual syntax finding", Severity: 1, Source: "test parser"}}, fmt.Errorf("syntax stage: %w", ErrIncomplete)
		case "empty-partial":
			return nil, ErrIncomplete
		case "error":
			return []Diagnostic{{Message: "discard me"}}, errors.New("unavailable")
		default:
			return nil, nil
		}
	}})
	if err != nil {
		t.Fatal(err)
	}
	stream := out.String()
	for _, needle := range []string{
		`"id":10,"jsonrpc":"2.0","result":{"items":[`, `"omsIncomplete":true`, `actual syntax finding`,
		`"code":-32803`, `"id":12,"jsonrpc":"2.0","result":{"items":[],"kind":"full"}`,
		`"id":13,"jsonrpc":"2.0","result":{"items":[],"kind":"full","omsIncomplete":true}`,
	} {
		if !strings.Contains(stream, needle) {
			t.Fatalf("missing %s in %s", needle, stream)
		}
	}
	if strings.Contains(stream, "discard me") || strings.Count(stream, `"omsIncomplete":true`) != 2 {
		t.Fatalf("incorrect phase flag: %s", stream)
	}
}
