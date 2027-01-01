// The diagnostic process never opens a file named by source, walks a project,
// launches a program, or downloads/imports modules. The standard library type
// surface was extracted at trusted package-build time, not from an OMS user.
package main

import (
	"archive/zip"
	"bytes"
	"embed"
	"errors"
	"fmt"
	"go/ast"
	"go/importer"
	"go/parser"
	"go/scanner"
	"go/token"
	"go/types"
	"io"
	"oms.local/diagnostics/peer"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"unicode/utf8"
)

//go:embed assets/*
var bundled embed.FS

type library map[string]*zip.File

func loadLibrary() (library, error) {
	data, err := bundled.ReadFile("assets/stdlib.zip")
	if err != nil {
		return nil, err
	}
	z, err := zip.NewReader(bytes.NewReader(data), int64(len(data)))
	if err != nil {
		return nil, err
	}
	libs := make(library, len(z.File))
	for _, f := range z.File {
		if libs[f.Name] != nil {
			return nil, errors.New("duplicate SDK export")
		}
		libs[f.Name] = f
	}
	if !libs.known("strings") {
		return nil, errors.New("missing SDK exports")
	}
	return libs, nil
}
func (l library) known(pkg string) bool { return pkg == "unsafe" || l[pkg] != nil }
func (l library) open(pkg string) (io.ReadCloser, error) {
	if f := l[pkg]; f != nil {
		return f.Open()
	}
	return nil, errors.New("package outside bundled SDK")
}

type position = peer.Position
type issue = peer.Diagnostic

// A malformed packaged SDK is a provisioning error, not a source diagnostic.
type checkedImports struct {
	base types.Importer
	err  error
}

func (i *checkedImports) Import(path string) (*types.Package, error) {
	p, e := i.base.Import(path)
	if e != nil {
		i.err = e
	}
	return p, e
}

type lineMap struct {
	src    string
	starts []int
}

func linesOf(s string) lineMap {
	lines := []int{0}
	for i := 0; i < len(s); i++ {
		if s[i] == '\r' {
			if i+1 < len(s) && s[i+1] == '\n' {
				i++
			}
			lines = append(lines, i+1)
		} else if s[i] == '\n' {
			lines = append(lines, i+1)
		}
	}
	return lineMap{s, lines}
}
func (m lineMap) at(offset int) position {
	if offset < 0 {
		offset = 0
	}
	if offset > len(m.src) {
		offset = len(m.src)
	}
	row := sort.Search(len(m.starts), func(i int) bool { return m.starts[i] > offset }) - 1
	col := 0
	for _, r := range m.src[m.starts[row]:offset] {
		if r == '\r' || r == '\n' {
			break
		}
		col++
		if r > 0xffff {
			col++
		}
	}
	return position{Line: row, Character: col}
}
func (m lineMap) issue(offset int, message, source string) issue {
	if offset < 0 {
		offset = 0
	}
	if offset > len(m.src) {
		offset = len(m.src)
	}
	end := offset
	if end < len(m.src) && m.src[end] != '\n' && m.src[end] != '\r' {
		_, n := utf8.DecodeRuneInString(m.src[end:])
		end += n
	}
	if len(message) > 2048 {
		endMsg := 2045
		for !utf8.RuneStart(message[endMsg]) {
			endMsg--
		}
		message = message[:endMsg] + "..."
	}
	return issue{Range: peer.Range{Start: m.at(offset), End: m.at(end)}, Severity: 1, Message: message, Source: source}
}

var errOutsideSDK = errors.New("Go semantics unavailable: this standalone file imports a package outside the bundled standard library")

// Report a bounded set of attributable diagnostics. If semantic checking would
// require a project import, return unavailable rather than treating omissions
// as a clean version and reporting real prior errors as cleared.
func diagnose(src string, lib library) (rows []issue, err error) {
	rows = []issue{}
	lm := linesOf(src)
	fset := token.NewFileSet()
	file, parseErr := parser.ParseFile(fset, "buffer.go", src, parser.SkipObjectResolution)
	if parseErr != nil {
		list, ok := parseErr.(scanner.ErrorList)
		if !ok {
			return nil, parseErr
		}
		for _, e := range list {
			rows = append(rows, lm.issue(e.Pos.Offset, e.Msg, "go/parser"))
		}
		// A partial AST cannot certify that earlier type errors are gone.
		// Return only genuine parser findings, explicitly marking the phase
		// incomplete. OMS never reports these as a full before/after diff.
		return rows, peer.ErrIncomplete
	}
	for _, imp := range file.Imports {
		pkg, e := strconv.Unquote(imp.Path.Value)
		if e != nil || !lib.known(pkg) {
			return nil, errOutsideSDK
		}
	}
	tf := fset.File(file.Pos())
	if tf == nil {
		return nil, fmt.Errorf("missing source token file")
	}
	// Go may attach true secondary findings (e.g. prior declaration) to another
	// file. The peer must never misattribute one to the current editor snapshot.
	exhausted := &struct{ stop bool }{true}
	defer func() {
		if p := recover(); p != nil {
			if p != exhausted {
				panic(p)
			}
			// The checker was intentionally stopped at our cap. We do not
			// know how many findings remain, or whether another phase failed.
			rows = rows[:256]
			err = peer.ErrIncomplete
		}
	}()
	imports := &checkedImports{base: importer.ForCompiler(fset, "gc", lib.open)}
	config := types.Config{Importer: imports, Sizes: types.SizesFor("gc", runtime.GOARCH), GoVersion: "go1.27", Error: func(e error) {
		te, ok := e.(types.Error)
		if !ok || fset.File(te.Pos) != tf || strings.HasPrefix(te.Msg, "\t") {
			return
		}
		rows = append(rows, lm.issue(tf.Offset(te.Pos), te.Msg, "go/types"))
		if len(rows) >= 257 {
			panic(exhausted)
		}
	}}
	_, _ = config.Check("oms.local/current", fset, []*ast.File{file}, nil)
	if imports.err != nil {
		return nil, imports.err
	}
	return rows, nil
}
