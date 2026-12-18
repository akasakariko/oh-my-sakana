# OMS plugin protocols

This directory is the language-neutral source of truth for JSON exchanged
between OMS and Wasm plugins. Schemas use JSON Schema Draft 2020-12 and are
versioned independently for each plugin API.

WIT and JSON Schema have separate responsibilities:

- `core/wit` defines component exports, host imports, and their primitive
  ABI parameters.
- `protocol` defines the JSON carried in parameters whose WIT type is
  `string`.
- Each language uses its ecosystem's schema generator and adds only
  language-specific runtime behavior around the generated DTOs.

See the [Rust SDK](../sdk/rust/README.md) and [Go SDK](../sdk/go/README.md)
for examples of using these types in OMS plugins.

## Maintainer commands

Run from the repository root.

```sh
./protocol/check-contracts.sh
```

The script requires `jsonschema-cli` and `jq`. It validates every positive and
negative example against the matching API contract. Language-specific
generators are intentionally separate from this language-neutral validation
command.

## Compatibility policy

The `v0` schemas describe the existing wire format. Readers should tolerate
unknown object properties so fields can be added compatibly. Required fields,
discriminator values, and existing field types cannot change without a new
protocol version.

The schemas intentionally describe protocol-owned JSON only. Tool arguments,
plugin parameters, middleware state, engine sub-task parameters, and tool
results may be application-defined JSON and therefore remain unconstrained.
