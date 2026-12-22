# Unix installer channel handoff (maintainer contract)

A plain `curl …/install.sh | sh` keeps the historical Stable Latest install
for paths with no channel update state. It does not require Python and still
tries the old `sakana` archive if the current archive is absent (HTTP 404).
A path with any `.oms-updates-v1` entry, even one left by an interrupted
preparation, is not eligible for that fallback: use the installed
`oms update` or make the channel selection explicit. The shell does not
inspect or guess which receipt is active.

To opt in, set `OMS_CHANNEL=stable` or `OMS_CHANNEL=nightly` on the
**shell** side of the pipe. The explicit path needs Python 3 standard library
support (no packages). It reads only the official GitHub Latest metadata or
the numbered release-list endpoint over HTTPS, rejects metadata redirects,
caps metadata at 1 MiB per request and the complete lookup at 15 seconds,
and reads at most 32 Nightly pages. Every release row must have a string
tag and boolean draft/prerelease fields; well-formed but ineligible rows
are ignored. GitHub pagination relations are matched case-insensitively,
without following the returned URLs. Link targets must use URI-reference
characters and complete percent escapes. A partial or malformed listing or
pagination header is an error, not evidence of the latest version. Both the archive and its
`.sha256` are then requested for the same selected canonical tag; the
installer uses the existing SHA-256 verification before extracting the
platform archive. No explicit installation falls back to another tag,
channel, or legacy archive. Do not substitute a network override for the
published command.

Once an archive is verified, the shell stages its regular executable under
a private sibling `.oms-install.<token>/oms`. It runs the following v2
handshake with closed stdin, requiring an exact success response and
rejecting timeout, loss of capability, or a different tag or channel.

```text
<absolute-staged-oms> --oms-installer-protocol-v2
=> OMS-INSTALL 2 v<exact-canonical-tag> <stable|nightly>

<absolute-staged-oms> --oms-commit-install-v2 v<exact-canonical-tag> <stable|nightly>
```

The helper is internal, not a replacement for checksum verification.
The commit command rechecks its compile-time stamp and derives the
destination as `oms` in the parent of its own private staging directory.
It accepts no destination path. It uses the same install transaction as
manual channel updates. For a managed install it requires the current
receipt in the selected config, refuses a downgrade, and treats a replay
of the exact bound tag and channel as success without changing the
installed binary or receipt. Explicit enrollment of a genuinely untracked
installation can use a newly verified release without executing its old
binary. If the old release does not speak v2 or the managed receipt is
ambiguous, the installer refuses without falling back. The older stable-only
v1 helper remains internal and is not used by the root shell installer.

The transaction protects the effective selection and binary under its
cooperating writers; it is not crash-durable across storage loss. Legacy
installers and independent changes to a directory are not participants in
that lock. Do not run concurrent legacy installs into the same directory.
