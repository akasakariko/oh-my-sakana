// Command oms-go-diagnostics checks one immutable editor snapshot at a time.
package main

import (
	"errors"
	"fmt"
	"io"
	"oms.local/diagnostics/peer"
	"os"
)

func main() {
	lib, e := loadLibrary()
	if e != nil {
		fmt.Fprintln(os.Stderr, "missing trusted Go SDK export pack")
		os.Exit(1)
	}
	if e = peer.Serve(os.Stdin, os.Stdout, peer.Config{Name: "oms-go-diagnostics", Version: "1", Language: "go", Suffix: ".go", Diagnose: func(src string) ([]peer.Diagnostic, error) { return diagnose(src, lib) }}); e != nil && !errors.Is(e, io.EOF) {
		fmt.Fprintln(os.Stderr, "invalid or interrupted diagnostics transport")
		os.Exit(1)
	}
}
