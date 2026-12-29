# Crossterm 0.28.1 in OMS

OMS vendors this release to preserve both tty input and resize events when
they are ready at the same time. This is a narrow backport for the CLI, not a
general-purpose Crossterm fork or an upstream release.

- Upstream release: [Crossterm 0.28.1 on crates.io](https://crates.io/crates/crossterm/0.28.1).
- Published source revision: `492b764f9f132d302903ff6f2f55e96c1b8cd0ec`, as recorded in the original `.cargo_vcs_info.json`.
- Published archive SHA-256: `829d955a0bb380ef178a640b91779e3987da38c9aea133b20614cfed8cdea9c6`. This is the checksum of the original registry entry in the OMS CLI lockfile.
- The original [MIT license and copyright notice](LICENSE) are kept here and embedded in the OMS binary. Run `oms show-license` to print the full notice offline. The source includes the platform modules and named examples required by the manifests; the standalone upstream lockfile, docs, and CI files are not needed for this path dependency.
- The Unix Mio backport preserves deferred readiness for all sources and bounds immediate tty reads without changing inherited fd flags. It enables the `event` API of the already locked Rustix release. See upstream [issue #1126](https://github.com/crossterm-rs/crossterm/issues/1126) and [PR #1181](https://github.com/crossterm-rs/crossterm/pull/1181) for background; this backport does not pin either an upstream PR or a fork.
- OMS does not enable the optional `event-stream` feature. The optional path wakes on confirmed terminal closure, but is not verified for general asynchronous use. Do not reuse this snapshot as a general-purpose dependency.
