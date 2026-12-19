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
completed conversation: real read-tool output, a successful edit of a temporary
file, and 480 Markdown sections with Chinese, Japanese, inline styles and
fenced diffs. Both the removal and addition in the edit card must reach the
PTY with distinct foreground colors; a Markdown fence alone does not test this.
At 110×36 cells it checks isolated reports, a one-second stream at 120 reports/s,
156 reports in four alternating bursts, and a 35-up/30-down reversal followed
by typing and Ctrl+End. One set of bursts uses identical input counts; this
covers different row distances across the two builds (three vs one row/report).
A separate control starts at the bottom for both, then travels exactly 48 rows
up, 24 down, 36 up and 48 down. It therefore sends 52 vs 156 reports. Distance, ordering and return-to-latest are correctness checks.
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
| Isolated input-to-draw (ms) | 2.30 / 4.69 | 7.36 / 17.23 |
| Sustained input-to-draw (ms) | 2.48 / 3.83 | 3.41 / 11.83 |
| Sustained frame interval (ms) | 8.33 / 9.90 | 8.35 / 17.88 |
| Sustained bytes/frame | 1,946 / 2,054 | 1,964 / 2,054 |
| Four bursts, frames / total bytes | 156 / 305,107 | 7 / 12,210 |
| Four bursts, bytes/frame | 1,931 / 2,054 | 1,602 / 1,985 |
| Equal row distance, frames / total bytes | 52 / 102,686 | 7 / 12,910 |
| Reversal through first typed key (ms) | 146.19 | 13.15 |

The repeatable improvement on this host was queue catch-up, not a reduction
in steady-state bytes per frame. The 17.88 ms p95 above **missed** the 16.7 ms
(60 Hz) reference in that run. Reversing run order gave 17.34 ms before and
9.27 ms after; the equal-distance control still used 52 vs 8 frames and
102,686 vs 15,281 bytes. Do not infer a guaranteed display frame rate.

## Native macOS check (not measured above)

Use identical terminal application, viewport size and font for both builds
and a comparable Claude Code conversation. Record terminal/version, display
refresh rate, hardware and whether each pass used a trackpad or a wheel. Try
tracking one line, then a rapid fling, an immediate reversal, typing during
the gesture, and returning to latest. Distinguish native GUI observations
from this deterministic input/PTY replay: terminal-generated mouse reports
do not measure physical gesture capture, pixel animation or compositor delay.

## Scheduled performance record

`.github/workflows/perf.yml` runs weekly (and on demand) against a release
build and records startup time (`--version`, `--help`, `module list`), peak
RSS per invocation, and the scroll profile above, via
`scripts/perf_bench.py`. The JSON record is uploaded as a workflow artifact
(90 days) and printed to the run summary. Thresholds in the script are
loose ceilings that only warn — compare medians across weekly records to
spot regressions; do not gate PRs on single-run CI timings.

```sh
python3 scripts/perf_bench.py /path/to/oms --out perf.json
python3 scripts/perf_bench.py /path/to/oms --skip-scroll  # no PTY needed
```
