# Verifying the fixed OMS two-terminal login route

The OMS program under test and the application that it checks are **two
different things**. The former may be a private OMS candidate. The latter is
always the enrolled public OMS base `b1aded55c4a4c5844131ea8aecca6e2bb821983a`
with exactly one owner-selected overlay, `cli/src/prefs.rs`. In particular,
this cannot compile the rest of an arbitrary checkout or establish that a
private OMS build or release has passed its ordinary CI.

The operator-only fixed worker must already have its own isolated Linux
execution host, offline pinned build and oracle images, and successful real
red/green qualification. Do not grant OMS or the person running it access to
Docker, a host shell or credentials to make an unsupported check pass. A
missing, changed, unqualified or busy worker is a blocker, not check evidence.
See the operator [worker reference](../scripts/oms-login-verifier/README.md).
The [interactive and CLI guide](swarm-private-project-worktree.md) describes
the explicitly selected user path. Ordinary startup, update, and other check
types do not proactively use this worker.

**No real-account end-user deployment is asserted.** The operator VM must
remain free of real user, SSH and provider credentials, and its worker is
local-only. Ordinary counted provider roles cannot run there with a genuine
account under that rule. The acceptance below replaces the *role transports*
with local scripted replies; it never replaces the checker, grants a model
account, enables a release test-mode switch, or proves a live normal-model
workflow. A missing qualified host leaves even this narrower acceptance
unverified. Do not provision credentials, tunnel the socket, or relax isolation.

## Acceptance on an already enrolled private validation host

Do not register your original working copy. Provision a disposable working
copy of the **public** baseline as the test subject, with a non-executable
`cli/src/prefs.rs` whose SHA-256 starts `a8fed8560fe2f2f7`, and an unrelated
private temporary retention directory. The optional test requires an existing
operator enrollment for that exact directory identity and the qualified
fixed worker. The path below is test-only; it cannot redirect the product
socket, enroll a folder, or relax permissions.

From the OMS **candidate** to be checked, first use `--list` to confirm the
name exists in this exact build, then run this one case:

```sh
test_name=swarm::orchestrator::project_execution::tests::counted_worker::enrolled_oms_login_real_negative_then_repair
cargo test --offline --locked --manifest-path core/Cargo.toml --lib -- --list
OMS199_PUBLIC_LOGIN_FIXTURE=/absolute/path/to/enrolled-public-b1 \
  cargo test --offline --locked --manifest-path core/Cargo.toml --lib \
    "$test_name" -- --ignored --exact --nocapture
```

Require **1 passed**, not just exit 0 (no matching tests also exits 0). This
fixture sends scripted coordinator, worker and reviewer messages to an
in-process/local test transport; it does not use a provider account, make a
paid model request, or write to the enrolled public checkout. The register,
approval, private edits, required checker, review, repair and export
verification in the candidate use the real product code.

1. The first private edit removes startup-provider restoration. The trusted
   worker must cold-build those selected bytes and independently observe the
   fake account failing to restore in a separate second terminal. The recorded
   source SHA must be `73ccb6a33acd91449760538152e925b218ffa892a7ecfc3e8afd93884fe0ab3c`.
2. The repair restores the behavior and adds an inert comment, making this a
   **different input even from the worker's public green control**. A separate
   cold build and two-session oracle must pass, with matching source and
   nonempty compiled-binary digests. An approving reviewer cannot override the
   first failure.
3. The file at the original path must remain byte-for-byte unchanged. The test
   discards the separately approved patch export. Without both trusted joined
   results, the test must fail; it does not use a fake service as fallback.

Each check has a short independent launch consent and a separately disclosed
48-minute maximum after confirmation; the test allows up to 97 minutes for
two checks and the surrounding workflow, excluding building the test itself.
The operator's prior image qualification is separate. A passing public
CI control, unit-test socket pair, canned model reply, or green Linux build
alone does not satisfy this acceptance case.
