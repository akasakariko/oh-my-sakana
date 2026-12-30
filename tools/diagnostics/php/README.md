# PHP diagnostics

The fixed peer is [Mago 1.74.0](https://github.com/carthage-software/mago/releases/tag/1.74.0)
at `/opt/oms/diagnostics/mago/1.74.0/mago`. The administrator, not OMS, may
install the official native binary there after verifying the release's digest.
The executable and ancestors must be root-owned; never use vendor/bin/mago,
a Composer wrapper or a project-controlled path. For the Linux x86-64 musl
archive the SHA-256 is `205e70058cd156907f7234f97f09f90b3451f5c958503180d120a31b84d621f0`.

This is the versioned, syntax-only mode: one worker, external extensions,
analyzer, linter, architecture guard and formatter disabled. No PHP process or
project workspace is launched:
`mago --threads 1 --no-extensions language-server --no-analyzer --no-linter --no-guard --no-formatter`.
The upstream language server is experimental. Run the real protocol check
with `python3 tools/diagnostics/test_crps_protocol.py php /absolute/path/to/mago`.
