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

For an optional automatic review, stage the packet first, then explicitly run
`/advisor watch cargo test` (replace the command with the exact shell command).
After two consecutive nonzero observed process statuses for that command, OMS
sends the staged packet **once** to the selected same-provider reviewer. An observed
zero resets the failure count. This observes the monitored process, which can be
a sandbox launcher; it is not independent proof of which test failed. No log,
command text, or unrelated output is added to the packet. Changes to the packet
or binding disarm it. Use `/advisor unwatch` to disarm it manually.

Requests can incur provider charges; at most three review attempts are made per
TUI process. A failed or cancelled call still consumes one attempt. `/advisor off`
cancels local waiting and clears the staged fields, without resetting the cap;
`/advisor on` enables the command again. No active chat model or durable profile
is changed.
