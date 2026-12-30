// Command oms-ruby-prism is a one-document, syntax-only stdio LSP peer.
// It parses Ruby source with the pinned native Prism parser, never executes
// it and never opens the URI, a Gemfile or a Ruby interpreter.
package main

/*
#include <stdlib.h>
#include "bridge.h"
*/
import "C"
import (
	"bufio"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"strconv"
	"strings"
	"unicode/utf8"
	"unsafe"
)

const (
	maxDoc   = 256 * 1024
	maxFrame = 2 * 1024 * 1024
	virtual  = "file:///__oms_c_lsp_buffers/"
)

type object = map[string]any
type position struct {
	Line      uint32 `json:"line"`
	Character uint32 `json:"character"`
}
type span struct {
	Start position `json:"start"`
	End   position `json:"end"`
}
type issue struct {
	Range    span   `json:"range"`
	Severity int    `json:"severity"`
	Message  string `json:"message"`
	Source   string `json:"source"`
}

func parse(text string) ([]issue, error) {
	if len(text) > maxDoc || !utf8.ValidString(text) {
		return nil, errors.New("unsupported text")
	}
	// Prism expects a valid address (even for a zero-length document) and may
	// use its terminating NUL for a lookahead. The Go buffer is not retained.
	src := C.CString(text)
	defer C.free(unsafe.Pointer(src))
	report := C.oms_prism_parse((*C.uint8_t)(unsafe.Pointer(src)), C.size_t(len(text)))
	if report == nil {
		return nil, errors.New("incomplete parser report")
	}
	defer C.oms_prism_free(report)
	// Map only genuine UTF-8 boundaries. LSP uses UTF-16 columns, not bytes.
	const invalid = ^uint32(0)
	locs := make([]position, len(text)+1)
	for i := range locs {
		locs[i].Line = invalid
	}
	var p position
	for i := 0; i < len(text); {
		locs[i] = p
		r, n := utf8.DecodeRuneInString(text[i:])
		i += n
		switch r {
		case '\r':
			if i < len(text) && text[i] == '\n' {
				locs[i] = p
				i++
			}
			p.Line++
			p.Character = 0
		case '\n':
			p.Line++
			p.Character = 0
		default:
			p.Character++
			if r > 0xffff {
				p.Character++
			}
		}
	}
	locs[len(text)] = p
	rows := []issue{}
	for {
		var d C.struct_finding
		status := C.oms_prism_next(report, &d)
		if status == 0 {
			return rows, nil
		}
		if status != 1 {
			return nil, errors.New("invalid diagnostic")
		}
		s, e := locs[int(d.start)], locs[int(d.end)]
		msg := C.GoStringN(d.message, C.int(d.message_len))
		if s.Line == invalid || e.Line == invalid || !utf8.ValidString(msg) {
			return nil, errors.New("invalid diagnostic range or message")
		}
		rows = append(rows, issue{span{s, e}, 1, msg, "Prism"})
	}
}

type envelope struct {
	JSONRPC string          `json:"jsonrpc"`
	Method  string          `json:"method"`
	ID      json.RawMessage `json:"id"`
	Params  json.RawMessage `json:"params"`
}
type item struct {
	URI        string  `json:"uri"`
	LanguageID string  `json:"languageId"`
	Version    *int32  `json:"version"`
	Text       *string `json:"text"`
}

