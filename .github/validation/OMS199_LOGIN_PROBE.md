# Temporary #199 / #195 controlled login probe

**No production code is changed; this is not a native Swarm receipt.** This
branch is based only on public main commit
`b1aded55c4a4c5844131ea8aecca6e2bb821983a`. Run only on a disposable standard
GitHub-hosted Ubuntu 24.04 runner after review and approval. Do not push to main,
attach it to a PR, publish a release, pass an alternate checkout, or add secrets.
No private project or candidate input is accepted.

The source permit has exactly one synthetic mutable slot, `cli/src/prefs.rs`.
The negative control removes the single startup preference restoration call;
the restored control is the exact original public blob. Both complete 780-entry public baseline
manifests (including docs, SDK, CI files, eight committed Wasm components,
symlinks and lockfile) are rechecked against Git object IDs. The build sees
this exact full public source scope read-only, not just Rust source. Fresh Cargo builds use the fixed
1.100.1 toolchain, lockfile checksums, sealed toolchain and vendor trees (public crates only),
read-only inputs and separate bounded tmpfs targets. Compiler artifacts do not
come from a preexisting target/cache. Setup downloads only public toolchain,
packages and crates; its Ubuntu resolved base digest and installed image ID are
recorded, not claimed to be reproducible across dates. The 1.100.1 public
sysroot is staged in CI, not the runner user's usual toolchain directory, and a
no-source same-image same-UID read/execute gate runs rustc -Vv and cargo -V
before cold builds. After locked Cargo vendor acquisition, only the new public
work/vendor copy is normalized through owned no-follow directory/file
descriptors (ordinary single-link files only): add public read and directory
traverse bits, never file execute or any write permission. This does not alter
Cargo cache or file contents. The 548 versioned crate directories and package
checksums are checked against the pinned lock; the full vendor permissions and
bytes are then sealed. Committed Wasm bytes are
sealed, not regenerated or asserted source-equivalent. No candidate runs during
setup. The vendor-size gate is checked after trusted acquisition; it is not a
filesystem quota on registry downloads. A missing toolchain/image/dependency or incompatible runner is a failure.

The oracle uses the immutable baseline's `login_smoke.py` exercise from the
signed-out prompt through the original dual-PTY assertion, including Esc-cancelled first
login attempt, draft-preserving login, restored model in a simultaneous new bare
terminal, real request to the synthetic stand-in, no reopened browser, and
manual draft submission. It omits subsequent effort/recovery cases. It uses a
fresh synthetic TLS signer, home and loopback service inside a separate
network-none container. Oracle and candidate use different UIDs; the test
scripts and binary are read-only and the candidate has no usable capabilities.
A fixed helper runs under the app UID to create its own private state directories
and inert browser capture; no privileged chown is needed. The signer is owned
by the oracle, with 0600 fake keys and a separately readable 0444 public CA.
The opener is a separate oracle-owned 0555 executable in its own 0755 directory.
It writes only the bounded capture atomically in the app-owned directory and
sends one bounded marker to a separate oracle-owned FIFO per invocation. Both
controls must observe exactly two invocations, even if the URL were repeated.
The positive control also checks the exact independent user prompt for each
mock request, not only the absence of the older draft.
Oracle file reads use a pinned app directory descriptor, ordinary owner-checked
files and no-follow traversal with byte caps; only six pinned oracle import
files are mounted. Authorization captures register the exact HTTPS authorize
URL and fresh loopback callback port/path; the root oracle sends its fixed
synthetic grant directly over HTTP with no proxy or redirects. TLS request
body, connection/thread count, and terminal data are bounded. The captured
port is registered from the fixture application URL, not an attestation of
listener ownership for arbitrary untrusted code.
The local same-UID/no-capability fixture exercise checks certificate parsing,
synthetic signing/verification, capture shim and writable state; it does not
prove Docker UID transition or candidate login.
Only the named missing-restoration assertion counts as the expected negative;
build, sandbox, DNS, timeout and first-terminal failures do not. The normal
restored baseline must pass, and source and executable hashes are recorded.

Docker's regular isolation (not privileged, no host network, no host Docker
socket or writable host path, no model/account environment) is the basis of this
**fixed, reviewed public two-control** experiment. This is not enrollment of
arbitrary untrusted project code. Separate compiler and oracle PID namespace
containers, pids/memory/tmpfs/log/artifact caps and deadlines limit the experiment.
Docker's container configuration is inspected before start; cleanup retires the whole named PID namespace and verifies absence; cancellation triggers cleanup
with a second CI cleanup step, and the whole hosted runner is disposable if
GitHub force-kills the job. No artifacts uploaded. The intended branch-creation event can start one
reviewed job only; subsequent updates and reruns are gated out. Ordinary host OCI setup
packages and public vendor acquisition are not offline; both actual compiler
and oracle runs are isolated from external network. No host policy is relaxed.

Budget ceiling: one standard Linux job with a 120-minute per-invocation cap; two cold compilations each
capped at 40 minutes, two oracle calls each capped at 8 minutes, public setup
also bounded (job total wins). Model/service spend: zero. No runner purchase,
self-hosted privileged runner, or hosted service sign-in. This is a proposed
temporary branch, not authorization to consume billed CI allowance.

Prerequisites not yet proved on the runner: Docker network-none with local
loopback, exact public 1.100.1 toolchain availability, vendored dependency size,
cold build time and memory. If preparation/build/isolation/timeout gates fail, the experiment remains
blocked or inconclusive, not an expected negative. A parsed oracle whose
verdict differs from its required control is labelled CONTROL_MISMATCH. Passing the pair
only validates the exact public regression oracle and the fixed isolated
execution strategy. It cannot certify #199's private detached candidate or
support any user checkout. A future production enrollment needs explicit
owner-approved baseline/overlay, independently authenticated results, native
consent/revision binding, deadline and joined process proof, not conversion of
this script's stdout into a ProductCheckReceipt.
