# Inspect the draft usage report offline

**OMS does not collect or send these reports.** To see what the proposed fields
look like before deciding whether they would be appropriate to share, run:

```sh
oms telemetry preview
oms telemetry preview | oms telemetry validate
```

`preview` prints the **same fictional JSON** on every machine. Its Linux label,
version and counts are fixtures, not observations about your installation.
`validate` checks one JSON object that you pipe in. For example, save the
preview, change a bucket, and validate the edited example locally:

```sh
oms telemetry preview > example.json
oms telemetry validate < example.json
```

Do not feed this command logs or personal data. It checks a shape, not the
origin or anonymity of your input. It does not redact or convert other formats.
Success prints `{"valid":true,"schema_version":1}`; malformed standard input
exits nonzero with a generic reason, without printing input bytes, field names
or values. Use a pipe or shell redirection: the validator does not accept a
filename or JSON as a positional argument, and reports that mistake without
echoing the argument. Invalid options also receive a generic message once
the parser has identified `telemetry validate`. Other commands and errors
before the subcommand is identified still use normal CLI diagnostics.
Don't put report contents on the command line: your shell or operating system
can record arguments. Only your shell opens the example file above; OMS reads
standard input.

## Draft v1: exact fields

One UTF-8 JSON object, at most 4,096 bytes including whitespace. All fields
are required exactly once. Extra fields, trailing documents and free-form
labels are rejected. Integers are JSON numbers without a fractional part or
exponent.

| Field | Allowed value and meaning |
|---|---|
| `schema_version` | Integer `1`. |
| `synthetic` | Boolean `true`; this format is for examples only. |
| `oms_version` | Three integers, major/minor/patch, each 0–65,535. No tag suffix, build or commit identifier. |
| `platform` | Exactly `linux`, `macos`, `windows` or `other`. |
| `install_method` | Exactly `release`, `source` or `unknown`. |
| `goal_uses`, `plan_uses`, `code_mode_uses` | Three separate 0–255 integer counts for the named features. |
| `timeouts` | 0–255 timeout events. No free-text error or crash report. |
| `turns_by_tokens` | Four integer counts of turns: reported total tokens below 1,000; 1,000–9,999; at least 10,000; unavailable. |
| `turns_by_latency_ms` | Four integer counts of turns: duration below 1,000 ms; 1,000–9,999 ms; at least 10,000 ms; unavailable. |

Each histogram describes the same fictional set of **0–255 turns**: each
count fits 0–255, and the two sums must match. Positional arrays are allowed
only for the version tuple and the two fixed-size histograms.

## What this does not enable

There is no observer, reporting endpoint, exporter, background task, startup
prompt, preference, or environment variable that turns reporting on in this
change. Running either command is **not** consent to future collection.
Prompts, code, paths, repositories, IDs, accounts, endpoints, provider/model
names, tool arguments, raw errors, timestamps and per-turn records have no
field in this format. Real usage collection, consent controls (including a
disable override) and any decision on sending are separate work.

Neither command reads your sessions, configuration, or existing traces.
[`OMS_LOCAL_TRACE`](USER_GUIDE.md#local-turn-tracing-opt-in) remains a
separate, local-only diagnostic; enabling it does not populate this preview.
