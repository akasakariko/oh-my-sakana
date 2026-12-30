# macOS sealed diagnostic executables

Two distinct production paths use the same narrow post-loader confinement:

* C and C++ use the fixed administrator-managed OMS helper
  `/opt/oms/libexec/diagnostics/1/oms-sealed-lsp`. It applies the strict
  Seatbelt profile before mapping the individually validated Apple-installed
  libclang image. The CIndex companion reports correlated, full-document,
  standalone compiler diagnostics using only admitted editor overlays and
  installed compiler/SDK headers. It is **not** clangd or a project build.
* A supported non-C pack contains exactly one fixed executable named
  `oms-sealed-peer` under that pack's trusted pinned installed location.
  Its compiler code is part of the same normally signed executable image.
  It is not an ad-hoc custom dylib, and no compiler code is invoked until
  the fixed C entry has successfully sealed and issued the readiness receipt.

`build.py --arch arm64|x86_64 --out <fresh-directory>` emits just the built-in
helper. `--peer-lane <fixed-lane> --archive <verified-static-archive>` instead
emits just `oms-sealed-peer` (0555). The packaging stage, not the running
language server, verifies compiler source/archive provenance. Its sole static
ABI is `int oms_diagnostic_lsp_v1(void)`, with no caller-provided arguments,
environment or runtime library selection. The actual compiler archive must
not contain a retained pre-main initializer. Code can be mapped by the normal
system loader but must remain dormant until the fixed C main has sealed.

The builder and OMS host audit the exact Mach-O image: only fixed Apple
system dependencies, ordinary executable entry, a code signature, no runtime
paths/environment commands, no nonempty initializer/terminator/TLS init or
Objective-C load sections, and no unexpected load commands. An unsupported
image is unavailable, never launched through a permissive fallback. A live
owned child must also pass the hardened runtime/library validation status
check (CS_REQUIRE_LV and CS_RUNTIME), exact FD fence, strict file and execution
negative controls and own-task Mach capability audit. Native CI must validate
these properties on the actual target, not assume an Apple-signed libclang
result proves arbitrary static compiler packages.

The bootstrap receives only a typed host-manufactured policy and fixed
installed resource arguments, an empty environment, neutral cwd, stdin and
stdout pipes, stderr to null, and a temporary control FD 3. It does not read
stdin before sealing. On genuine readiness it writes exactly `OMSSEAL1` to
FD 3, closes it, and checks that only descriptors 0–2 remain. OMS waits for
the exact receipt, EOF, the child still being alive under its owning guard,
hardened runtime status and resource/admission revalidation before supplying
any LSP bytes. Failure removes the owned group before reaping.

The existing direct macOS descriptor and installed clangd checks are not
made green by this code. Their required replacement, if any, must be decided
only after independent review and actual equivalent native product evidence.

The portable `test_cindex_peer.py` uses real installed Linux libclang in a
test-only direct protocol harness; it deliberately does not claim OS sandbox,
macOS, code-signature or full-project checking.