func readMessage(r *bufio.Reader) (envelope, error) {
	var msg envelope
	length, header := -1, 0
	for {
		line, err := r.ReadSlice('\n')
		if err != nil {
			return msg, err
		}
		header += len(line)
		if header > 4096 || !strings.HasSuffix(string(line), "\r\n") {
			return msg, errors.New("invalid header")
		}
		if len(line) == 2 {
			break
		}
		k, v, ok := strings.Cut(string(line[:len(line)-2]), ":")
		if !ok {
			return msg, errors.New("malformed header")
		}
		if strings.EqualFold(k, "Content-Length") {
			if length != -1 {
				return msg, errors.New("duplicate length")
			}
			length, err = strconv.Atoi(strings.TrimSpace(v))
			if err != nil || length <= 0 || length > maxFrame {
				return msg, errors.New("unsupported length")
			}
		}
	}
	if length < 1 {
		return msg, errors.New("missing length")
	}
	body := make([]byte, length)
	if _, err := io.ReadFull(r, body); err != nil {
		return msg, err
	}
	err := json.Unmarshal(body, &msg)
	if err != nil || msg.JSONRPC != "2.0" || msg.Method == "" {
		return msg, errors.New("invalid RPC")
	}
	return msg, nil
}
func send(w *bufio.Writer, v object) error {
	v["jsonrpc"] = "2.0"
	b, err := json.Marshal(v)
	if err != nil {
		return err
	}
	if len(b) > maxFrame {
		return errors.New("response too large")
	}
	if _, err = fmt.Fprintf(w, "Content-Length: %d\r\n\r\n", len(b)); err == nil {
		_, err = w.Write(b)
	}
	if err != nil {
		return err
	}
	return w.Flush()
}
func serve(input io.Reader, output io.Writer) error {
	r := bufio.NewReader(input)
	w := bufio.NewWriter(output)
	var uri string
	var version int32
	initialized, shuttingDown := false, false
	for {
		m, err := readMessage(r)
		if err != nil {
			return err
		}
		switch m.Method {
		case "initialize":
			if initialized || m.ID == nil {
				return errors.New("invalid initialize")
			}
			err = send(w, object{"id": m.ID, "result": object{"capabilities": object{"positionEncoding": "utf-16", "textDocumentSync": object{"openClose": true, "change": 1}}, "serverInfo": object{"name": "oms-ruby-prism", "version": "1.4.0"}}})
			initialized = true
		case "shutdown":
			if !initialized || shuttingDown || m.ID == nil {
				return errors.New("unexpected shutdown")
			}
			err = send(w, object{"id": m.ID, "result": nil})
			shuttingDown = true
		case "exit":
			if !shuttingDown {
				return errors.New("exit before shutdown")
			}
			return nil
		case "textDocument/didClose":
			var p struct{ TextDocument item }
			if !initialized || shuttingDown || uri == "" || json.Unmarshal(m.Params, &p) != nil || p.TextDocument.URI != uri {
				return errors.New("unexpected close")
			}
			uri = ""
			version = 0
		case "textDocument/didOpen", "textDocument/didChange":
			var p struct {
				TextDocument   item
				ContentChanges []struct {
					Text  *string
					Range json.RawMessage
				}
			}
			if !initialized || shuttingDown || m.ID != nil || json.Unmarshal(m.Params, &p) != nil {
				return errors.New("unexpected document")
			}
			d := p.TextDocument
			if d.Version == nil || *d.Version < 1 || !strings.HasPrefix(d.URI, virtual) || len(d.URI) > 4096 {
				return errors.New("unsupported document")
			}
			var text string
			if m.Method == "textDocument/didOpen" {
				if uri != "" || d.LanguageID != "ruby" || d.Text == nil {
					return errors.New("invalid open")
				}
				text = *d.Text
			} else {
				if d.URI != uri || *d.Version <= version || len(p.ContentChanges) != 1 || p.ContentChanges[0].Range != nil || p.ContentChanges[0].Text == nil {
					return errors.New("invalid full sync")
				}
				text = *p.ContentChanges[0].Text
			}
			rows, err := parse(text)
			if err != nil {
				return err
			}
			uri, version = d.URI, *d.Version
			if err = send(w, object{"method": "textDocument/publishDiagnostics", "params": object{"uri": uri, "version": version, "diagnostics": rows}}); err != nil {
				return err
			}
		default:
			if m.ID != nil {
				err = send(w, object{"id": m.ID, "error": object{"code": -32601, "message": "Unsupported"}})
			}
		}
		if err != nil {
			return err
		}
	}
}
func main() {
	if len(os.Args) == 2 && os.Args[1] == "--version" {
		fmt.Println("oms-ruby-prism 1.4.0")
		return
	}
	if len(os.Args) != 1 || serve(os.Stdin, os.Stdout) != nil {
		os.Exit(1)
	}
}
