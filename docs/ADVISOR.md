# Ordinary-session advisor

In a fullscreen coding session, type `/advisor status`. The feature is available
without setup, but neither starting OMS nor an unregistered test failure sends a request.
The default reviewer uses the active model in a separate, tool-free context.
To select another model without switching the main chat, type
`/advisor model provider/model` using a configured provider's exact ID.

1. Stage a short task with `/advisor task TEXT` (2 KiB). A new task clears the old diff and evidence.
2. Optionally paste a relevant patch hunk with `/advisor diff HUNK` (8 KiB) and selected test evidence with `/advisor evidence TEXT` (2 KiB). No file, transcript or shell output is automatically collected. An oversized field is refused, not truncated.
3. Run `/advisor review`. A different provider/account binding requires a separate, one-use `/advisor share provider/model` after the disclosure. `/advisor deny` sends nothing. Changing the staged content or reviewer invalidates consent.
4. Read the suggested next checks and provider-reported usage. Run those checks yourself: feedback does not change tests or checklist state.

## Optional automatic review after verification failures

For a real project test, stage the packet above, then type e.g. **`/advisor auto cargo test --locked`** (or `go test ./...`, `python3 -m unittest`, or another direct verification program). Arming it runs nothing and sends nothing. At each point where you want to test the current checkout, use **`/advisor check`**, inspect the displayed command, wait for **Ready**, then press **F8**. If the terminal shows “Queued F8 ignored. Retry F8.”, press F8 again; OMS never replays it. Another key cancels. Classic mode cannot display this fullscreen approval and refuses automatic checks up front; manual review and reminders are unchanged. The model and the advisor cannot start these checks. The ordinary local-command policy and middleware still apply. Use at most 32 literal words and 512 bytes, separated by single ASCII spaces. Inside a word, only ASCII letters (A–Z, a–z), digits (0–9), and the characters `-+_./:=@,` are allowed. The first word must name the executable: it cannot start with `-` or contain `=`. Paths with spaces, non-ASCII or other characters (including `%`), shell quotes, expansions, pipelines and redirections are not supported.

The second consecutive, normally recognized nonzero exit of this same program triggers **one** review of your staged task, diff and evidence. OMS never automatically adds argv, paths, exit codes, logs or files to that packet; anything you explicitly stage is included. A cross-provider trigger stops at the ordinary one-use sharing prompt. A zero exit or inconclusive run (missing executable, denied policy, signal, cancellation, or two-minute timeout) clears the streak; changing the packet, reviewer or session disarms it. Use `/advisor unwatch` to disarm explicitly. Nothing retries automatically. To repeat an investigation, deliberately re-arm it.

**Automatic checks are available in ordinary fullscreen on a matching Linux devpts terminal under the current policy (the required sandbox, or Full Access already explicitly selected), or on a matching macOS system PTY with Full Access already explicitly selected.** Windows automatic checks (including Full Access) and restricted macOS automatic checks are not delivered here (Refs #249); manual reviews, sharing and local reminders are unchanged. An unavailable or invalid automatic setup does not clear a staged manual request. OMS never changes permissions or asks you to grant Full Access to get this feature.

If the current restricted sandbox cannot attest this program’s own exit, OMS marks the check inconclusive; it never retries outside that sandbox or changes your session’s permission mode. Manual reviews are still available.

The Windows execution backend accepts only native executables and discards high-bit and interrupted statuses, but this does not prove which physical Console displayed a prompt; the Windows automatic TUI therefore stays off. A platform-reported abnormal exit and every OMS cancellation or timeout are inconclusive, not a failure trigger. Supporting terminals report focus loss while the confirmation is open and OMS dismisses it; this is not proof of physical focus.

The command's own stdout and stderr are discarded; use your normal test terminal or local `!` command to inspect logs. OMS observes that **the selected executable ran and returned that code**, not which or how many assertions it executed. A test runner can exit nonzero because it could not build or access an input; a failure is not proof that an assertion failed. Neither its exit nor an advisor response changes a checklist or certifies the entire project.

For an optional **local reminder**, run `/advisor watch cargo test` (replace the
command with the exact verification command). After two matching nonzero process
statuses, OMS suggests a review once. No call, data transfer or budget charge
occurs until you manually run `/advisor review`. A sandbox launcher can return
an error before the check runs, so OMS never describes those statuses as proof
that the tests ran or failed. Zero, negative statuses, shell codes 126 and above, and missing or interrupted results
reset the streak. Shell calls whose arguments cannot be safely parsed reset the streak too. Unrelated known commands do not advance it. Replacing the packet or
reviewer disarms the reminder; use `/advisor unwatch` to disarm it yourself.

Requests can incur provider charges; at most three review attempts are made per
TUI process. A failed or cancelled call still consumes one attempt. `/advisor off`
cancels local waiting (it cannot recall data already sent) and clears the staged fields, without resetting the cap;
`/advisor on` enables the command again. No active chat model or durable profile
is changed.
