# Ordinary-session advisor

In a fullscreen coding session, type `/advisor status`. The feature is available
without setup, but neither starting OMS nor a test failure alone sends a request.
The default reviewer uses the active model in a separate, tool-free context.
To select another model without switching the main chat, type
`/advisor model provider/model` using a configured provider's exact ID.

1. Stage a short task with `/advisor task TEXT` (2 KiB). A new task clears the old diff and evidence.
2. Optionally paste a relevant patch hunk with `/advisor diff HUNK` (8 KiB) and selected test evidence with `/advisor evidence TEXT` (2 KiB). No file, transcript or shell output is automatically collected. An oversized field is refused, not truncated.
3. Run `/advisor review`. A different provider/account binding requires a separate, one-use `/advisor share provider/model` after the disclosure. `/advisor deny` sends nothing. Changing the staged content or reviewer invalidates consent.
4. Read the suggested next checks and provider-reported usage. Run those checks yourself: feedback does not change tests or checklist state.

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
