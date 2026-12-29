# Private workspace admission boundary

This document describes **only the memory-only scratch path** and its
committed-source prototype. On Linux, bare `/swarm <task>` opens the
[private project setup guide](swarm-private-project-worktree.md#start-from-a-task-interactive-linux-tui).
`/swarm` without a task shows status.

The explicit interactive `/swarm --scratch <task>` entry can ask for approval of exactly one
**synthetic memory-only scratch workspace**. It cannot run the task or
import project files. The full review screen names the current session,
unique private memory destination, virtual source slot and its exact
initial contents at revision zero. Type the displayed one-time code and
press Enter, or press Esc to decline. Bare Enter, paste, stale/unpainted
selection, resize, expiry, session activity and rebinding do not approve.
The challenge distinguishes consent from previously queued chat keystrokes;
as with other terminal dialogs, this trusts the local terminal, not a
physical-human attestation against software controlling it.

The dialog uses the terminal's independent input path, not a command
argument, session setting, assistant message, or file from the checkout.
After input, terminal ownership must return with an explicit successful
clear and restoration flush. A best-effort cleanup retry cannot authorize
that decision, even if the geometry and entered code are correct.
Only an idle builtin interactive workspace-write binding can offer it.
Its host epoch, exact live conversation/submitter revision, and existing
policy are rechecked; the confirmation cannot carry to a same-ID model
or permission rebind or a later offer. On approval, the host creates the
displayed in-memory SQLite destination and binds one generated file to
that grant. The receipt is **blocked** (no restricted executor), not a
completed run or an applied edit. No worker settings, model client,
tool registry, check or file write is admitted by this route.

The scratch demo is not a scripting authorization route. The separate
[checked headless project route](swarm-private-project-worktree.md) requires
explicit project inputs and local terminal approvals. Ordinary
chat and the signed-out passive swarm board use their existing paths.

The runtime waits for an admitted private authority to record revocation
before releasing run ownership. A timeout retains the in-flight
retirement; it never confirms rebind because the user pressed Stop.
Independent fixture tests also use temporary databases to check scope,
exact file versions, lease acceptance versus revocation, exact-intent
receipt recovery, and revision-specific review/check evidence. The
interactive scratch path has no release edit or evidence adapter.

The internal host broker is compiled in ordinary builds. The actual
post-consent startup uses its opaque registered file identity and checks
that the live revision-zero seed matches the displayed bytes and version.
It does not admit another operation merely because the preview succeeded.

Future private edits require a separate exact-data approval bound to
the same live owner. The broker checks the opaque file and captured
before-image, the expected write version, and the submitted typed data
before issuing a one-use lease. It returns an immutable host-recorded
receipt only after the SQL transaction and exact readback. There is no
release issuer for that second approval, and no release request route to
prepare or spend the edit. A synthetic operator exercises that broker
only under tests.

Test-only native rules receive different witnesses from the same sealed
receipt: current bytes for the verifier, and before/after plus trusted
approval data for the separate fixture review. Their outcomes live in a
fixture-only evidence table, not in the broker's authoritative edit
receipt; the release cannot generate such a reviewer verdict. The
fixture marker transaction checks both matched evidence rows, the exact
receipt and the still-live revision. A failed check/review or a stop
committed first forbids it. This is a memory-only test, not real user-task
execution, independent model review, or checkout adoption.

A compiled committed-source reader in the existing worktree crate can
capture exact approved regular text from an already host-owned, isolated
bare Git object directory. It pins a full commit ID and exact logical
name/blob pairs, never looks up HEAD, opens repository configuration,
executes commands, or falls back to packs or alternates. Scoped read
policy, size/type bounds, and the live approval epoch are rechecked;
the all-or-nothing byte capsule has a separate, synchronous private
handoff under that epoch. Ref movement does not silently change a
pinned commit; changing the trusted selection or revoking it invalidates
the old capsule. No released caller issues the anchored repository and
file-list input or invokes the native broker handoff described below. The
existing scratch screen is not authority to import any project source.

Before a live feature can use the seam:

- Obtain explicit approval of versioned real source files and an actual
  private destination without shared checkout metadata. The scratch
  preview does not authorize user source import, durable reopen or adoption.
- Implement the restricted native-intent adapter and real verifier
  without inheriting ordinary command or tool registry access, and bind
  their live permission revocation and evidence to the real destination.
- Gate every model attempt with verified counted transport, preserve
  independent review/check/repair evidence against the sealed candidate,
  and keep the real runtime blocked when any one gate is absent.
- Distinguish a verified private candidate, an approved versioned adoption,
  and edits to the active checkout. A private receipt never proves the
  last two; no write to a live user file without a shared authority.

## Separate committed-source handoff boundary

A native frontend holding a privately anchored committed source can prepare
an additional approval against the *same* already admitted private broker.
The view names the session, destination/run, base private revision, exact
source commit and each selected logical name/blob. It requires a distinct
one-time code and the same painted-frame and terminal-restoration checks.
The scratch code or slash text cannot approve this import. Nothing is read
from the pinned Git object directory before that additional approval.

The adapter holds the reader's live scope through synchronous delivery.
The producer supplies the exact bounded commit and visited path-tree objects
alongside selected blob bodies. Core independently verifies those ordinary
Git object IDs and the exact regular-file path membership with the pinned
Gix object library. A matching blob ID alone does not prove membership;
object evidence also does not prove the repository is privately owned or
that the operator approved it. Tree evidence can contain sibling names,
never unselected blob bodies, and is not logged or given to a worker.

The broker rechecks the destination's opaque owner and the current session,
read policy, epoch, approval deadline, revision and manifest. It records
one all-or-nothing read-only batch and exact readback in the same SQLite
revision transition;
read-only source rows are not editable broker slots and have no publication
or tool route. A stop recorded first by that authority rejects the import.
These bytes are never applied to any checkout or sent to a provider. The
broker returns metadata, not a verifier result or a claim a task ran.

There is no released issuer for the trusted private Git anchor or approved
file selection for this committed-source prototype. The explicit
`/swarm --scratch <task>` demo can show its fixed synthetic scope and
report blocked; the project guide does not import a bare Git anchor. Native synthetic tests hold the previously
consented handle for this handoff, with separate bare Git fixtures only.
Before a release uses this code it must supply a real trusted anchor, map
the exact immutable source to its authorized read scope, and own/drain the
terminal and conversation through the transfer. This does not support
packed Git objects, workers, publication/adoption, or real task execution.
Default standalone Core does not build the Git proof; the CLI compiles the
registry-only `private-committed-source` feature without enabling release
source issuance.

## Restricted participant I/O

The private broker has a separate compiled plaintext participant boundary.
A native host file-use grant must name a live revision, a bounded set of
opaque committed read-only IDs and the separate registered writable virtual
slot. That approval grants neither transport nor an edit. The boundary can
read only those exact committed rows, or observe that exact writable slot
and version. A participant can propose bounded typed ordinary data against
that observation. The same broker still requires a new, independent host
approval of the exact proposed data before leasing or recording any edit.
The single-use lease permit keeps the exact owner, revision, monotonic
deadline and cancellation state. The edit authority takes its SQLite write
transaction before deciding liveness, rechecks before the revision update
and at the final pre-commit decision, and orders that decision with revoke.
An expiry/cancel noticed there rolls back both revision and receipt. Disk
completion may follow the decision; a genuine prior receipt remains
recoverable without renewing authority or permitting more work.
A sealed private edit is not a reviewer or checker outcome. The independent
revision witnesses remain distinct, and stop, stale version, unconfirmed
retirement, or a foreign context deny access. No imported file becomes
writable simply because the operator allowed it to be read.

This entry has no ordinary agent, working directory, paths, tool registry,
command/process API, network, provider, or execution callback. The existing
`AgentSwarmBackend` creates ordinary agents and the ordinary or planner tool
registry; it is not a compatible executor. There is no release issuer of
a participant file grant or separately verified transport/billing admission.
Only synthetic tests feed a deterministic plaintext transformation through
the private broker and observe the existing separate fixture checks. No
public execution, project edit, model review or release success is added.
