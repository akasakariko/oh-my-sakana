package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"fmt"
	"strings"
	"testing"
)

func TestRealPrismUsesUTF16NotUTF8OrScalarColumns(t *testing.T) {
	const good = "raise \"🌊\"; puts(\"ok\")\r\n"
	const bad = "raise \"🌊\"; puts(\"ok\") )\r\n"
	// This valid Ruby would raise if a Ruby interpreter actually evaluated it.
	for _, text := range []string{good, "", "# a\r\nputs 1\n"} {
		if rows, err := parse(text); err != nil || len(rows) != 0 {
			t.Fatalf("unexpected clean parse: %#v %v", rows, err)
		}
	}
	rows, err := parse(bad)
	if err != nil || len(rows) == 0 {
		t.Fatalf("missing native syntax error: %v", err)
	}
	want := span{position{0, 23}, position{0, 24}}
	for _, r := range rows {
		if r.Range != want || r.Severity != 1 {
			t.Fatalf("wrong UTF-16 diagnostic %#v", r)
		}
	}
}
func TestIncompletePrismSnapshotsNeverBecomeClean(t *testing.T) {
	for _, text := range []string{strings.Repeat("x", maxDoc+1),
		"# coding: ISO-8859-1\nputs 1\n", strings.Repeat("(", 900) + "1" + strings.Repeat(")", 900),
		strings.Repeat("a = )\n", 400)} {
		if _, err := parse(text); err == nil {
			t.Fatal("incomplete Prism input was accepted")
		}
	}
}
func TestSubsequentDocumentsAndInvalidVersion(t *testing.T) {
	var input, output bytes.Buffer
	frame := func(v object) {
		v["jsonrpc"] = "2.0"
		b, _ := json.Marshal(v)
		fmt.Fprintf(&input, "Content-Length: %d\r\n\r\n", len(b))
		input.Write(b)
	}
	uri := virtual + "source.rb"
	frame(object{"id": 1, "method": "initialize"})
	frame(object{"method": "textDocument/didOpen", "params": object{"textDocument": object{"uri": uri, "languageId": "ruby", "version": 1, "text": "print 1"}}})
	frame(object{"method": "textDocument/didClose", "params": object{"textDocument": object{"uri": uri}}})
	frame(object{"method": "textDocument/didOpen", "params": object{"textDocument": object{"uri": uri + "2", "languageId": "ruby", "version": 8, "text": "x = )"}}})
	frame(object{"method": "textDocument/didChange", "params": object{"textDocument": object{"uri": uri + "2", "version": 8}, "contentChanges": []object{{"text": "x = 1"}}}})
	if err := serve(&input, &output); err == nil {
		t.Fatal("duplicate document version was accepted")
	}
	if bytes.Count(output.Bytes(), []byte("publishDiagnostics")) != 2 {
		t.Fatal("invalid update published an extra, false result")
	}
}
func TestMalformedWireFrame(t *testing.T) {
	r := bufio.NewReader(strings.NewReader("Content-Length: 4\r\nContent-Length: 4\r\n\r\nnull"))
	if _, err := readMessage(r); err == nil {
		t.Fatal("accepted duplicate Content-Length")
	}
}
