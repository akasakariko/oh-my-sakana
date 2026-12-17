# Middleware load-check probes

From the repository root, run `oms module check` with the path to each
fixture's `manifest.toml`, for example:

```sh
oms module check test_modules/invalid-middleware/00-valid/manifest.toml
```

The CLI exits successfully for the valid module and reports an error for
each invalid module. The table lists the corresponding core probe results.

| Directory | Expected status | stage | code |
|---|---|---|---|
| `00-valid` | **Ready** ✓ | — | — |
| `01-malformed-toml` | Invalid manifest | manifest | `manifest.parse` |
| `02-wrong-abi` | Invalid manifest | manifest | `manifest.wrong_abi` |
| `03-wrong-kind` | Invalid manifest | manifest | `manifest.wrong_kind` |
| `04-unknown-hook` | Invalid manifest | manifest | `manifest.unknown_hook` |
| `05-missing-source` | Invalid manifest | manifest | `manifest.missing_source` |
| `06-missing-wasm` | Load failed | component | `component.source_not_found` |
| `07-corrupt-wasm` | Load failed | component | `component.invalid` |
| `08-wrong-world` | Load failed | link | `link.instantiate_failed` |

Notes:

- `00-valid` reuses the bundled `counter.wasm`; it is the control that proves a
  good module still loads.
- `08-wrong-world` reuses the engine `std_engine.wasm` renamed to
  `wrong-world.wasm`: a *valid component of the wrong world*. It compiles but
  fails to instantiate as middleware — the case a compile-only check misses and
  the new instantiate **probe** catches.
- `oms module check` validates a manifest directly, regardless of whether the
  module is enabled for the current project.
