# Private project worktree (development candidate)

## Start from a task (interactive Linux TUI)

In an idle workspace-write conversation, enter `/swarm <task>`. For example,
`/swarm fix the doubling logic` opens **Swarm project setup**, not a model
request. Type the existing relative file(s), separated by spaces. For each
file choose JSON syntax (**j**), a standalone JS function (**s**, then enter
your own input/expected cases), or no file-specific check (**n**). With exactly
the existing file `cli/src/prefs.rs` selected, Linux also offers **l** for the
[fixed OMS login regression](#fixed-oms-login-regression-linux). Its presence
in the guide is not evidence that a verifier is installed. All
selected files may be edited privately, including files marked **n**.
Nothing is discovered or opened by the setup. Do not choose a weaker check
to stand in for a necessary one: **x** stops when a requirement is not
supported. Checking a real account, another application's login, a shell
command, or arbitrary Cargo tests is not supported.

When all necessary checks are listed, **r** opens the separate native review.
Esc returns to the original task without sending; native preflight failure
or a declined initial scope also keeps the draft. Input arriving before
the first scope screen can accept input stays in the conversation; check
your draft before retrying. Once the approval screen owns input, a paste
cancels rather than granting permission or inserting the pasted approval
text into chat. The native approval panel asks supporting terminals for focus-change
reports; a received focus loss cancels it. Terminals may omit such reports.
The ordinary conversation does not turn this mode on. Existing role, preset,
agent, round and budget flags may precede the task and follow it into the
same project approval. A separately approved export produces a data-only
patch; the original checkout is never automatically modified.
`/swarm` with no task still opens status. For the bounded, memory-only
demonstration, use the explicit TUI prefix `/swarm --scratch <task>`.
It cannot use project files, run workers or verify the requested task.

For counted OpenAI project runs, the shared run budget must be **16–128,000
tokens** (inclusive). Factory presets are **eco 60,000**, **balanced 100,000**
(the default), and **deep 128,000**. These are ceilings, not per-worker grants
or estimates of actual use. A previously saved preset is not migrated or
silently reduced. A malformed or unreadable saved configuration also blocks;
only absent settings use factory defaults. If a budget, saved or explicit, is out of range,
the run stops before staging or sending. Choose a valid one-run limit yourself,
e.g. `/swarm --budget 16000 repair JSON`, or intentionally edit the preset.
Selecting an unsupported ordinary model still blocks: changing a budget does
not authorize switching accounts or models. The explicitly selected native
Anthropic Worker is a separate route with a larger required reservation.

## Explicit file manifest

A current working-copy selection is deliberately distinct from the
memory-only scratch feature. An explicit equivalent starts with
`/swarm --project-file src/main.rs --project-file Cargo.toml <task>`.
The native consent frame must show the exact approved project-file list.
Files are captured at confirmation, so this includes existing uncommitted
edits, not just HEAD. Existing ordinary UTF-8 text files in the
current confined project are admitted; `--project-new path` explicitly reserves a
finite absent path for creation, and `--project-allow-executable path` separately
permits a Git executable-bit change on a selected path. Separately authorize
deletion with `--project-allow-delete path`; a selected path's creation or
deletion stays in the private tree; no directories, implicit recursive
copy, administrative metadata, symlinks or credential discovery. A selected
path still needs the existing session read and write policy checks. Refused,
unstable, oversized or unsupported selections do not fall back to a wider
scope. Project and patch destination paths must be exactly representable in
the native approval rather than collapsing distinct native names into a
lossy display. Quoted native path spellings make trailing whitespace and
escaped delimiters unambiguous.

## Explicit built-in JSON syntax path

The narrow native interactive candidate accepts, for example,
`/swarm --project-file settings.json --check-json settings.json --budget 16000 repair invalid JSON syntax`.
The file and the relevant required built-in check are displayed in the same
initial native scope. Model roles must resolve to the enrolled counted
same default-effort official OpenAI profile, using one of the explicitly selected
model IDs below per role; unsupported profiles or unknown credentials block the run before capture. The user sees
the resolved role assignments and run limits before approval and must then
separately approve every exact counted role request and every checker
revision. Pending requests appear on the status row and board without
taking the composer. Press F9 in the conversation (draft preserved), or
use `/swarm approve`, to open the pending native challenge. From the
board, Esc returns to the conversation before F9. If another Worker settles
while your approval is open, that displayed balance can become stale. The old
approval sends nothing. Review the updated balance and type the new code
(F9 again in the TUI) to send the unchanged request; you can still decline.
This is not a retry of a submitted provider request. The original absolute
deadline continues while waiting. No other provider or model is selected
as a fallback.

The JSON checker is a fixed native-host implementation of JSON syntax, not
a shell command or execution of code from the project. It parses the bounded,
already admitted immutable file bytes without filesystem or network access,
output files or child processes. Only an actually joined checker task on the
current approved revision, before the absolute approval expiry and without
cancellation, may become built-in check evidence. It has no OS process exit
code. A failed check still requires repair even when a reviewer votes yes.
A verified outcome refers to the exact evidenced required checks and
independent review, not to unrun schema, application, or compiler tests.
Unsupported necessary checks block verification. The separate CLI headless route also requires a trusted controlling terminal
for every native approval. Arbitrary executable checks, other provider
profiles, and actual paid-model benchmarks remain unvalidated.

## Explicit pure JavaScript function checks

For a selected standalone function expression in `logic.js`, e.g.
`raw => JSON.stringify(JSON.parse(raw) * 2)`, use:

```text
/swarm --project-file logic.js --check-js logic.js [{"input":2,"expected":4},{"input":5,"expected":10}] --budget 16000 fix doubling
```

The JSON test-vector array is directly registered by the human on the native
command, not read from a file editable by an agent. It may contain internal
spaces; supply 1–8 cases per JS file and no more than 4 KiB total canonical
oracles per run. The native project approval and every exact repeated check
show the canonical vectors and their SHA-256. A changed oracle requires a
separately registered and approved run. Model-facing check commands include
the file and oracle digest, not the expected vector contents.

Before sending even a Coordinator role request for a required JS check, the
scheduler asynchronously prepares the trusted fixed VM and runs an inert
self-test without source or oracle. Failure or cancellation blocks all role
requests. Cold trusted compilation is joined even on cancellation, and is
separate from the later approved check's execution window.

The selected immutable source is evaluated as a synchronous function
expression in a fresh QuickJS-Wasm guest per case. It receives a JSON
**string**, must return a genuine JS string containing one JSON value, and
must not leave asynchronous jobs. The host parses the result and compares
it to the fixed JSON expected value. Equivalent decimal number spellings
such as 1, 1.0 and 1e0 are equal, including inside arrays or objects. Numeric
tokens must round-trip to the same exact decimal value through the JSON
parser and remain within the safe JS magnitude (absolute value at most
9007199254740991). Use strings when higher precision is required; an
unsupported oracle number is refused, not silently rounded. There is no tool bridge, host/project
filesystem capability, module loader, subprocess or network. It is not Node,
npm, browser or system-language test support. Source is limited to 128 KiB,
guest result to 4 KiB, and the check has a five-second execution window
within the original absolute approval deadline; cancelled or expired results
are never accepted. The host waits for the actual guest execution to join.
An enrolled vector check proves only the observed measured cases, not determinism
(the isolated guest can compute with time or random values); a missing relevant
application test still blocks verification.

## Fixed OMS login regression (Linux)

The explicit scope for this optional checker is `cli/src/prefs.rs` with
`--check-oms-login` (a flag with no additional argument). In the bare guide
this is the **l** choice for that one existing file. Native command syntax:

```text
/swarm --project-file cli/src/prefs.rs --check-oms-login fix the login selection lost in a new terminal
```

**Deployment boundary:** the verifier and OMS use a local socket on a
dedicated, credential-free validation VM. Normal TUI and headless Swarm
model roles require a real counted provider profile. There is currently **no
supported real-provider deployment combining those two conditions**. Do not
move credentials there, grant Docker access, tunnel the socket, or switch to
a different transport. The fixed check itself is connected to the native
scheduler; its [operator-only acceptance](swarm-fixed-login-acceptance.md)
uses **only local scripted role replies**. It is not a paid Swarm run. On
ordinary installations lacking this worker, requesting it must block.

**What gets tested:** the verifier builds the fixed public OMS base
`b1aded55c4a4c5844131ea8aecca6e2bb821983a`, replacing only
`cli/src/prefs.rs` with the frozen UTF-8 contents of the approved private
revision (at most 128 KiB for the checker itself). Separately, the native
model approval must fit its complete byte/token limits. Longer files, tasks,
corrections or diffs can therefore be refused earlier, not trimmed or sent
silently. A small explicitly chosen token budget may be insufficient for a
whole-file replacement; the software never increases it automatically.
It exercises the resulting binary in two terminals with a synthetic account
and an isolated loopback service. No real account or external network is used
by the check. This is **not** a build of your whole working copy, a test of
other uncommitted changes, or a general authentication/Cargo test. Model
roles are separate: each model request needs its own approval and may be
billed; choosing the verifier does not approve any such request.

**What must be enrolled:** a local operator must have enrolled the fixed
verifier and this exact project directory. The operator's worker must have
passed its positive and negative controls. The guide does not search your
repository or inspect its contents to offer **l**. The initial selected
file must be the known public starting version or its fixed broken control.
After you request scope review, the TUI checks local worker availability
in the background. Typing or Esc abandons that pending setup without
discarding your input. No files are staged and no role is requested by
this lookup.
Extra files, a new path, deletion or executable-mode permission, and mixed or
duplicate checks are refused rather than ignored. An absent verifier or
ineligible source blocks role requests, with no shell, JSON or JS fallback.

**What you approve:** first review project scope. For each check, review the
pin, selected path, private revision and frozen input digest and byte count.
That check offer must be confirmed within **120 seconds**. A separate execution
window of up to **48 minutes** starts only after confirmation. A timeout,
cancellation, unavailable executor or stale result is not a successful test.
Repair and recheck need new approval for the resulting revision. A passing
result covers only this fixed regression; it does not apply a change to your
original files or establish that all application tests pass.

## Explicit native headless use (Linux)

The headless command uses the same actual project broker as the interactive
route. Example, using an already configured eligible local official profile:

```text
oms --model openai/gpt-6.2-sol --json swarm --project-file logic.js --check-js logic.js '[{"input":2,"expected":4}]' --budget 16000 'repair doubling' > report.jsonl
```

A controlling foreground terminal is mandatory and separate from redirected
stdout. Stdin may supply a bounded task prompt, never a confirmation. A plain
pipe or detached process cannot approve a request. Each exact scope, role,
check and data-only patch export must be completely displayed and directly
confirmed on the native terminal. Changing the terminal state, old/queued
input, a rejection, expired original deadline or cancellation cannot grant
work. Model generation may be billed after an exact separate role approval;
there is no automatic catalog request, provider fallback or role retry.
Headless uses a metadata-only selection of the enrolled official OpenAI
profile; it does not activate other saved provider accounts or query their
keys. The same account can use either provider-managed Responses model ID,
`gpt-6.2-sol` or `gpt-6.1-terra`. Neither is an immutable dated snapshot.
For example, add `--worker-model openai/gpt-6.1-terra` to the command above
to select Terra for workers; coordinator and reviewer still inherit Sol.
Existing `[runtime.swarm.roles]` can hold the same override. An unlisted
model ID/alias, a different account, or an explicit effort override is not
enrolled on this route. A retired GPT-5 selection stops and requires explicit
reselection; it never silently changes your role model. Standard tier and
no-cache-breakpoint policy apply. This two-model example uses only OpenAI.
An access or rate refusal pauses that role rather than trying a different
account, model or retry. The exact enrolled model/default effort, required role routes and
budget must be valid before opening the selected credential store. The
dedicated counted path does not treat unreadable or malformed saved account,
provider, or swarm configuration as empty. Unknown state keys (for example
`reasoning_effort` instead of `reasoningEffort`) and unknown keys under
`[runtime.swarm]`, its roles, preset limits, or pricing rows are refused, but
unrelated runtime sections and ordinary interactive startup keep their existing
behavior. Repeated provider identity or credential-binding fields are
ambiguous and refused. Configured prices must be finite and nonnegative; an
unrepresentable estimate is unknown, not zero or an invoice. Absent
files/sections may use defaults, but when
several accounts are configured, an account-qualified
model, explicit provider, or valid active saved account must identify the
destination; it never picks the first account merely because it is listed. An
incompatible saved model requires an explicit enrolled model. A selected
OpenAI environment key does not open the vault. The default Linux owner-only
v1 plaintext vault is physically read within an 8 MiB limit, but only the
selected slot is returned; other string values are schema-validated and
not retained or queried as account keys. Unenrolled stored keychain routes
require the selected environment key instead.

Headless admission rejects a profile, home or temporary destination inside the
source project (including resolved startup path aliases), or a source
project inside the profile. This startup path check is not a guarantee
against arbitrary concurrent filesystem, mount or hard-link changes. It does
not initialize the CLI file logger. Each admitted run uses a
fresh, confined, host-only in-memory conversation
binding, not a normal unchecked conversation: no repository activation file
read, transcript/index creation, ordinary engine loop or startup extension.
No automatic writes to the original checkout; the reviewed patch is only
exported separately by direct native approval. Output records distinguish
verified, blocked, cancelled and skipped/unperformed checks; a result from a
previous private round cannot establish the current one. Retained private
directory paths and reasons are displayed on the controlling terminal, not
forwarded in role requests or JSON records. An unavailable native terminal
cannot be replaced with pipe-based approvals. Only the current Linux native
private-worktree and enrolled checks/profile are supported. Other engine,
MCP, resume, bare, full-access and original report-path flags are not supported
on this scoped route.

A separately configured London Worker is **not enabled in production**:
an allow-list, label or bearer cannot certify that the principal cannot
create a Marketplace subscription. Without an independent trusted account
registration the release command stops before either account sends
anything. See [the bounded dual-recipient experiment and its limits](swarm-counted-provider-enrollment.md#secondary-london-worker-what-is-actually-enabled).

Local native regression harness (requires actual Linux tty and test binary):
```text
python3 -B cli/tests/swarm_headless_native.py <release-oms-binary> <matching-core-lib-test-binary>
```
The Linux CI lane builds the normal release CLI and Core's unit-test executable
from the same checkout. Release guard cases deny socket/connect and never
authorize a provider. The Core-only witness drives the **same** native
terminal, schedule, checker, report and export transaction, substituting only
the enrolled model wire with a sealed listener bound to numeric IPv4 loopback.
It compares the displayed request bodies to actual received bytes, exercises
a failing pure-JS check, repair, a fresh review and recheck, and separately
accepts or refuses exporting the reviewed patch. It also tests direct refusal,
cancellation, accounting for an already submitted synthetic request after a
real join, and the unmodified approval deadline. The first Ctrl-C requests a
graceful stop and normally preserves the final report. Interrupting a pending
patch export exits 130 without writing the patch; the report still records the
verified work and its usage. Typing `no` to that optional export instead leaves
the verified command successful. A second Ctrl-C requests exit 130 and can
skip a stdout report whose first byte has not been written, even if the pipe
is full. Neither press abandons owned cleanup or splits a started JSON record;
its existing output deadline still applies. A broken or stalled sink can
still fail. A concurrent original edit
must survive; no test transport or unprompted consent option exists in release.
This is not proof of a real paid provider, arbitrary application tests,
non-Linux hosts, or a production cross-provider benchmark.

Each private revision is independently created through the host's pinned
native temporary parent. The parent and original project identities are
verified before capture; project/Git ancestry and inherited Git workspace
association are refused. On enrolled Linux-native local filesystems,
directories and source files are owner-only 0700/0600 (0700 for executable
text) at creation; exact creation-time identities and permissions of files
and directory ancestors are checked instead of relying on the umask.
macOS and Windows lack an enrolled native owner-exclusive ACL proof here;
this new project scope refuses before reading source on those platforms.

Each private revision is an independently created physical directory, not
a Git worktree linked to the source repository and not a filesystem grant
for workers. The host's selected file identity, version and exact bytes
are the authority. Complete proposed changes are accepted only against a
current host-issued observation; conflicting or out-of-scope batches do
not partially commit. Disjoint accepted edits can advance the shared tree
without invalidating an unchanged file's observation. The private disk
tree is checked against those authoritative bytes and membership, and the
previous physical revision is discarded on commit. External edits of the
original checkout do not become part of an ongoing private revision.

Trusted synthetic data-only checkers receive immutable, exactly selected
versioned bytes and can create bounded text output via a separate
owner-only disposable output tree. They receive no source filesystem path.
Neither generated output nor a fixture source's unexpected changes are
copied back; fixture evidence is explicitly marked synthetic and cannot
mint a real release check or export receipt. Actual shell/compiler check
enrollment needs a host-authorized, independently verified narrow native
read-only source and separately writable output sandbox; the ordinary
shell policy is not that authority.
A separate native registration challenge displays a fixed opaque executable
recipe and arguments without opening its file. Current direct confirmation
captures the executable's regular-file identity and digest, bound to the same
session and run. The owner gate and ordinary submission publication gate
jointly linearize a logical read-start ticket, without holding either lock
during filesystem I/O. Earlier revocation/publication refuses the start;
subsequent observed cancellation stops further opens/chunks and discards the
result. An in-flight syscall may still finish, so this is not a guarantee of
zero physical bytes after mid-operation revocation, or proof of a production
native checker issuer. A subsequent independent native check consent lifecycle binds
that host-confirmed registration (exact executable and arguments), the current host session,
the host-generated run identifier, current private revision and selected source
digest, an unoccupied independently placed private output reservation, finite
output limits and no network. Each confirmation challenge and permit is
single-use, expires, and is invalidated by cancellation or binding changes.
The release has deliberately not enrolled a general executable registry or
arbitrary exact-source/private-output process executor. The separate fixed OMS
login recipe above is not such a registry. The generic synthetic
lifecycle cannot start a command or create a real completion receipt, and
accepting otherwise valid consent still reports that concrete blocker.
Provider role consent and native checker consent are independent scopes. The
current single native modal epoch retires an outstanding, unconsumed offer or
permit when another approval is started; they must be confirmed and consumed
sequentially. An already confirmed executable registration is not a pending
challenge and remains bound to its original active session and run. A separately confirmed, selected-credential counted worker dispatch
primitive now has a run-bound immutable ledger, native owner/session
revocation and a per-attempt lease. Its one-use typed Worker contractor
admits only the exact task/selected evidence and a settled current response,
and may accept a proposal exclusively in the approved private tree. The
owner and native session publication gate jointly linearize the final
revision swap after private staging and validation. Neither ordinary
session publication nor the original dispatch cancellation can be
ignored by a late proposal. This Worker contract uses synthetic local transport validation. A separately
confirmed typed Coordinator can propose scoped tasks and requested check
descriptions, and a separately confirmed typed Reviewer can analyze the
exact current diff and current host-issued check receipt, without creating
a verified artifact. Each invocation shares the same owner-bound budget
but requires distinct exact native approval. Synthetic receipt issuance remains test-only. The narrow interactive
built-in JSON and pure JS routes use the actual host parser or isolated
function evaluator with separately bound checker evidence. Only an enrolled
fixed OMS login worker can supply the login regression's own evidence.
General required executable-check routes and real
paid-provider validation remain unavailable. A provider
credential or disclosure allowance never grants native checker authority,
and vice versa.
The existing bounded swarm scheduler can consume this private authority via
an opaque, separately enrolled native role route. It admits the exact
selected scopes, serializes conflicting workers, posts only real host edit
receipts, joins checks and requests a fresh independent review on each
bounded repair round. A review must return its exact host-issued invocation
ticket (private revision, complete evidence, role and configured reviewer).
A proposed final result needs the untruncated patch, that revision's
accepted check receipts and this exact independent reviewer evidence.
Settled Worker token usage is reconciled once by its host-known task/round
even if scope admission, cancellation, or a worker's pre-entry join refuses
the already-paid proposal. The rejected text and edit authority are
discarded; subsequent scheduling cannot count that receipt again.

The private owner publishes an authoritative per-file version index
atomically with a successful physical-tree version swap. A new trusted
Worker broker can carry a scheduler's actual admitted task through a
one-use host channel and a separate explicitly file-scoped native
approval. Only the selected owned/context file identities constrain that
Worker's dependency lease; other accepted private changes need not
invalidate it. Changed read dependencies refuse late proposals, while
whole-version Planner/Reviewer approvals remain exact globally. Neither
the state mutex nor an owner or session publication gate is kept across
the approval dialog or provider I/O. The original assigned Worker's
settled usage remains one-use accounting even when a task is reassigned.
Physical check/commit and native session gates still enforce actual
current private evidence. The native bounded role broker now drives Coordinator, Worker and fresh
Reviewer from the scheduler through owned request/reply handles. The
Reviewer receives a current read-only disclosure of host check records
and must return the original scheduler nonce/evidence relationship. The
deterministic local full repair fixture exercises actual private edits,
failed check, fresh independent review, repair, fresh passing check, and
fresh independent review before a separate patch export. This remains
explicitly synthetic check provenance. The general native executable-check route remains unavailable; actual enrolled narrow built-ins are described above. Predispatch expiry or a retained/dropped frontend handle
cannot force an old queued role to spend or block termination.

A joined verified run exposes its immutable artifact through
`/swarm export`. The separate native terminal frame displays each page of
the escaped exact patch and the proposed owner-only file path. Only after
the last page, current direct confirmation, and successful terminal
restoration does the host create that new data-only patch file. Cancelling or
resizing a non-writing export attempt invalidates its challenge but retains
the same reviewed artifact for a fresh consent, while a successful export or
session revocation cannot be replayed. Exact display construction is bounded
before the first page; if the representation does not fit a supported terminal
or the review capacity, nothing is exported. The bounded fixed-size approval
surface is admitted before allocating its terminal buffers, with a total
area of at most 65,535 addressable cells. The absolute patch capacity is
checked before the current window header, so a fundamentally unexportable
patch is not confused with an undersized header. A geometry-only failure may
fit in a larger supported terminal; a patch exceeding the absolute review
limit even at maximum width cannot be retried successfully.
Rerun smaller separately checked and reviewed changes; if a single-file change
still exceeds that absolute limit, this version cannot export it. A truncated
diff never earns approval. The original
checkout is never automatically modified, because independent outside
editors are not governed by the private host's version gate. The operator
may reconcile or apply the patch independently without silently overwriting
intervening edits.

**What can finish in this candidate:** the Linux private-project route can
run explicitly approved roles and return a reviewed patch for a task checked
by the enrolled JSON or pure-JS verifier. The single OMS login regression
additionally requires its own enrolled Linux worker and approved frozen input;
the command or guide alone does not prove it ran. The memory-only `--scratch`
preview cannot verify project changes. An arbitrary Cargo command or other
application-login test still has no enrolled runner: stop as **Blocked**
rather than reporting success from an unrelated check. No route automatically applies the
patch to the original checkout. Local CI uses synthetic files and loopback
providers; it is not evidence of a live provider run or a verified user project.

For actual, explicitly approved offline executable/stdio cases on a qualifying
unprivileged Linux host, see [offline native checks](swarm-approved-native-check.md).
