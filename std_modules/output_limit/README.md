# Tool-output limit middleware

An OMS WebAssembly middleware (Rust) that shortens an oversized tool result
before it reaches the model.

## What it does

- Hook point: `tool.after_execute`, so it covers the result of a tool that
  ran. A result a module returns in the tool's place (`tool.short_circuit`)
  does not pass this hook and is bounded by the host alone.
- A result of at most `max_bytes` is left alone.
- A larger result is rewritten (`tool.result.rewrite`) to its head and tail:

  ```text
  Warning: tool output truncated (original 100000 bytes, 1000 lines)

  <first half of the budget>
  …[60150 bytes truncated]…
  <second half of the budget>
  ```

  The header and the marker count against `max_bytes`, so what this module
  emits never exceeds it.
- The rewrite names its kind, `truncated`, so the host records it under that
  code in the result's edit log.

## Parameters

| Parameter   | Default | Meaning                                         |
| ----------- | ------- | ----------------------------------------------- |
| `max_bytes` | `40000` | largest result, in bytes, this module emits for a tool that ran; a value under 1024, negative included, counts as 1024 |

Override it in the user-level `config.toml`, or from the settings screen:

```toml
[runtime.component_parameters.components."@std/output-limit"]
max_bytes = 20000
```

## Ordering

`priority = -200`: after the other modules that change a result, so a module
that compresses or redacts one sees it whole and this one bounds what they
leave. That is a default, not a guarantee: a result-changing module installed
with a lower priority runs after this one and may enlarge the result again, and
only the host's own limit bounds what it leaves.

A module that cannot change a result, such as `@std/read-before-write`, runs
after all of them whatever its priority, and is told the result was changed.

## Limits

The rewritten result travels back to the host in the module's response, which
`limits.max_output_bytes` caps at 8 MiB: room for a `max_bytes` of up to 1 MiB
even when every byte is a control character, which JSON writes as six bytes. A
larger response is discarded and the result is left as the tool returned it.
