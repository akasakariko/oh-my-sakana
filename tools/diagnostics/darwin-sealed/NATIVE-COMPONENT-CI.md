# Temporary native OMS component evidence

The one-shot branch builds the actual OMS core and narrowly projected Darwin
diagnostic code, not a replica of its launcher. It leaves release, deployment
and PR workflows unchanged. The job executes only on creation of its named
branch in the owner repository on a disposable hosted Apple Silicon runner.

The CIndex helper and tiny static handshake program use the ordinary
single-executable Mach-O builder, a local hardened **ad hoc executable**
signature, no signing identity, no entitlements, and no custom dynamic
library. The product loader must independently establish the live hardened
and library-validation flags and Apple's signer for the installed libclang.
This is not evidence of a Developer ID-signed release or notarization.

The installer is CI-only. It refuses an existing /opt/oms, creates new,
root-owned directories, uses stock mktemp for exclusive file creation, passes
only data from held descriptors to dd, and verifies size, ownership,
permissions, ACLs, xattrs and bytes before and after no-clobber publication.
It never runs a script, built helper, compiler or project as root.

Read the seven product rows separately. The two first-look checks use actual
500 ms default registries in separate processes, not a flushed OS disk cache.
The SDK contract checks the exact explicit no-network Apple Security flags.
The regular and statically linked challenges use the production posix_spawn
entry, exact READY/EOF, live descriptor fence, own-task checks and manifest
revalidation before any test input. The tiny challenge is **not a language
server**. The C and C++ rows use Apple's actual CIndex and exercise nested
Unicode editor headers, standard-library headers, compiler-backed full token spans reconverted by OMS
to UTF-16, a true zero-width insertion, and a file/range-specific denial.
Each change returns to clean in the same live process.
A separate historical direct stock clangd row is not a fallback or CIndex
pass. Raw OS logs, compiler text and paths are not exported. Each row checks
that its exact named test actually executed and passed; zero, ignored or a
different passing test never count.

No result here establishes end-to-end OMS edits for all 16 languages,
Windows or Linux acceptance, or a release. Those remain independent gates.

## Why this additional native check is necessary

The previous normal hosted run (52864734786, attempt 2) built and verified
both images and compiled the actual locked OMS core. Only three of seven
product rows passed: first-look C, first-look C++ and the Apple Security SDK
contract. Both same-image capability challenges failed in the own-task check,
both actual CIndex tests failed manifest revalidation, and the separate direct
legacy test failed without a classified reason. None of those failures is
interpreted as successful isolation or compiler acceptance.

This attempt retains the same checks, read-only workflow permissions, source-free
bootstrap, receipt, time limits, and stock hosted staging, without credentials. It reports a
bounded first-rejection category from existing checks and legacy stages, never
a raw Mach status, port name/address, raw manifest path, raw diagnostic frame,
or arbitrary child output. It does not accept an unknown, denied, or
unavailable proof. A failure remains a failure. The C/C++ tests also include
the reviewed admitted-header macro/semantic and installed readable-header
semantic conflict regressions, not a new access grant.
