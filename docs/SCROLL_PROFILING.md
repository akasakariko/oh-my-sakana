# Measuring inline transcript rendering and native scrollback

Build the CLI normally, then run this script with the built binary.
It uses Python's standard library, a local fixture provider and a disposable
PTY; no provider account, network endpoint outside loopback or personal session
is needed.

```sh
python3 cli/tests/scroll_profile.py /path/to/oms
```

Use the same build profile, host and load when comparing builds. The script
seeds and then resumes a completed conversation: real read-tool output, a
successful edit of a temporary file, and 480 Markdown sections with Chinese,
Japanese, inline styles and fenced diffs. Both the removal and addition in the
edit card must reach the PTY with full-width RGB background colors; a Markdown
fence alone does not test this.

At 110×36 cells, the script verifies and records:

- **Native scrollback mode**: interactive chat startup, typing, and resize
  reflow never emit alternate-screen (`CSI ?1049h`) or mouse-capture
  (`CSI ?1000h` / `?1002h` / `?1003h` / `?1006h`) escapes, so the terminal
  handles trackpad/wheel scrolling and text selection natively.
- **Resume flush**: time and bytes to flush the resumed 480-section transcript
  into native scrollback and paint the live tail.
- **Isolated typing**: 30 single-keystroke updates to the live composer tail
  (median / p95 latency and bytes per frame), confirming the differential tail
  renderer does not re-emit scrollback.
- **Resize**: narrow to 96 and then 56 columns, and widen again. The live composer is
  repainted at its new width. A terminal-history model fed the actual PTY
  bytes retains the marker printed before OMS and the first of 480 sections;
  neither screen/history erasure nor a second transcript delivery is allowed.
  Previously committed rows keep the terminal emulator's own reflow policy.
  A second regression types a 320-character unsent draft, shrinks from 110
  to 32 columns and removes it with Backspace. Both rewrapping and truncating
  models must keep native history and show no surviving copy of the draft.
  The PTY also checks the actual terminal caret after `Test入力` and after
  moving left by one wide CJK character. It does not exercise a desktop IME.
  Long drafts can reserve a few leading blank rows so the renderer can keep
  the hardware caret at the insertion point while preserving prior history.
  In windows narrower than 32 columns or too short to fit the reserve, an
  emulator that rewraps the old draft can still leave a fragment above the
  safe repaint boundary. OMS never guesses how many extra rows to erase.
  If a terminal write fails before any bytes are accepted, cleanup uses the
  previous known position. If a prefix was accepted or the final flush failed,
  OMS cannot know which text reached the screen and does not replay that batch
  during shutdown. The durable session remains available via `oms resume`.
- **`Ctrl+O` round-trip**: opening the tool viewer borrows the alternate screen
  (still with no mouse capture), and `Esc` returns cleanly to the main screen
  and repaints the live tail.

Timings are *not* pass/fail thresholds on shared CI.

## What the numbers mean

- `resume_to_ready_ms` / `resume_bytes`: wall time from spawning `oms resume`
  until the synchronized update containing `END-OF-SCROLL-FIXTURE`, and total
  PTY bytes emitted during replay.
- `typing_input_to_draw_ms` / `typing_bytes_per_frame`: median / p95 time from
  writing one byte to receiving the synchronized update echoing the updated
  draft, and bytes per synchronized frame.
- `resize_reflow_ms` / `resize_reflow_bytes`: wall time from `TIOCSWINSZ`
  (including the 120 ms resize debounce) until the live draft is repainted on
  narrowing, and total bytes written for that repaint.
- `ctrl_o_roundtrip_ms`: wall time from `Ctrl+O` through `Esc` returning to the
  main-screen composer tail.

## Native macOS check

Because OMS runs on the main screen without mouse capture, scrolling smoothness
comes directly from your terminal emulator's native scrollback compositor. To
spot-check on macOS, resume a long conversation in your terminal (e.g. Warp,
Ghostty, Kitty, iTerm2, Terminal.app) and verify slow trackpad drags, rapid
flings, immediate direction reversals, typing into the prompt, and native text
selection. The PTY does not measure physical trackpad frame intervals: use
the same Mac, terminal, display, transcript and gesture in OMS and AGY and
compare median and p95 visible frame intervals before claiming parity. While
a response streams without a safe paragraph boundary (e.g. a single long
code fence), only the last 12 live text rows are shown until it finalizes.

## Scheduled performance record

`.github/workflows/perf.yml` runs weekly (and on demand) against a release
build and records startup time (`--version`, `--help`, `module list`), peak
RSS per invocation, and the inline render/reflow profile above, via
`scripts/perf_bench.py`. The JSON record is uploaded as a workflow artifact
(90 days) and printed to the run summary. Thresholds in the script are
loose ceilings that only warn — compare medians across weekly records to
spot regressions; do not gate PRs on single-run CI timings.

```sh
python3 scripts/perf_bench.py /path/to/oms --out perf.json
python3 scripts/perf_bench.py /path/to/oms --skip-scroll  # no PTY needed
```
