# OMS Rust SDK

The [OMS](../../README.md) Rust SDK retains the crate name `sakanacode-sdk`.
It generates protocol types once from the JSON schemas in
this checkout. Import them from `sakanacode_sdk::middleware`, `::tool`, or
`::engine` according to the plugin kind. Component WIT bindings and host
functions remain in each plugin.

To depend on this crate from a plugin in the source checkout, add a local path
dependency to the plugin's `Cargo.toml` (adjust the path for its location):

```toml
[dependencies]
sakanacode-sdk = { path = "../../sdk/rust" }
```

For example, a middleware plugin can use
`sakanacode_sdk::middleware::MiddlewareEventEnvelope` instead of
expanding the schema with `typify` locally.
