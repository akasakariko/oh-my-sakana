# OMS Go SDK

This module contains generated protocol DTOs plus runtime and dispatch helpers
for Go plugins. Plugin logic stays ordinary, testable Go; a small canonical-ABI
shim in the plugin's `main` package only connects TinyGo exports to the SDK.

Use the SDK from an [OMS checkout](../../README.md). The module path in
[`go.mod`](go.mod) is still `github.com/SakanaAI/sakanacode/sdk/go`.
Keep that path in imports. The `replace` directive below points Go at the
local OMS source for a plugin two directories below the repository root.
Adjust the relative path if you put the plugin elsewhere.

```mod
module sakanacode.plugin/example

go 1.22

require github.com/SakanaAI/sakanacode/sdk/go v0.0.0

replace github.com/SakanaAI/sakanacode/sdk/go => ../../sdk/go
```

## Middleware plugins

Implement a handler that inspects a typed payload and returns only actions
declared in the plugin manifest:

```go
package main

import "github.com/SakanaAI/sakanacode/sdk/go/middleware"

func handle(event *middleware.Event) []middleware.Action {
	_, ok := event.ModelBeforeCall()
	if !ok {
		return nil
	}
	return []middleware.Action{
		middleware.ModelSystemAppend{Content: "Additional instructions"},
	}
}

func main() {}
```

Use payload accessors such as `TurnStart`, `ModelBeforeCall`, and
`ToolAfterExecute` instead of decoding `Event.Payload` directly. Plugin-owned
parameters and state remain local structs. Retrieve parameters with
`middleware.Parameters`. Read and replace host-owned state with
`middleware.GetState` and `middleware.SetState`; `Event.State` is the snapshot
captured when the invocation began.

The SDK owns event validation, action serialization, response correlation, and
host imports. The plugin still needs the small `sakanacode_abi.go` export shim; use
[`test_modules/counter/sakanacode_abi.go`](../../test_modules/counter/sakanacode_abi.go)
as the canonical middleware version.

## Tool plugins

Implement the invocation selected by the tools declared in the manifest:

```go
package main

import "github.com/SakanaAI/sakanacode/sdk/go/tool"

func invoke(toolName, argsJSON string) tool.Response {
	if toolName != "hello" {
		return tool.Errorf("unknown tool: %s", toolName)
	}
	return tool.Text("hello from OMS")
}

func main() {}
```

`tool.Text` creates a successful response and `tool.Errorf` creates a failed
response. Retrieve manifest parameters with `tool.Parameters`. The SDK stamps
the protocol version on every serialized response. Use the canonical tool ABI shim from
[`test_modules/weather_tool/sakanacode_abi.go`](../../test_modules/weather_tool/sakanacode_abi.go).

Outgoing HTTP is opt-in: import `tool/wasihttp` and use
`wasihttp.Client()` only when the manifest links WASI. Keeping the transport in
a separate package avoids adding the HTTP client to tools that do not need it.

## Engine plugins

Provide an `engine.Handlers` value containing typed submission and single-turn
handlers plus the plugin-owned sub-task handler. Switch on generated variants
such as `engine.UserInput`, `engine.Compact`, and `engine.End`; invalid wire
values never reach plugin logic. The engine package also exposes host operations
for model and tool calls, steering, spawned work, and lifecycle notifications.
See [`test_modules/std_engine/main.go`](../../test_modules/std_engine/main.go)
and its ABI shim for a complete implementation.

## Test plugin logic natively

Native builds replace Wasm host imports with test functions, so handler tests
need neither TinyGo nor a running OMS host:

```go
package main

import (
	"testing"

	"github.com/SakanaAI/sakanacode/sdk/go/middleware"
)

func TestHandle(t *testing.T) {
	oldLog := middleware.TestLog
	t.Cleanup(func() { middleware.TestLog = oldLog })
	middleware.TestLog = func(level, message string) {}

	event := &middleware.Event{
		Point: middleware.HookModelBeforeCall,
		Payload: middleware.ModelBeforeCallPayload{
			Messages: []middleware.Message{},
			Tools:    []middleware.ToolDefinitionSummary{},
		},
	}

	actions := handle(event)
	if len(actions) != 1 {
		t.Fatalf("expected one action, got %d", len(actions))
	}
}
```

Run a plugin's tests normally with `go test ./...`. The `Test*` host
functions in each SDK package may be replaced by a test and restored with
`t.Cleanup`.

TinyGo builds select real host imports through the `tinygo.wasm` build tag.
This is intentionally not the standard `wasm` tag: OMS targets for TinyGo keep
`GOOS=linux` and advertise Wasm through the custom tag.

## Build the component

The SDK supplies protocol and dispatch code; the CLI supplies the matching ABI
shim, manifest, and build configuration. From the OMS repository root:

```sh
cargo run --manifest-path cli/Cargo.toml -- \
  module new @me/guard \
  --kind middleware \
  --language go \
  --hooks model.before_call \
  --actions model.system.append

cargo run --manifest-path cli/Cargo.toml -- \
  module build guard/manifest.toml
```

## Packages

- `protocol`: checked-in DTOs generated from the language-neutral JSON Schemas
  in the repository's [`protocol/`](../../protocol/README.md) directory.
- `middleware`: typed events and actions, dispatch, and middleware host calls.
- `tool`: typed responses, dispatch, and host logging.
- `tool/wasihttp`: an opt-in `net/http` client for outgoing GET requests. The
  Wasm transport does not currently expose response headers.
- `engine`: generated engine variants, typed dispatch, and every engine host
  call.

Protocol maintainers regenerate the DTOs with the pinned upstream generator:

```sh
cd sdk/go
go generate ./protocol
```

Generated files must not be edited by hand. `./protocol/check-contracts.sh`,
run from the repository root, validates canonical positive and negative
examples; Go tests ensure the valid examples also decode through the generated
models.
