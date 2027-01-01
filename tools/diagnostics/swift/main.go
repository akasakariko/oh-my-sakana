// OMS Swift source-only, request-correlated semantic diagnostics using the pinned in-process SourceKit C API.
package main

/*
#cgo linux LDFLAGS: -ldl
#include <stdlib.h>
#include "bridge.h"
*/
import "C"

import (
	"errors"
	"io"
	"oms.local/diagnostics/peer"
	"os"
	"sort"
	"strings"
	"unicode/utf8"
	"unsafe"
)

var revision uint64
var unavailable = errors.New("standalone Swift diagnostics unavailable")

func diagnose(text string) ([]peer.Diagnostic, error) {
	if len(text) > 256*1024 || !utf8.ValidString(text) || strings.IndexByte(text, 0) >= 0 {
		return nil, unavailable
	}
	// One unique in-memory document per pull. There is no file on disk; old editor and cached diagnostics
	// cannot be mistaken for this revision. Swift uses byte columns. Normalize before BOTH analysis and mapping.
	normalized := strings.NewReplacer("\r\n", "\n", "\r", "\n").Replace(text)
	ln := strings.Split(normalized, "\n")
	starts := make([]int, 0, len(ln))
	starts = append(starts, 0)
	// A single linear pass; translate only code point boundaries. Never expand tabs or count bytes as UTF-16.
	cols := make([]int, len(normalized)+1)
	for i := range cols {
		cols[i] = -1
	}
	col := 0
	for offset, r := range normalized {
		cols[offset] = col
		if r == '\n' {
			starts = append(starts, offset+1)
			col = 0
		} else if r > 0xffff {
			col += 2
		} else {
			col++
		}
	}
	cols[len(normalized)] = col
	pos := func(b int) (peer.Position, bool) {
		if b < 0 || b > len(normalized) || cols[b] < 0 {
			return peer.Position{}, false
		}
		line := sort.Search(len(starts), func(i int) bool { return starts[i] > b }) - 1
		return peer.Position{Line: line, Character: cols[b]}, true
	}
	src := C.CString(normalized)
	defer C.free(unsafe.Pointer(src))
	revision++
	if revision == 0 {
		return nil, unavailable
	}
	result := C.oms_sk_analyze(src, C.size_t(len(normalized)), C.uint64_t(revision))
	if result == nil {
		return nil, unavailable
	}
	defer C.oms_sk_free(result)
	n := int(C.oms_sk_count(result))
	out := make([]peer.Diagnostic, 0, n)
	for i := 0; i < n; i++ {
		var d C.struct_oms_sk_finding
		if C.oms_sk_entry(result, C.size_t(i), &d) == 0 || d.line < 1 || int64(d.line) > int64(len(ln)) {
			return nil, unavailable
		}
		row := ln[int(d.line)-1]
		b := int(d.column) - 1
		if b < 0 || b > len(row) || !utf8.ValidString(row[:b]) {
			return nil, unavailable
		}
		p, ok := pos(starts[int(d.line)-1] + b)
		if !ok {
			return nil, unavailable
		}
		end := p
		if d.start >= 0 {
			if int64(d.start) > int64(len(normalized)) || int64(d.length) > int64(len(normalized))-int64(d.start) {
				return nil, unavailable
			}
			p, ok = pos(int(d.start))
			if !ok {
				return nil, unavailable
			}
			end, ok = pos(int(d.start + d.length))
			if !ok {
				return nil, unavailable
			}
		}
		msg := C.GoStringN(d.message, C.int(d.size))
		if !utf8.ValidString(msg) {
			return nil, unavailable
		}
		out = append(out, peer.Diagnostic{Range: peer.Range{Start: p, End: end}, Severity: int(d.severity), Message: msg, Source: "SourceKit"})
	}
	if C.oms_sk_partial(result) != 0 {
		return out, peer.ErrIncomplete
	}
	return out, nil
}
func main() {
	if len(os.Args) != 1 || C.oms_sk_start() == 0 {
		os.Exit(1)
	}
	defer C.oms_sk_stop()
	// A missing stdlib, fall-back syntax-only service, or unusable SDK must never yield false clean results.
	clean, e := diagnose("let value: Int = 1\n")
	if e != nil || len(clean) != 0 {
		return
	}
	bad, e := diagnose("let value: Int = \"wrong\"\n")
	if e != nil || len(bad) == 0 {
		return
	}
	if e = peer.Serve(os.Stdin, os.Stdout, peer.Config{Name: "oms-sourcekit", Version: "1", Language: "swift", Suffix: ".swift", Diagnose: diagnose}); e != nil && !errors.Is(e, io.EOF) {
		os.Exit(1)
	}
}
