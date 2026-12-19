# Contributing to Oh My Sakana (OMS)

[English](CONTRIBUTING.md) | [日本語](CONTRIBUTING_JA.md)

We welcome [issues](https://github.com/akasakariko/oh-my-sakana/issues) and
pull requests for OMS, but we make no commitment to review,
respond to, or merge any contribution. We only process what aligns with our
current priorities, and we may merge a PR directly, close it without review,
or adapt it in an internal change. Please do not include secrets or private
data in an issue or PR.

Before starting work, open an issue and wait for a maintainer to confirm it is
in scope.

## Issues and triage

Bug reports and feature requests use the issue forms in this repository. New
issues and external pull requests are labeled `needs-triage` and reviewed by
the maintainer on triage duty on a best-effort basis.

If we need more information, a maintainer adds the `needs-info` label. An issue
that waits on a reply for 7 days is closed automatically, and you can reopen it
at any time. Do not include secrets or private data, and do not report security
vulnerabilities in an issue (see [Support](SUPPORT.md#security-vulnerabilities)).

## Where to implement a change

Built-in OMS features can change `core/` and `cli/`. Keep agent behavior
independent of the frontend in `core/`. Put commands, terminal rendering,
and interactions in `cli/`. Fix bugs and improve performance in the layer
that owns the behavior.

For optional extensions, prefer a standalone plugin when the plugin API
provides the capabilities you need.

## Pull requests

- Link the confirmed issue.
- Keep changes focused and explain how you tested them.
- Add third-party code or assets only if their licenses permit use and
  redistribution with OMS. Identify each component's source, version,
  license, and required notices in the PR.
- Sign off every non-merge commit (`git commit -s`).

## License and DCO

By submitting your own work, you agree that it is licensed under the
[Apache License, Version 2.0](LICENSE) (third-party components retain their own
licenses) and certify the statements in the
[Developer Certificate of Origin, version 1.1](https://developercertificate.org/)
by adding a `Signed-off-by: Your Name <you@example.com>` trailer matching the
commit author to every non-merge commit. The sign-off does not transfer copyright.
If your employer may own the work, confirm that you are authorized to submit
it before opening a PR.

## Security

Do not report vulnerabilities in public issues or PRs. See [OMS support](SUPPORT.md#security-vulnerabilities) for guidance on reports affecting upstream Sakana Code.
