# Counted Responses enrollment decision

**Do not infer a full swarm route from provider configuration.** The
single-role counted transport can now be enrolled only by the consumed
native approval for one exact request pair from the already selected
official credential-bound session. The current full-project CLI still
refuses launch without all independent role and checker registrations.
No real provider calls, account billing verification or cost measurements
have been executed during development.

## Existing interfaces cannot enroll the profile

* `Provider::api_key()` (`core/src/providers/api_login.rs`) returns a bearer
  string from environment or saved login, without a typed org/project
  enrollment or scope. `resolved_base_url` (`core/src/providers.rs`) can read
  an environment URL override. The old swarm role-client builder now
  refuses before resolving settings, reading credentials or creating
  an ordinary retrying client. Do not use ChatGPT login as a fallback.
  A saved conversation binding from `Provider::session_key_for` pins a
  URL/key combination for history, not verified billing authorization.
* A local provider cache/session label can partition history but cannot
  authenticate the billing project. [API authentication and request IDs](https://developers.openai.com/api/reference/overview)
  documents bearer credentials and optional org/project headers. These are
  authorization inputs, not proof obtained from an output body or a request ID.
* The existing no-grant headless path denies before resolving a model.
  The separately developed private scratch consent confirms only an isolated
  local action. It has no account, endpoint, context disclosure, inference
  cost or provider authorization. Resolving credentials just to deny would
  defeat the placement of that boundary.

## What the synthetic HTTP check establishes

The core `restricted_budget_socket` tests send only a fixed fictional task
and reviewer instruction to a test-owned IPv4 loopback listener. They use
the same stateless serializer and budget ledger as the sealed counted path.
The scoped host accepts the exact authorized bytes and cap for each role,
and denies an unlisted role or the local verifier before reserving or
sending. An explicit role override with an unknown provider prefix never
silently becomes a model on the current provider. The same ledger tracks
all roles: reserved count slots, conservative committed generation slots,
held-or-spent tokens, and separately confirmed input/output tokens and
confirmed responses. Unknown usage cannot appear as verified usage or known
cost. A pre-count failure refunds the generation reservation; a generation
failure after conversion retains it conservatively. Freeze/revocation and
the final local dispatch gate share one lock.

The count slot is consumed once. A fresh generation slot is issued only
after the corresponding exact count receipt and token reservation. The peer
witnesses both balances as it receives the bytes. A service failure does
not retry; an authenticated HTTP 5xx holds the full reservation and only a
separate native consent can use any remaining slots. Auth or quota refusal
(401/403/429) or an unusable final receipt freezes new admissions. An
already submitted, independently validated response is still accounted to
its original role if a concurrent refusal closes that run; its output is
not admitted after the gate closes. Final acceptance of a typed plan or review,
and the final in-memory swap of a private Worker revision, each recheck the
same ledger under its lock. A revision accepted before the refusal remains
in place. A verified 401/403/429 that closed the ledger determines the run’s
pause reason regardless of worker join order; only the original rejected
attempt is identified as receiving that HTTP status. If an unverifiable
receipt closed the ledger first, the run instead reports that original
block, even if a later throttled worker finishes first. Each submitted
attempt keeps its own observed failure and conservative debit. Native reports
distinguish a complete, bound response that omitted usage from one whose
reported usage did not verify. A response not actually observed before the
user stopped the run or its authorization expired provides no such evidence.
Local cancellation alone cannot establish a refund.

This bounded HTTP/1 fixture has no DNS, remote URL or credentials, accepts
only the scoped synthetic bytes, and does not follow redirects or consume
encoded/streaming responses. Expiry/revocation prevent new handoffs, not
recall of bytes already sent. It tests local framing and accounting, not
TLS, a real account/role grant, a paid request, provider billing or real
benchmark results. The CLI model-start denial is unchanged. No scope is issued from a provider
slug, worktree approval, profile setting, conversation history or worker
output. The earlier standalone carrier did not establish end-to-end execution. The dedicated native route now connects the scheduler to individually approved roles and enrolled built-in checks; see [current private project scope](swarm-private-project-worktree.md). A real TLS connection
and billable account have not been verified against the provider during
development. Per-role accounting on the local mock is preparation only;
neither benchmark cost nor provider billing is verified.

## Optional official Anthropic Worker (Linux native headless)

This separate recipient is limited to the existing official `anthropic` built-in
profile and pinned `claude-haiku-4-5-20251001` model. The primary Coordinator and
Reviewer remain on their existing eligible OpenAI account. Register the official
Anthropic profile using ordinary OMS profile registration (or add only
`{"builtin":"anthropic"}` to your existing providers.json). Set
`[runtime.swarm] allowed_providers = ["anthropic"]` and
`[runtime.swarm.roles] worker = "anthropic/claude-haiku-4-5-20251001"`.
Use the native Linux headless project entry with an explicit eligible primary
OpenAI model, selected files and registered local checks. Explicitly provide a
shared token budget; for this route it must exceed 200,000 input tokens plus the
Worker output cap (up to 4,096) and leave room for primary role work. The ordinary
default cannot admit this route. Changing the shared run ceiling never changes
the ordinary primary-only route or grants an individual provider call.

A separate native challenge discloses the exact local credential source and
authenticated fixed model-only GET. It validates the exact pinned model and
limits before any role starts; it does not verify a payer identity or permit
inference. Gateway, endpoint override and fallback are unsupported. Each foreign
Worker generation explicitly sets `service_tier: standard_only` so the provider
cannot choose Priority. Without a confirmed standard-tier usage receipt the
estimated charge remains unknown. Each call requires a new native approval of the complete single Messages
POST, assigned task, selected private files and actual addressed user corrections.
The same approval shows host-generated notices naming the files shared with a
previous worker (never that worker’s free-text handoff), model-authored blocking
findings attributed to a selected task file, and which
of that task's registered checks failed. Inspect the actual displayed prose;
file attribution is not automatic semantic redaction. Only the owners of
localized failures and workers explicitly corrected run again, while all
registered checks and a fresh independent review must still run. A global review without a file or a
failed check with no relevant task evidence stops the secondary worker before
sending another request. No unrelated project prompt, other workers' private
paths, raw verifier output, test inputs, expected answers or full board/review
transcript is sent. The provider's token-count estimate is not a hard bound, so no count
request is made. The shared ledger reserves the full 200,000 input window plus
the explicit output cap before generation; this is worst-case token headroom, not
actual usage or money. Valid provider usage settles the real gross input/cache
buckets and output. Missing, inconsistent or out-of-bound usage leaves the
attempt uncertain and stops the run rather than fabricating a refund. A documented
empty refusal with valid usage settles those tokens but cannot produce an edit;
its monetary charge is unknown, and it is not retried. Prior
accepted primary receipts remain accounted for. This is a Linux native headless
entry; the ordinary interactive TUI does not enroll the foreign account. Local
synthetic tests are not live provider/account/billing validation.

## Secondary London Worker: what is actually enabled

A production headless run **does not** send to Amazon Bedrock. If its Worker
selects `bedrock-eu-west-2/anthropic.claude-sonnet-4-6`, an allow-list entry
and a bearer are not evidence of an already-enabled, inference-only
principal unable to subscribe. In the absence of such a trusted host issuer,
the command stops before reading credential values, contacting either
provider, staging the project, or charging the primary account. An existing
US registration or a same-named general-purpose profile cannot be reused.
There is no flag to override this refusal.

The Linux integration harness exercises the production terminal, roster,
checker, project ledger and publication path with three disjoint **local**
peers. Its secondary recipient is restricted to a Worker; the primary
session, coordinator and fresh reviewer stay on OpenAI. A separate terminal
challenge shows both read-only [availability](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_GetFoundationModelAvailability.html)
and [model-details](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_GetFoundationModel.html)
GETs. No project contents go to these endpoints. A positive result cannot
subscribe or prove an IAM restriction; the run-scoped observation expires.
Each Worker then requires a new challenge disclosing its task and selected
files, separate recipient, exact count and invocation bytes and remaining
shared allowance. The driver's account check does not grant this permission.
No original prompt, whole-board feed or raw reviewer transcript is forwarded
by default. CountTokens wraps the identical immutable native invocation
body; a separate hard maximum output limit, receipt binding and the single
shared ledger still govern generation. Cache reads and writes are additive
to the Anthropic uncached input count, not additive to the final gross count.
Incomplete classification or separately priced writes never become an exact
currency estimate. No live AWS calls, Marketplace operations, real charges,
published pricing claims or user-model benchmarks are part of these tests.

The [AWS model card](https://docs.aws.amazon.com/bedrock/latest/userguide/model-card-anthropic-claude-sonnet-4-6.html)
does not settle this end to end: its regional table lists London in-region
while its programmatic-access table does not give an in-region endpoint.
[Bedrock model access](https://docs.aws.amazon.com/bedrock/latest/userguide/model-access.html)
also documents automatic subscription on first use of some models. No
cross-region, Global, AWS Marketplace, endpoint or credential fallback is
allowed. Actual production use remains unverified and closed.

## Native selected-session approval boundary

The native host now has separate one-use approvals for typed Coordinator,
Worker and Reviewer decisions on the current credential-bound canonical
OpenAI profile. Explicitly select [`gpt-6.2-sol`](https://developers.openai.com/api/docs/models/gpt-6.2-sol)
or [`gpt-6.1-terra`](https://developers.openai.com/api/docs/models/gpt-6.1-terra) per role.
These are provider-managed model IDs, **not immutable dated snapshots**. They
can change behind the same ID. There is no alias expansion or model substitution:
the selected ID is bound to both frames and must match the terminal response.
OpenAI [retired the GPT-5/mini aliases and their 2025-08-07 snapshots](https://developers.openai.com/api/docs/deprecations)
on 2026-12-11. An old saved choice stops before enrollment and must be
explicitly replaced. One selected account shares one count/generation/token ledger.

Both requests use the same model and same serialized text input, including
instructions; the count endpoint is [Responses input tokens](https://developers.openai.com/api/docs/guides/token-counting).
Only default reasoning is enrolled: no per-role reasoning override is sent.
A generation requires one verified input count (at most 272,000) and the full
hard output cap in the shared balance. Output includes any reasoning tokens.
The [Responses request](https://developers.openai.com/api/reference/resources/responses/methods/create)
requires Standard processing (`service_tier: "default"`), no tools, no stored
conversation and [explicit-only caching](https://developers.openai.com/api/docs/guides/prompt-caching)
with **no** cache breakpoints. It never requests paid cache writes, a premium
tier, a larger context or an automatic retry.

A Responses `max_output_tokens` terminal result can include valid usage but no
usable proposal; a completed refusal can do the same. OMS keeps the actual
validated receipt and stops the role, without applying partial text or retrying.
An unknown incomplete reason or malformed result is not treated as success.

[Published Standard short-context text rates](https://developers.openai.com/api/docs/pricing)
(2026-12-26; USD/million input, cached read, 30-minute write, 12-hour write,
output respectively) are 2 / 0.10 / 2.50 / 5 / 10 for Sol and
1 / 0.05 / 1.25 / 2.50 / 5 for Terra. These are reference rates, not an account
tariff, invoice or hard charge guarantee. The ordinary report estimates from
explicit configured tariffs only. A confirmed Standard receipt with zero reads
and zero writes is priced as `(input × input_rate + output × output_rate) / 1,000,000`.
Missing tier or cache fields, or valid but unexpected cache activity, preserves
authenticated token counts but marks the cost unknown. A different explicit
tier on the selected OpenAI or Anthropic model freezes the run: when the bound
receipt is otherwise valid, its actual token counts settle, its price is unknown,
its output is discarded and there is no retry or fallback. A different model,
impossible overlapping buckets or contradictory TTL totals never settle the
attempt. The public generic role request is Worker-only; the two
decision roles require their own typed native request and exact challenge.
The Reviewer also requires a current, nonempty host-issued check receipt.

The offer derives its local account binding from the already selected
immutable client, not a pasted account label, environment discovery or
provider lookup. It checks the actual bound transport's protocol, origin,
profile identity and nonempty credential and never displays or transfers
that credential or its binding hash. This is local identity, not proof of
a remote organization's/project's current billing identity or price.

The approval contains the exact serialized count and generation documents
for a bounded task and explicitly selected files from the current private
worktree revision, plus the shared project-run token/count/generation
allowance, current remaining balance, output cap, and one count/one
generation per consent. The first confirmation fixes one account-bound
ledger attached to the private project owner. No new role consent or
explicit change to the initial caps replenishes it; owner revocation
retires it. Count slots are reserved before a possible HTTP handoff and
are never returned on failure, cancellation or uncertainty (even when
no HTTP request is ultimately observed). Response totals are cumulative
per role, not newly billed usage per fresh approval. The separately
settled attempt receipt contains only the validated actual input/output
counts for that invocation; a prior receipt is never repeated on a
failed retry. A new offer, session/owner/profile change, private revision
change, damaged disk projection, wrong challenge or expiration denies it.
The native terminal view must show all these fields, safely escaped, and
must not be treated as a bearer credential or a persistent permission.
The production-built native single-invocation issuers and executors are
library interfaces. The dedicated headless CLI runs the shared driver only
when each required role and built-in check can be enrolled. The legacy
closed consent preflight still refuses rather than constructing an ordinary
retrying client.
Native consent consumption and cloned-session submission publication share
a short synchronization lock, nested within the existing project-owner
gate. The carrier must re-enter this same native gate together with the
budget gate for every *actual* dispatch; a one-time preflight before a
later async socket write is insufficient. No network, filesystem work or
await may occur under these guards. The older consent-consumption preflight remains closed. The distinct
native single-role executor uses a borrowed non-cloneable dispatch lease.
Each counted/generation handoff now enters the project owner, submission
publication and counted-budget checks in that order. Locked Hyper 1.11.1
`SendRequest::send_request` calls `dispatch.send(req)` synchronously before
returning the future. That queue acceptance is the logical HTTP dispatch
start, not a detached spawn or preflight. A connection established but
revoked before this point sends no HTTP request. Accepted work can still
be in flight; cancellation does not recall bytes already accepted by a
peer. The adapter releases the locks before polling network IO and observes caller,
owner/session revocation and deadline while awaiting that exchange.
The carrier returns inert text (never shell or automatic applied edits)
plus separately confirmed token counts and conservative held-or-spent budget.
A separate typed native Worker contractor connects that settled receipt to
one exact approved task and private revision. It discloses only selected
owned and context files using the freshly approved exact request. It
rejects unstructured or malformed proposals, stale task/context/revision,
unowned edits, missing actual settlement and late session or owner
revocation. A host-issued original-session publication stamp and the
private owner's gate jointly authorize only the final bounded in-memory
revision swap; staging and cleanup never hold those gates. No original
working-copy write or reviewed artifact is granted. Separate typed Coordinator and Reviewer approval/decision contracts
now share the same run ledger. The Coordinator proposes only bounded
tasks on selected paths and the exact requested verification descriptions;
its plan is not permission to execute. The independent Reviewer receives
the untruncated current private patch and host-issued current check
records, with evidence provenance explicit. It only returns independent
analysis, not an accepted review or verified patch. User-selected
correction records require their own exact disclosure and shape checks;
the standalone interface does not establish trusted board provenance.
The project route has narrow JSON and pure-JS checks. A separate [fixed OMS login regression](swarm-private-project-worktree.md#fixed-oms-login-regression-linux) requires its own enrolled local verifier. The checker uses a synthetic login, while ordinary model roles still need a real counted profile. Because the supported isolated worker VM must have no real credentials and only accepts local OMS, there is no supported paid Swarm deployment for that recipe; only the separately authorized [no-provider acceptance](swarm-fixed-login-acceptance.md) can exercise the checker there. Do not change credentials, privileges or transports to work around this boundary. There is no arbitrary Cargo/shell/application checker. A required unsupported checker still blocks verification. The positive end-to-end provider evidence is local test-only, not a live paid run. Actual provider login/billing and model benchmarks are unverified. An ambiguous
failed/cancelled generation cannot become confirmed usage or a refund.

The host now also has a bounded Worker request/reply broker. The scheduler
hands off its actual host-admitted task and owned/context evidence; a
trusted outer frontend alone can prepare the exact native offer and consume
its direct challenge. The private execution-state guard is held only for
synchronous scope revalidation and consent consumption, not during user
input or the HTTP future. Successful consumption yields an owned
invocation, not a mutable project/host borrow. The original Worker role
profile/model must match; the adapter refuses unverified effort or
cross-provider fallback. Previously issued whole-version offers remain
globally exact. A separate typed broker offer explicitly describes the
selected file dependency scope: unrelated private file edits may advance
the revision, but every owned or context file's host-known identity,
version and digest must still match. A settled proposal whose read
dependency changed is refused. The actual one-use settlement is kept
under its originally enrolled run, round, task and assignee until the
coordinator fold, never billed twice or attributed to a replacement.

Local broker fixtures use two independently confirmed counted invocations
and hold one real loopback result while another private version commits.
Disjoint file scopes can both complete; changing the held invocation's
declared context rejects that late proposal while preserving its actual
settled usage. A queued/cancelled native request or mismatched assignment
cannot obtain a dispatch. These are not live provider/account tests.
The same outer-host channel now transports actual scoped Coordinator and
fresh Reviewer requests from the bounded scheduler. The trusted front
end must explicitly confirm each exact role offer. Reviewer disclosure is
an immutable current view of host-issued check records, not an independent
receipt capable of certifying verification. The scheduler's original
review nonce and complete evidence fingerprint must match; the model
cannot create a fresh accepted ticket. A synthetic real private-tree
fixture drives five separately approved local count/generation pairs:
plan, Worker, first check, first independent review, repair, second check,
second independent review. The bounded scheduler reaches its synthetic
Verified outcome, records two actual private patch receipts, and requires
a separate final patch-export confirmation while leaving outside
working-copy edits intact. The fixture's check is explicitly synthetic,
not native OS proof. The shared native headless driver later ran end-to-end
with built-in real JSON/isolated pure-JS checks and a test-only local
provider. General project commands, an integrated interactive board for
those runs and a paid same-task benchmark are still separate gates.

Approval is not dispatch: confirmed handles have a finite deadline and
must cross the actual owned invocation execution boundary before they
can send. Predispatch cancel, expiry, owner revoke or receiver retirement
completes the host reply without requiring the UI to drop an unexecuted
handle. A dropped receiver/worker future revokes its child invocation;
already-started exchanges return their actual settled or conservative
accounting rather than inventing zero spend. The ordinary project
manifest and defensive version swap refuse overlapping ancestor/child
file declarations, including absent future paths.

The production-built connector is fixed to official `api.openai.com:443`,
uses the platform-independent bundled WebPKI trust roots and SNI, HTTP/1
only, and sends the credential only to that authenticated connection.
No URL/endpoint override, delegated ordinary client, proxy, automatic
retry, redirect, connection pool, or alternate host is available.
A local application may call the single-role executor only with a valid
consumed native approval; the full swarm cannot treat this as authorization
for other roles or approved verification commands. The test version uses
a synthetic selected credential and fixture-owned numeric-loopback
listener through the same bounded driver and ledger. These tests establish
the local send/response/cancellation contract, not live provider access,
real prices, account entitlement, paid billing or real benchmark scores.

## Required boundaries for a reviewed remote role adapter

1. A trusted host must bind the direct provider: the current explicitly
   selected configured profile and credential, exact scheme/authority/paths,
   pinned model and audited contract revision. Its credential must remain in
   the trusted client and be handed only to the sealed adapter after explicit
   scoped consent, matching the approved local identity. A provider-confirmed
   organization/project can be displayed where supported; otherwise say that
   the provider-determined billing account and price are unknown and charges
   may apply. OpenAI documents that explicit organization/project headers
   select usage attribution; project administration and Admin credentials
   are not needed for this consent and must not be requested. Do not ask for
   an API key in chat. An arbitrary endpoint override, untyped key, provider
   name or local account hash alone is neither account authorization nor a
   remote billing receipt.
2. The new consent transaction must identify the enrolled destination and
   explicitly selected credential (with any unknown billing details stated),
   what minimal approved text may leave the host, count
   and generation limits, expiry/revocation, and allowed workspace/operation.
   Derive it at the trusted UI/host boundary separately from scratch consent
   and fail closed upon binding or account/settings changes. Count requests
   disclose the same authorized text as generation; their separate allowance
   must be taken before each such disclosure, even if inference quota is
   unaffected. See [OpenAI input-token counting](https://developers.openai.com/api/docs/guides/token-counting).
3. One named adapter must own the connection and execute the exact immutable
   counted/generation request once per ledger permit. Re-audit locked reqwest,
   hyper-util, hyper, h2 and Tower edges (including hidden retries or redirect
   branches), hard-pin HTTPS origin and HTTP/1, disable proxies/redirects,
   retry policy and pooling, and forbid stateful replay, fallback and
   uncontrolled retries. Separate finite connect/header/whole-response
   deadlines and bind cancellation to this exact pending exchange.
4. For the admitted non-streaming contract, bound header/body processing and
   every read before accumulation; enforce media type, allowed transfer
   framing and budget, incomplete EOF, cancellation, one completed document,
   and no generation when count is absent or belongs to another exchange.
   Conversion/reservation must occur before the generation handoff. Match
   reported token usage only to the authenticated exact response on the same
   authority/selected credential/request, consistent with the documented model cap and
   [Responses schema](https://developers.openai.com/api/reference/resources/responses/methods/create).
   IDs remain diagnostics; neither a synthetic local pointer nor a JSON field
   authenticates remote accounting. Missing/ambiguous usage keeps the full
   reservation; contradictory usage freezes further admission.
5. Any later authorized provider verification must be separately scoped to
   benign synthetic input, one pinned verified endpoint/account and an agreed
   spending bound. It needs new review after real route and app integration.
   The offline tests provide no payment, remote-abort or real-model use
   proof and must not be used as benchmark measurements.

Do not request provider/credential input from the user until the trusted host
issuer and account-binding mechanism are ready for review. Until then the
actual app remains default-deny and ordinary client traffic is unchanged.
