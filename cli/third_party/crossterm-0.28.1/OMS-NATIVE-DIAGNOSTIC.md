# Crossterm 0.28.1: isolated OMS native diagnostic

This is a test-only backport snapshot, not a release or a generic Crossterm fork. Do not merge the diagnostic draft.

- Upstream release: [Crossterm 0.28.1 on crates.io](https://crates.io/crates/crossterm/0.28.1).
- Published source revision: `492b764f9f132d302903ff6f2f55e96c1b8cd0ec`, as recorded in the original `.cargo_vcs_info.json`.
- Published archive SHA-256: `829d955a0bb380ef178a640b91779e3987da38c9aea133b20614cfed8cdea9c6`. This is the same checksum as the original OMS CLI lockfile entry.
- Preserve the original [MIT license and copyright notice](LICENSE). The package source includes the platform modules and named examples required by its original manifests; the standalone upstream lockfile, docs, and CI files are not needed for this path dependency.
- The same-release Unix Mio backport keeps deferred readiness for all sources and bounds immediate tty reads without changing inherited fd flags. Only the already locked rustix's `event` API is enabled. See the upstream [issue #1126](https://github.com/crossterm-rs/crossterm/issues/1126) and [open PR #1181](https://github.com/crossterm-rs/crossterm/pull/1181) for background. This snapshot is independently evaluated source, not an upstream PR or fork pin.
- The optional async path explicitly signals a confirmed terminal closure; Linux HUP/control tests exercised it in isolation. OMS does not enable `event-stream`. Transient-error races in generic async repolls are not certified by this diagnostic. Do not use this snapshot as a general-purpose dependency.
