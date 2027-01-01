// Package peer implements the bounded, diagnostics-only subset of LSP shared by
// OMS-owned standalone compiler peers. This transport does not open files,
// inspect the environment, launch processes, or respond to workspace commands.
package peer

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"strconv"
	"strings"
	"unicode/utf8"
)

const maxSource = 256 * 1024
const maxFrame = 2 * 1024 * 1024

type Position struct {
	Line      int `json:"line"`
	Character int `json:"character"`
}
type Range struct {
	Start Position `json:"start"`
	End   Position `json:"end"`
}
type Diagnostic struct {
	Range    Range  `json:"range"`
	Severity int    `json:"severity"`
	Message  string `json:"message"`
	Source   string `json:"source"`
}

// ErrIncomplete carries genuine current-phase findings whose absence of other
// diagnostics is not meaningful. For example, syntax recovery may prevent
// type checking. The host must not calculate new/cleared counts against an
// incomplete phase. All other errors still yield no usable diagnostic report.
var ErrIncomplete = errors.New("incomplete compiler analysis")

// Config is compiled into each peer. Diagnose returns ErrIncomplete when rows
// are sound but coverage is incomplete; any other error makes it unavailable.
type Config struct {
	Name, Version, Language, Suffix string
	Diagnose                        func(string) ([]Diagnostic, error)
}

type object = map[string]any
type request struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id"`
	Method  string          `json:"method"`
	Params  json.RawMessage `json:"params"`
}

func frame(in *bufio.Reader) (request, error) {
	var req request
	size := -1
	total := 0
	for {
		line, e := in.ReadSlice('\n')
		if e != nil {
			return req, e
		}
		total += len(line)
		if total > 4096 || !bytes.HasSuffix(line, []byte("\r\n")) {
			return req, errors.New("invalid frame header")
		}
		if len(line) == 2 {
			break
		}
		name, val, ok := strings.Cut(string(line[:len(line)-2]), ":")
		if !ok {
			return req, errors.New("malformed frame header")
		}
		if strings.EqualFold(name, "Content-Length") {
			n, e := strconv.Atoi(strings.TrimSpace(val))
			if e != nil || n <= 0 || n > maxFrame || size != -1 {
				return req, errors.New("invalid frame length")
			}
			size = n
		}
	}
	if size < 0 {
		return req, errors.New("missing frame length")
	}
	body := make([]byte, size)
	if _, err := io.ReadFull(in, body); err != nil {
		return req, err
	}
	if !utf8.Valid(body) {
		return req, errors.New("invalid UTF-8")
	}
	err := json.Unmarshal(body, &req)
	if req.JSONRPC != "2.0" || req.Method == "" {
		return req, errors.New("invalid request")
	}
	return req, err
}
func validID(id json.RawMessage) bool {
	if len(id) == 0 || len(id) > 512 {
		return false
	}
	if id[0] == '"' {
		var str string
		return json.Unmarshal(id, &str) == nil && len(str) <= 128
	}
	_, err := strconv.ParseInt(string(id), 10, 32)
	return err == nil
}
func reply(w io.Writer, id json.RawMessage, data any, code int) error {
	var r object
	if code == 0 {
		r = object{"jsonrpc": "2.0", "id": id, "result": data}
	} else {
		r = object{"jsonrpc": "2.0", "id": id, "error": object{"code": code, "message": data}}
	}
	body, e := json.Marshal(r)
	if e != nil {
		return e
	}
	if len(body) > maxFrame {
		return errors.New("oversized response")
	}
	if _, e = fmt.Fprintf(w, "Content-Length: %d\r\n\r\n", len(body)); e != nil {
		return e
	}
	_, e = w.Write(body)
	return e
}

type doc struct {
	URI      string  `json:"uri"`
	Language string  `json:"languageId"`
	Version  int32   `json:"version"`
	Text     *string `json:"text"`
}
type params struct {
	Doc     doc `json:"textDocument"`
	Changes []struct {
		Range json.RawMessage `json:"range"`
		Text  *string         `json:"text"`
	} `json:"contentChanges"`
}

