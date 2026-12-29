# Voice dictation for the fullscreen composer

**Design for [#305](https://github.com/akasakariko/oh-my-sakana/issues/305), not a shipped command.** OMS has no built-in microphone capture or transcription on Linux, macOS, or Windows in the baseline (`c89544c`). Keep typing, or use an independently configured OS input method; OMS cannot tell whether that input method sends audio elsewhere.

## Interaction

1. In an idle fullscreen session, choose **Dictate into draft** from a proposed composer action that does not replace the draft. An exact `/voice` as the only composer content would open the same setup, not start recording, send a message, or run a configured command. Preserve that trigger verbatim while the modal is open; cancellation or failure leaves it unchanged. On success, replace the whole trigger with the dictated text in one undoable edit (Undo restores `/voice`), not an insertion after the command. Do not claim a global shortcut: [Ctrl+T already toggles the checklist](../cli/src/tui/app/modal.rs). Leave the user's separate stashed draft alone.
2. Show the capture device and the selected mode **before** opening a microphone. Require an explicit **Start recording** each time. If a device, permission, or selected backend is missing, return to the same draft; never try a different device or online service silently.
3. Display **Starting** while opening the device, then a persistent **Recording · elapsed time · Stop / Cancel** indicator while capture is live, including in a narrow terminal. **Stop** closes the mic before transcription; **Cancel** closes it and discards the recording. Limit duration and bytes; reaching a limit stops capture, never triggers upload. Losing the session or indicator must stop capture.
4. Local mode processes the bounded recording offline. Remote mode instead presents a second choice after Stop: **Send this recording** or **Discard** (default). Identify provider, exact endpoint/model, captured duration, estimated price and data policy. No streaming, automatic retry, fallback or workspace-provided destination. A cancellation after sending stops local work and ignores any result; it cannot recall uploaded audio or guarantee no charge.
5. Insert a nonempty result as a single undoable text edit at the original cursor (or replace the original selection). Do not synthesize keystrokes, press Enter, run slash/shell commands, send a chat turn or save a voice transcript separately. For example, dictating “東京” into `a|b` yields `a東京|b`; Undo restores `a|b`. Do not add spaces by guessing the language. The user can edit and then explicitly send the text as a prompt. Treat a dictated leading slash or exclamation mark as literal text, not permission to execute it.

## Transcription choices

| Candidate (neither integrated) | What leaves the computer? | Cost and prerequisites |
| --- | --- | --- |
| Offline, e.g. [whisper.cpp](https://github.com/ggml-org/whisper.cpp) | No audio upload in the proposed offline path. Model acquisition is separate and user-initiated. | No per-minute API fee; needs a compatible, installed model, disk, RAM and local compute. No automatic model or binary download. |
| Remote example: [OpenAI file transcription](https://developers.openai.com/api/docs/guides/speech-to-text) | Only the confirmed recording goes to `https://api.openai.com/v1/audio/transcriptions`; no surrounding draft, filenames from the workspace or session history. | The [gpt-transcribe model page](https://developers.openai.com/api/docs/models/gpt-transcribe) listed US$0.0045/minute on 2026-12-29 (10 min ≈ US$0.045). Illustrative, not a fixed OMS rate; recheck at implementation. Requires a separately selected billing account/credential, not the current chat subscription. |

Local first: use bounded memory, with no recording files, clipboard writes, transcript history, analytics, raw errors or request-body logs. Release recording and response buffers on success, cancel and error. If a candidate backend requires a file, do not enable it until the lifetime and cleanup are specified and tested. In remote mode, OMS cannot control the recipient’s retention; the [OpenAI endpoint-specific data controls](https://developers.openai.com/api/docs/guides/your-data) distinguish abuse-monitoring and application-state retention. Show the current policy at confirmation, not a blanket promise about every provider. A later user-submitted prompt follows normal OMS conversation handling.

## Where implementation belongs

Start in the fullscreen CLI, not the agent or plugin protocol. [Slash dispatch](../cli/src/tui/app/slash.rs) owns built-ins; [key routing](../cli/src/tui/app/keys.rs) normally clears a submitted slash draft. Intercept the voice action before that destructive path. A proposed modal owns the uncommitted capture and keeps the underlying [composer](../cli/src/tui/app/composer.rs) intact, including attachments, selection and undo. Route Stop/Cancel only while it owns input; do not let the same key event submit the prompt. Reject late callbacks after cancel, session change or a changed draft. Do not admit voice inside local-result, confirmation or other modal flows.

The [upstream prototype](https://github.com/SakanaAI/SakanaCode/pull/123) is a reference, not an OMS compatibility claim. Its Ctrl+T conflicts here. Its configurable shell commands cannot by themselves guarantee that a “local” transcriber stays offline; do not adopt them or echo helper stderr. Use narrow capture/transcriber interfaces first. Defer any backend, new dependency or permission request to a separate decision.

## Evidence needed before enabling any platform

| Platform | OMS status | Additional native gate |
| --- | --- | --- |
| macOS | Not supported yet | Verify terminal-host microphone consent, denial/revocation and actual device release on stop, cancel and exit. |
| Windows | Not supported yet | Verify desktop microphone privacy settings, missing/disconnected input, cleanup and controls in the native fullscreen terminal. |
| Linux | Not supported yet | Verify a declared capture backend with device loss and without an audio service; an SSH/headless session must not imply access to the client's microphone. |

First run the real fullscreen entry point with synthetic samples, an injected recorder and a mock transcriber, without credentials, hardware or network. Assert:

- Opening setup, denied permission, no device, failure, empty output, cancellation and a stale completion preserve the exact draft, cursor, selection, attachments, undo history and stash. No routed chat requests. Before explicit upload confirmation, assert zero remote audio calls; cancellation or failure after confirmed sending must not make an additional call and must ignore any late result.
- Live recording remains visibly distinct from stopped/transcribing; cancellation works before capture, during capture and during transcription. Ctrl+T still toggles the checklist outside the modal; Enter cannot leak through it.
- In remote mode, the mock sees zero calls until **Send this recording**, exactly one after confirmation, and none on discard. Check late completion, timeout and ambiguity without replaying the upload.
- Successful multilingual/multiline insertion edits once, does not dispatch command-like text, and waits for the user's explicit submission. Cover both activation paths: `/voice|` + `hello` becomes `hello|`, not `/voicehello|`, and explicit submission routes it as a regular prompt. Cancel and Undo each restore `/voice` exactly; neither dispatches it. Local capture does not persist audio, transcripts or credential-bearing diagnostics.

These are acceptance tests to write, not passing test results. A mock can prove interaction and routing, not real device permissions, offline inference, microphone release or provider billing. Keep each platform unsupported until its native gate has separate evidence.
