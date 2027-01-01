# Ruby diagnostics companion

OMS can use a native, syntax-only stdio peer backed by the upstream
[Prism 1.4.0 parser](https://rubygems.org/gems/prism/versions/1.4.0).
This checks UTF-8 editor text against that parser's Ruby grammar. It is not
Ruby LSP, a type checker or an interpreter. It never loads Ruby, Bundler,
gems, project config or the edited program. Source and URI are protocol data;
the peer does not open the URI. It emits only exact-version errors. Incomplete
parser output, invalid ranges, non-UTF-8 encodings and oversized results fail
the diagnostic request instead of reporting “no errors.”

**Manual developer/package build**, outside any OMS editing session:

1. Obtain the [official source gem](https://rubygems.org/downloads/prism-1.4.0.gem).
   Its SHA-256 is `dc0e3e00e93160213dc2a65519d9002a4a1e7b962db57d444cf1a71565bb703e`.
2. With Go 1.22+, a C99 compiler, `ar` and Python 3, run
   `python3 tools/diagnostics/ruby/build.py /path/to/prism-1.4.0.gem /tmp/oms-ruby-prism`.
   Use `--go /absolute/path/to/go` when needed. The script checks the gem
   digest, uses only vetted C/header members, links Prism into the binary and
   disables Go dependency downloads. It does not install software.
3. Run `python3 tools/diagnostics/test_crps_protocol.py ruby /tmp/oms-ruby-prism`
   for a real good/error/fix check. Then run the OMS native integration test.
4. To make it discoverable, a system administrator can place the executable
   at `/opt/oms/diagnostics/ruby-prism/1.4.0/oms-ruby-prism` on a supported
   OS. It and its ancestors must be root-owned and not group/other-writable;
   do not use a project checkout or a PATH wrapper. The TUI shows guidance,
   not an automatic installer.

Distributed peer builds must include Prism's MIT license from the pinned gem.
