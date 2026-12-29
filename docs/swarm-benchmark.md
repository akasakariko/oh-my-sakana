# Compare one counted Worker with a Swarm

This opt-in Linux CLI experiment runs exactly two small, public synthetic pure
JavaScript repairs: sum even integers including negatives, and select the first
non-null array element without dropping falsy values. It does **not** visit a
real repository, call a shell, use a live chat, apply changes, or export a patch.
It is an informative paired sample, not a general ranking of models.

Each case has an immutable starting file and the same native isolated check and
hidden-from-the-model expected JSON values for both strategies. The one-agent
baseline is a single counted OMS project Worker, **not** unrestricted `oms exec`.
The other arm is the production private-project Swarm with its planner, workers,
checks and fresh review, up to two workers and two rounds. Four different
private trees and independent actor runs isolate the arms. Order is
counterbalanced (single/swarm, then swarm/single). The selected existing
OpenAI account and model are retained for all four. Only default reasoning
effort is supported: a non-empty `--effort` or `SAKANA_REASONING_EFFORT`
blocks startup rather than silently substituting the default. Each role send and local
check needs a separate foreground terminal approval. No fallback or automatic
HTTP retry is part of this experiment.

## Cost controls

Use only after confirming actual billing terms for the selected account, model,
count endpoint, tier and region. Do **not** supply guessed prices. Normal
`[runtime.swarm.pricing]` entries, if present, are estimates, not a hard bound.
Account plans, taxes, minimums, count fees or surcharges can differ. If an
all-in upper tariff cannot be verified, do not authorize a real run. This tool
is not an account-wide hard spending limit or a prediction of your invoice.

- `--budget`: **whole trial** maximum generation tokens, input + output.
- `--max-usd-micros`: whole trial upper amount, integer millionths of a US dollar.
- `--tariff-micros-per-million`: verified conservative maximum for a million of
  **any** billable generation tokens, including output, cache and all applicable surcharges.
- `--pair-fee-micros`: verified worst **additional** charge for one count plus
  one generation. This must cover the entire separate input-count request,
  including variable token fees even if its input exceeds the arm budget
  and generation is refused, as well as minimum/rounding fees. Supply zero
  only when all these extra charges are known to be zero. If you cannot
  establish the maximum for a single count, do not run the experiment.

The controller reserves fees for up to 66 pairs (one per baseline; at most 32
per normal Swarm), floors the remaining token capacity, and gives every arm
one quarter. Funding cannot move between arms. If the limits cannot cover
at least 17 tokens per arm after fees (68 total: each arm must cover the
minimum 16 output tokens plus at least one input token), no request is sent,
not even an input count. **17 only makes a request theoretically possible**;
the actual prompts, outputs and multiple Swarm steps typically need far more.
Unsupported models/routes also cause no request. Within each arm, the production route counts each exact input, caps
the output, and records its actual usage receipt. A held or missing receipt is
never zero cost and ends the trial. A larger experiment requires new approval.

Run from a foreground Linux terminal with a configured, explicitly selected
native OpenAI API profile and redirect stdout to a file. These are placeholders,
not a price quote or preselected budget:

```sh
oms --model openai/YOUR_ENROLLED_MODEL --json swarm --benchmark \
  --budget YOUR_WHOLE_TRIAL_TOKEN_LIMIT \
  --max-usd-micros YOUR_WHOLE_TRIAL_USD_MICROS \
  --tariff-micros-per-million VERIFIED_ALL_IN_TOKEN_RATE \
  --pair-fee-micros VERIFIED_FIXED_PAIR_FEE > comparison.jsonl
```

Review the initial suite disclosure, then each exact leg. Rejecting, cancelling,
or encountering a missing credential, unconfirmed receipt, lost output or
unmeasured required check stops the comparison. No further case is started.
The last `fixed_regression_comparison` record reports independent pass rates
only when that strategy's cases were measured, per-arm confirmed usage,
unconfirmed reservations, configured **generation-token-only** estimates when known, and elapsed wall
time **including time waiting for approvals**. Receipts are not invoices.
The Linux CI witness uses eight synthetic model outputs and real local checks;
its tokens and pass rates are not a result from a paid model.
