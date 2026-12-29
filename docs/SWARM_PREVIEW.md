# Swarm preview JSON

The structured `oms swarm --json` stream is a preview. Assignments and
roster rows may omit provider, model, and effort fields when no model was
selected. Use `execution_kind` to tell these states apart:

- `local_checks`: the verifier runs local checks, not a model.
- `unresolved`: the role could not be resolved before startup; no model was
  selected and the role did not run.

Ordinary model-backed rows retain their existing fields and omit the marker.
Consumers that previously required model fields on every row need to accept
the new no-model variants.

## Comparing one agent and a swarm

Each benchmark case defines a bounded set of seed files and one independent
acceptance check. Both private workspaces are created and populated from the
same bytes before either runner starts. Neither the baseline's success flag nor
the swarm's own review is enough to pass: the same benchmark-owned check must
also accept the result. If the check cannot run, there is no comparison result.
Elapsed time includes that check in both arms. Each strategy's `*_pass_rates`
separates `independent_acceptance` (the shared benchmark criterion),
`strategy_reported` (the strategy's own success verdict), and `both_passed`
(the same case satisfying both). All use the number of cases, so an accepted
result is counted in `independent_acceptance` even if the runner reported a
failure. Previous preview JSON used the ambiguous singular `*_pass_rate` for
what is now `both_passed`.

Reports label metrics as `runner_reported`. A scripted runner can test the
harness, but its tokens, cost and pass rates are not evidence about live
models. This preview does not authorize a provider run or produce a verified
provider billing receipt. An empty benchmark suite does not have a pass rate.

## Interpreting worker updates

A queued task keeps its pending or reopened status while its worker waits for
capacity or an overlapping-file lease. It goes running only after admission.
All checks in the current plan format are required. If a backend skips one or
the environment blocks it, the verifier stays `blocked` instead of `done`, the
original check result is preserved and no reviewer is invoked. Skips caused by
cancellation or exhausted budget keep their distinct run outcomes.
A `task_completed` board entry means the worker returned, not that a file was
changed or the result passed independent verification. The backend has no
host-applied patch receipt; it does not emit `patch_applied` for that reason.
