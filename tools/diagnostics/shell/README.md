# Shell diagnostics

The fixed peer is [Shuck 0.2.13](https://github.com/ewhauser/shuck/releases/tag/v0.2.13)
at `/opt/oms/diagnostics/shuck/0.2.13/shuck`. Use the native executable from a
verified official release or package build, not a shell or a Node launcher.
The administrator controls installation; the program and ancestors must be
root-owned. The SHA-256 for the Linux x86-64 musl archive is
`455a4b5868702f6c416b7b1f3da6526e03b67f2d2b03a8ed275639d9763712ad`.
The release lists a macOS ARM64 binary; an Intel macOS build must be separately
built and validated before claiming support for that host.

`shuck --isolated server` starts in an empty virtual workspace. The
initialization options enable parser errors; they explicitly disable source
linting, lint rule selection and workspace diagnostics. Shuck reports parser
columns in Unicode scalar units, so OMS explicitly negotiates UTF-32 on this
lane and converts both ends of reports to UTF-16 before correlating. The script
is not executed. Run `python3 tools/diagnostics/test_crps_protocol.py shell
/absolute/path/to/shuck` to check actual versioned reports.
