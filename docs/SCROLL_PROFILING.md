# Measuring transcript scrolling

Build the CLI normally, then run this script with the built binary.
It uses Python's standard library, a local fixture provider and a disposable
PTY; no provider account, network endpoint outside loopback or personal session
is needed.

```sh
python3 cli/tests/scroll_profile.py /path/to/old/oms --step 3
python3 cli/tests/scroll_profile.py /path/to/new/oms
```

Use the same build profile, host and load. The script seeds and then resumes a
completed conversation: real read-tool output and 480 Markdown sections with
Chinese, Japanese, inline styles and fenced diffs. At 110×36 cells it checks
isolated wheel reports, a one-second 120 reports/s stream, 156 reports in four
alternating bursts, a 35-up/30-down reversal immediately followed by a key, and
Ctrl+End. Distance, ordering and return-to-latest are correctness checks.
Timings are *not* pass/fail thresholds on shared CI.

## What the numbers mean

- Input-to-draw ends at the PTY reader receiving the synchronized update that
  acknowledges the new scroll offset. The paced stream does not wait for draws.
- A frame interval is the time between receiving consecutive synchronized
  updates. The OS may deliver several updates together. These are not GUI
  presentation times. Bytes include the synchronized update and cursor/SGR
  sequences. Bytes per frame and total bytes across a gesture answer different
  questions; a less chatty renderer need not make an individual frame smaller.
- Stop/reversal latency includes the queued wheel input ahead of the key;
  no new input is sent after it. Idle paints that produce no bytes are invisible.

## One illustrative before/after run (Linux PTY)

Matched unoptimized CLI builds with cached, optimized dependencies, based on
`b00283bc` with and without the wheel-input change, using the same transcript.
The transcript row renderer is unchanged. Values shown as **median / p95**;
the short burst's total is not a per-frame percentile.

| Measurement | Before | After |
| --- | ---: | ---: |
| Rows per isolated wheel report | 3 | 1 |
| Isolated input-to-draw (ms) | 2.01 / 5.41 | 2.02 / 4.12 |
| Sustained input-to-draw (ms) | 2.15 / 3.20 | 2.25 / 6.00 |
| Sustained frame interval (ms) | 8.32 / 8.96 | 8.33 / 9.98 |
| Sustained bytes/frame | 1,946 / 2,054 | 1,946 / 2,054 |
| Four bursts, frames / total bytes | 156 / 305,097 | 7 / 13,268 |
| Four bursts, bytes/frame | 1,946 / 2,054 | 1,929 / 2,054 |
| Reversal through first typed key (ms) | 132.28 | 11.07 |

The repeatable improvement on this host was queue catch-up, not a reduction
in steady-state bytes per frame. The 16.7 ms (60 Hz) target is a reference
for the sustained test, not evidence of a particular display frame rate.

## Native macOS check (not measured above)

Use identical terminal application, viewport size and font for both builds
and a comparable Claude Code conversation. Record terminal/version, display
refresh rate, hardware and whether each pass used a trackpad or a wheel. Try
tracking one line, then a rapid fling, an immediate reversal, typing during
the gesture, and returning to latest. Distinguish native GUI observations
from this deterministic input/PTY replay: terminal-generated mouse reports
do not measure physical gesture capture, pixel animation or compositor delay.
