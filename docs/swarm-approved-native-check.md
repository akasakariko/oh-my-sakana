# Offline native checks for a selected project revision

Use this when an actual installed native program can test your edit with a finite
set of independently specified examples. It is not a shell, a dependency installer,
or a claim that the project's entire suite ran. Ordinary OMS sessions do not use
it. The existing project permission mode, selected files, account/role approvals,
budget, cancellation and separate patch-export approval still apply.

Both the native `/swarm` command and `oms swarm` accept
`--project-file FILE --check-native FILE JSON_SPEC`. Start with **one** native
recipe per run. For example, to check a project's `rules.awk` using the system
`/usr/bin/mawk`, the recipe shape is:

```json
{
  "program":{"path":"/usr/bin/mawk","sha256":"REPLACE_WITH_VERIFIED_DIGEST"},
  "argv":["-f","/work/rules.awk"],
  "cwd":"/work",
  "inputs":["rules.awk"],
  "runtime":[
    {"path":"/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2","mount":"/lib64/ld-linux-x86-64.so.2","sha256":"REPLACE_WITH_VERIFIED_DIGEST"},
    {"path":"/usr/lib/x86_64-linux-gnu/libm.so.6","mount":"/lib/x86_64-linux-gnu/libm.so.6","sha256":"REPLACE_WITH_VERIFIED_DIGEST"},
    {"path":"/usr/lib/x86_64-linux-gnu/libc.so.6","mount":"/lib/x86_64-linux-gnu/libc.so.6","sha256":"REPLACE_WITH_VERIFIED_DIGEST"}
  ],
  "cases":[
    {"stdin":"4\n-3\n6\n","expected_stdout":"10\n"},
    {"stdin":"-1\n0\n","expected_stdout":"0\n"}
  ],
  "timeout_ms":5000
}
```

These are example paths for Debian x86-64; the registered files must match
**your** known, trusted installation. Inspect the ELF's program headers and
NEEDED entries (e.g. `readelf -l -d`), use paths to real files rather than
symlinks, and obtain each complete lowercase SHA-256 from those exact files.
A hash pins bytes you chose; it does not make an unknown downloaded program
trustworthy. Do not include secrets in a spec or treat a suggested program or
digest from a model as enrollment. Replace the placeholders before using the
JSON as one CLI argument. For a versioned library whose ABI name is a symlink,
register the real file and mount it under its own ELF `DT_SONAME` in the same
architecture directory (e.g. `libjq.so.1.0.4` as `libjq.so.1`).
CLI arguments may be visible to local process viewers
or saved by your shell. Use the trusted in-app guide for sensitive local details;
never paste credentials into a registration. Nothing is silently acquired or discovered.

- System `mawk` and `jq` support precisely `-f /work/<primary>`. For another
  trusted ELF driver, enroll its real file under your own private
  `~/.local/lib/oms/approved-checkers/` (directory mode 0700) and specify its
  absolute host path and digest. It appears as `/check/<name>`. Extra private
  ELF helpers must be independently listed there with their own digest and
  exact `/check/<name>` mount. No implicit shell, PATH search or user scripts
  are registered as executables. The primary input must be an explicit argv
  element. The fixed system runtime accepts explicit, pinned ELF libraries;
  scripts, symlinks, missing loaders, undeclared dependencies, privileged or
  mutable-by-others images and oversized closures cannot authorize a pass.
  A helper at `/check/` cannot satisfy a shared-library dependency. Only the
  qualified default x86-64 library roots count, with one image per library
  name; custom RPATH/RUNPATH and NODEFLIB images are not supported. Static
  preflight does not predict every dynamic resource an application may use.
- Declare every verifier input separately with `--project-file`. The check
  accepts only **existing non-executable text files**, without deletion or
  mode-change authorization. It receives just their listed frozen bytes, not the
  live checkout or the coordinator's entire view. A complete native build
  needing generated files, additional binaries or a larger toolchain is not
  covered merely because one selected text-file check passes.
- The terminal shows the complete registration and its digest. After private project approval, OMS checks the expressly registered installed
  ELF bytes, hashes and loader dependencies before any provider role request. It
  checks them again on launch. Choosing a recipe is not a launch. Each run or repair needs an additional one-use local
  approval bound to its private revision and input identities. Tests get case
  stdin, not expected output. The trusted host compares exact stdout, including
  newlines; a zero exit alone or a printed assertion of success is not enough.
  A clean exit with mismatched stdout is a failed case. A nonzero exit,
  infrastructure failure, timeout, resource denial or cancellation is blocked,
  not treated as a returning application assertion or a passing receipt. The provider receives a bounded status, not private command
  arguments, oracle values, stdout or stderr.
- Only supported **ordinary, unprivileged Linux x86-64** hosts can run the
  backend. It requires working user/PID/IPC/mount namespaces, the installed
  system bubblewrap, syscall filtering and pidfds. There is no root service,
  Docker, unrestricted execution, host IPC, original checkout mount, provider
  credential or external network fallback. A fresh PID namespace is joined
  before each result; disposable private write areas are separate from
  read-only inputs. The bounded writable slots are `/out/result`, `/tmp/scratch`
  and `/home/state`; commands that require arbitrary writable filenames are not
  covered. The trusted namespace init lowers and verifies its own hard
  process/thread limit before it admits any project program; it does not lower
  the OMS session or desktop limit. Linux UID accounting, tighter inherited
  limits and host pressure can still leave fewer slots. This is not a reserved
  per-job resource allocation. Registration alone is not proof
  the host or a particular command can run successfully.

A pass covers only the registered cases on that exact revision. In particular
it does not establish a Rust build, two-terminal OAuth/login persistence or
macOS/Windows behavior. The separate fixed-login acceptance route has its own
requirements; it is not silently substituted by these offline cases.
