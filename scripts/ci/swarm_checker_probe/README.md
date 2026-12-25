# #199: branch-only fixed checker experiment

This branch tests a **fixed, built-in synthetic comparison**, not a shell or a runner for user commands. It makes no change to OMS or to its ordinary sandbox, and it does not issue an OMS authority or receipt. No provider, real repository inputs, credentials or external service are used by the checker. Anonymous Git fetch by the CI setup only retrieves the exact public commit.

## Run

Push a reviewed commit to the temporary `validation/199-linux-checker` branch. The dedicated five-minute, tokenless workflow runs on a hosted Ubuntu runner with its ordinary account. It does not run on main, PRs, or release tags. It runs no downloaded build actions and has no write permissions.

For a local equivalent with the system C compiler, static libc, binutils and Python on native Linux/x86-64:

```sh
d=$(mktemp -d)
cc -std=c11 -O2 -Wall -Wextra -Werror -static -no-pie scripts/ci/swarm_checker_probe/probe.c -o "$d/checker"
env -i PATH=/usr/bin:/bin HOME="$d" TMPDIR="$d" LC_ALL=C python3 -I scripts/ci/swarm_checker_probe/verify.py "$d/checker"
```

Pass **only the reviewed fixture binary you just built**. A build digest identifies those bytes for this run; it is not a trust policy or an authentication mechanism for arbitrary executables. The trusted host toolchain, test program's C bootstrap, and hosted runner are in scope as trusted components. The child reads the synthetic input only after the bootstrap installs both restrictions. The harness leaves its small synthetic directory for the ephemeral runner to dispose of; it never recursively removes an unknown directory.

## What the job measures

* The source and fixed static executable are copied to write/grow/shrink-sealed memory files. The exact image runs by descriptor in a fresh address space with an empty environment. The trusted bootstrap closes all descriptors above 1, requires an unprivileged identity with no process capabilities, and installs no-new-privileges. No host-wide sandbox weakening or privilege request is made.
* The current fixture runner must actually enforce an empty Landlock v3 filesystem ruleset: a readable, withheld synthetic marker becomes inaccessible. A native x86-64 seccomp allowlist then permits only reading fd 0, writing fd 1, and exiting. Opening paths, creating child processes and creating sockets are not allowed in the checker body. Internet- and Unix-socket creation are both tested without connecting anywhere. This is not a claim that an outside-sandbox compiler, Python host, or bootstrap is confined by the checker body policy.
* The result channel contains precisely one preallocated eight-byte record; kernel seals prevent growing or shrinking it. There are no writable directory trees or result-file entries. This bounds the retained output, not the cumulative number of writes. The host validates the entire record after reaping the exact checker process.
* A change to the original synthetic disk file after approval does not change the sealed input or get overwritten. Correct input produces the expected record and exit zero. Different input must produce the specified nonzero exit and no success record.
* The trusted bootstrap never spawns descendants; the constrained body cannot create any. After an actual ready record, the host tests both explicit cancellation and a deadline, signals using the exact pidfd, and waits for the child to be reaped. A ready record or a cancelled check is not a success. This is **not** a test of killing arbitrary process trees, plugin code, or third-party tools that spawn children.
* The final line binds synthetic input, static image, exact result bytes and actual joined exit to this run. It is experiment evidence, **not a production receipt**. No OMS path consumes it. Missing ABI, denied sealed execution, unexpected access, a missing signal/exit, or any failed assertion fails the job; there is no weaker fallback.

A green job only establishes this fixed-checker experiment on that runner. General command registration, dependency selection, arbitrary output files, cross-platform support, authenticated role consent, production writeback, and real model benchmarking are not validated by it.