func validText(v *string) bool { return v != nil && len(*v) <= maxSource && utf8.ValidString(*v) }

// Serve accepts one editor document at a time; it never treats its URI as a path.
func Serve(input io.Reader, out io.Writer, cfg Config) error {
	if cfg.Name == "" || cfg.Version == "" || cfg.Language == "" || len(cfg.Suffix) < 2 || cfg.Suffix[0] != '.' || cfg.Diagnose == nil {
		return errors.New("invalid peer configuration")
	}
	in := bufio.NewReaderSize(input, 4096)
	init, stopped := false, false
	var current *doc
	for {
		req, e := frame(in)
		if e != nil {
			return e
		}
		p := params{}
		if len(req.Params) != 0 && json.Unmarshal(req.Params, &p) != nil {
			return errors.New("malformed request params")
		}
		requestID := len(req.ID) != 0
		if requestID && !validID(req.ID) {
			return errors.New("invalid request ID")
		}
		if req.Method == "exit" && !requestID {
			return nil
		}
		if stopped {
			return errors.New("message after shutdown")
		}
		if !init && req.Method != "initialize" {
			if requestID {
				if e := reply(out, req.ID, "not initialized", -32002); e != nil {
					return e
				}
			}
			continue
		}
		switch req.Method {
		case "initialize":
			if !requestID || init {
				return errors.New("invalid initialize")
			}
			init = true
			e = reply(out, req.ID, object{"serverInfo": object{"name": cfg.Name, "version": cfg.Version}, "capabilities": object{"positionEncoding": "utf-16", "textDocumentSync": object{"openClose": true, "change": 1}, "diagnosticProvider": object{"identifier": cfg.Name, "interFileDependencies": false, "workspaceDiagnostics": false}}}, 0)
		case "shutdown":
			if !requestID {
				return errors.New("invalid shutdown")
			}
			stopped = true
			current = nil
			e = reply(out, req.ID, nil, 0)
		case "initialized", "$/cancelRequest":
			if requestID {
				e = reply(out, req.ID, "unsupported", -32601)
			}
		case "textDocument/didOpen":
			v := p.Doc
			if requestID || current != nil || len(v.URI) > 8192 || !strings.HasPrefix(v.URI, "file:///") || !strings.HasSuffix(v.URI, cfg.Suffix) || v.Language != cfg.Language || v.Version <= 0 || !validText(v.Text) {
				return errors.New("invalid open")
			}
			current = &v
		case "textDocument/didChange":
			if requestID || current == nil || p.Doc.URI != current.URI || p.Doc.Version <= current.Version || len(p.Changes) != 1 || len(p.Changes[0].Range) != 0 || !validText(p.Changes[0].Text) {
				return errors.New("invalid full-sync change")
			}
			current.Text = p.Changes[0].Text
			current.Version = p.Doc.Version
		case "textDocument/didClose":
			if requestID || current == nil || p.Doc.URI != current.URI {
				return errors.New("invalid close")
			}
			current = nil
		case "textDocument/diagnostic":
			if !requestID {
				return errors.New("missing request id")
			}
			if current == nil || p.Doc.URI != current.URI {
				e = reply(out, req.ID, "unknown document", -32602)
			} else {
				rows, err := cfg.Diagnose(*current.Text)
				incomplete := errors.Is(err, ErrIncomplete)
				if err != nil && !incomplete {
					e = reply(out, req.ID, "unavailable in standalone diagnostic view", -32803)
				} else {
					if rows == nil {
						rows = []Diagnostic{}
					}
					report := object{"kind": "full", "items": rows}
					if incomplete {
						report["omsIncomplete"] = true
					}
					e = reply(out, req.ID, report, 0)
				}
			}
		default:
			if requestID {
				e = reply(out, req.ID, "unsupported", -32601)
			}
		}
		if e != nil {
			return e
		}
	}
}
