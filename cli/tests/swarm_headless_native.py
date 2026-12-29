"""Linux native headless approval regressions. No actual provider requests.

Pass the real CLI binary and the exact same checkout's Core unit-test executable.
Only the latter has the sealed IPv4-loopback role fixture. Release binary tests deny socket/connect in
the child at the OS boundary, use an inert API key, and never confirm a
provider role. Neither executable can disclose actual user files/accounts.
"""
import ctypes
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time

PAGE = re.compile(rb"Enter for next page; any text cancels\.")
CODE = re.compile(rb"Type (\d+) then Enter to approve this exact request")
ACTION = re.compile(rb"Enter for next page; any text cancels\.|Type (\d+) then Enter to approve this exact request")

def deny_socket_egress():
    """Unprivileged test-only hard denial before release CLI executes."""
    lib = ctypes.CDLL("libseccomp.so.2")
    lib.seccomp_init.argtypes = [ctypes.c_uint32]
    lib.seccomp_init.restype = ctypes.c_void_p
    lib.seccomp_syscall_resolve_name.argtypes = [ctypes.c_char_p]
    lib.seccomp_syscall_resolve_name.restype = ctypes.c_int
    lib.seccomp_rule_add.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int, ctypes.c_uint]
    lib.seccomp_rule_add.restype = ctypes.c_int
    lib.seccomp_load.argtypes = [ctypes.c_void_p]
    lib.seccomp_load.restype = ctypes.c_int
    lib.seccomp_release.argtypes = [ctypes.c_void_p]
    ctx = lib.seccomp_init(0x7fff0000)  # permit all except dedicated egress syscall rules
    assert ctx, "cannot allocate test seccomp filter"
    try:
        for syscall in (b"socket", b"connect"):
            num = lib.seccomp_syscall_resolve_name(syscall)
            assert num >= 0
            assert lib.seccomp_rule_add(ctx, 0x00050000 | errno.EPERM, num, 0) == 0
        assert lib.seccomp_load(ctx) == 0, "cannot prove release test egress denied"
    finally:
        lib.seccomp_release(ctx)

class TerminalChild:
    def __init__(self, argv, env, stdin=None, deny=False, stdout_tty=False, size=(12, 100), stdin_fd=None):
        out_read, out_write = os.pipe()
        err_read, err_write = os.pipe()
        if stdin is not None:
            in_read, in_write = os.pipe()
            os.write(in_write, stdin)
            os.close(in_write)
        pid, master = pty.fork()
        if pid == 0:
            try:
                os.close(out_read)
                os.close(err_read)
                fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", *size, 0, 0))
                if not stdout_tty:
                    os.dup2(out_write, 1)
                os.dup2(err_write, 2)
                os.close(out_write)
                os.close(err_write)
                if stdin is not None:
                    os.dup2(in_read, 0)
                    os.close(in_read)
                elif stdin_fd is not None:
                    os.dup2(stdin_fd, 0)
                if deny:
                    deny_socket_egress()
                os.execve(argv[0], argv, env)
            except BaseException as error:
                print(f"fixture child failed: {error}", file=sys.stderr, flush=True)
                os._exit(95)
        os.close(out_write)
        os.close(err_write)
        if stdin is not None:
            os.close(in_read)
        self.pid, self.master, self.stdout, self.stderr = pid, master, out_read, err_read
        self.fds = {master: bytearray(), out_read: bytearray(), err_read: bytearray()}
        self.open = set(self.fds)
        self.status = None
        self.offset = 0
    @property
    def tty(self):
        return bytes(self.fds[self.master])
    @property
    def out(self):
        return bytes(self.fds[self.stdout])
    @property
    def err(self):
        return bytes(self.fds[self.stderr])
    def pump(self, timeout=0.05):
        if self.open:
            for fd in select.select(list(self.open), [], [], timeout)[0]:
                try:
                    data = os.read(fd, 65536)
                except OSError as error:
                    if error.errno != errno.EIO or fd != self.master:
                        raise
                    # All three ordinary streams may be redirected. Linux
                    # briefly reports EIO between their old slave descriptors
                    # closing and the live child reopening its controlling
                    # /dev/tty. Only treat this as EOF after the child exits.
                    if self.status is None:
                        time.sleep(0.005)
                        continue
                    data = b""
                if data:
                    self.fds[fd].extend(data)
                else:
                    self.open.remove(fd)
        if self.status is None:
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.status = os.waitstatus_to_exitcode(status)
    def expect(self, pattern, stream="tty", offset=0, timeout=10):
        expires = time.monotonic() + timeout
        while time.monotonic() < expires:
            result = pattern.search(getattr(self, stream), offset)
            if result:
                return result
            self.pump()
            if self.status is not None and not self.open:
                break
        raise AssertionError((pattern.pattern, self.status, self.tty[-3000:], self.out[-3000:], self.err[-3000:]))
    def send(self, text):
        os.write(self.master, text)
    def resize(self):
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", 14, 110, 0, 0))
    def action(self):
        result = self.expect(ACTION, offset=self.offset)
        self.offset = result.end()
        return result.group(1)
    def finish(self, timeout=12):
        expires = time.monotonic() + timeout
        while time.monotonic() < expires and (self.status is None or self.open):
            self.pump()
        assert self.status is not None, ("child did not join", self.tty[-3000:], self.err[-3000:])
        return self.status
    def close(self):
        if self.status is None:
            try:
                os.kill(self.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.waitpid(self.pid, 0)
        for fd in self.fds:
            os.close(fd)

def fixture_tests(test_binary):
    modes = ("accept", "reject", "typeahead", "expire", "stdin", "revoke", "resize", "handoff_resize")
    for mode in modes:
        env = {"PATH":os.defpath,"TERM":"xterm-256color","CI":"1","OMS199_TTY_FIXTURE_MODE":mode}
        child = TerminalChild([test_binary, "--exact", "swarm::native_headless::trusted_tty::tests::headless_tty_fixture_child", "--nocapture"],
                              env, stdin=b"864209\n" if mode == "stdin" else None)
        try:
            if mode in ("accept", "handoff_resize"):
                while True:
                    code = child.action()
                    if code is None:
                        child.send(b"\n")
                    else:
                        child.send(code + b"\n")
                        break
                if mode == "handoff_resize":
                    child.expect(re.compile(rb"TTY_FIXTURE_CONFIRMED_PENDING"), stream="out")
                    child.resize()
            elif mode in ("reject", "typeahead", "resize"):
                assert child.action() is None, mode
                if mode == "resize":
                    child.resize()
                else:
                    child.send(b"no\n" if mode == "reject" else b"\n864209\n")
            assert child.finish() == 0, (mode, child.tty, child.out, child.err)
            assert f"TTY_FIXTURE {mode} sent={str(mode == 'accept').lower()}".encode() in child.out, child.out
            print(f"native tty with real inert loopback fixture: {mode} passed")
        finally:
            child.close()

def offset_test(test_binary):
    with tempfile.TemporaryFile("w+b", buffering=0) as f:
        f.write(b"INERT_NOT_TASK_PREFIX ordinary task suffix")
        f.seek(len(b"INERT_NOT_TASK_PREFIX "))
        result = subprocess.run([test_binary, "--exact",
            "swarm::native_headless::tests::headless_prompt_offset_fixture_child", "--nocapture"],
            stdin=f, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env={"PATH":os.defpath,"CI":"1","OMS199_PROMPT_OFFSET_FIXTURE":"1"}, timeout=10)
        assert result.returncode == 0 and b"PROMPT_OFFSET_OK" in result.stdout, result
        assert f.tell() == len(b"INERT_NOT_TASK_PREFIX ordinary task suffix"), f.tell()
    print("headless stdin preserves inherited nonzero file offset: passed")

def interrupt_tests(binary):
    """The real entry point: no prompt completes, so no account or role is opened."""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        project, config, scratch = (root / name for name in ("project", "config", "temp"))
        for directory in (project, config, scratch):
            directory.mkdir()
        source = project / "input.json"
        source.write_bytes(b"{}\n")
        env = {"HOME":tmp, "SAKANA_HOME":str(config), "TMPDIR":str(scratch),
               "PATH":os.defpath, "TERM":"xterm", "CI":"1"}
        argv = [binary, "-C", str(project), "--deny-network", "--no-web-search", "--json",
                "swarm", "--project-file", source.name, "--check-json", source.name]
        for twice in (False, True):
            input_fd, writer = os.pipe()  # keep stdin open and empty
            try:
                child = TerminalChild(argv, env, stdin_fd=input_fd)
                try:
                    attrs = termios.tcgetattr(child.master)
                    # Fill the actual inherited stdout pipe. Do not drain it until
                    # the first cancellation is known to have left task admission.
                    child.open.remove(child.stdout)
                    fill_fd = os.open(f"/proc/self/fd/{child.stdout}", os.O_WRONLY | os.O_NONBLOCK)
                    try:
                        fill = b"x" * fcntl.fcntl(fill_fd, fcntl.F_GETPIPE_SZ)
                        assert os.write(fill_fd, fill) == len(fill)
                    finally:
                        os.close(fill_fd)
                    input_pipe = os.readlink(f"/proc/self/fd/{input_fd}")
                    proc = Path(f"/proc/{child.pid}")
                    def await_prompt_reader(present):
                        deadline = time.monotonic() + 4
                        while True:
                            readers = []
                            # pty.fork() returns before exec: an inherited test
                            # pipe in that brief interval is not the OMS reader.
                            try:
                                if (proc / "exe").samefile(binary):
                                    for fd in (proc / "fd").iterdir():
                                        if fd.name != "0":
                                            try:
                                                readers.append(os.readlink(fd))
                                            except FileNotFoundError:
                                                pass  # a transient descriptor closed
                                    if (input_pipe in readers) == present:
                                        return
                            except FileNotFoundError:
                                pass  # child exited; pump collects status and stderr
                            assert child.status is None and time.monotonic() < deadline, (
                                "prompt reader did not change", present, child.status, child.err)
                            child.pump(0.01)
                    await_prompt_reader(True)
                    os.kill(child.pid, signal.SIGINT)
                    await_prompt_reader(False)  # proves signal #1 was processed, not coalesced
                    if twice:
                        child.send(attrs[6][termios.VINTR])  # Ctrl-C on the controlling terminal
                        # With no reader space, the old one-shot listener could
                        # exit only at the five-second output deadline.
                        assert child.finish(timeout=2.5) == 130
                    child.open.add(child.stdout)
                    assert child.finish(timeout=4) == 130
                    assert child.out.startswith(fill)
                    report = child.out[len(fill):]
                    if twice:
                        assert not report, report
                    else:
                        assert json.loads(report) == {"type":"turn.failed", "error":{
                            "message":"cancelled before task admission"}}, report
                    assert termios.tcgetattr(child.master) == attrs
                    assert list(project.iterdir()) == [source] and source.read_bytes() == b"{}\n"
                    assert not list(config.iterdir()) and not list(scratch.iterdir())
                finally:
                    child.close()
            finally:
                os.close(input_fd)
                os.close(writer)
    print("release swarm SIGINT: graceful report and second interrupt on a full pipe passed")

def watch_inert_vault(path):
    """Watch only a new synthetic file; prove the monitor sees a real open."""
    libc = ctypes.CDLL(None, use_errno=True)
    libc.inotify_init1.argtypes = [ctypes.c_int]
    libc.inotify_add_watch.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_uint32]
    fd = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
    assert fd >= 0
    try:
        # IN_ACCESS | IN_OPEN (not stat/symlink metadata).
        assert libc.inotify_add_watch(fd, os.fsencode(path), 0x1 | 0x20) >= 0
        path.read_bytes()  # positive control on the inert fixture only
        assert os.read(fd, 65536), "watch failed to detect its positive control"
        return fd
    except BaseException:
        os.close(fd)
        raise

def drain_inert_access(fd):
    try:
        return os.read(fd, 65536)
    except BlockingIOError:
        return b""

def assert_inert_vault_access(fd, expected=False):
    try:
        events = drain_inert_access(fd)
        if expected:
            assert events, "expected the selected synthetic shared vault read"
        else:
            assert not events, "unselected inert credential vault was opened/accessed"
    finally:
        os.close(fd)

def route_metadata_tests(binary):
    """Counted profile identity must not hydrate ordinary Azure/NVIDIA routes."""
    modes = {
        "explicit_primary": b"user rejected",
        "saved_primary": b"user rejected",
        "ambiguous": b"multiple provider profiles",
        "london_unregistered": b"no trusted separately registered London inference-only account",
        "london_collision": b"ordinary profile already uses the detached London recipient ID",
        "implicit_azure": b"no enrolled counted provider route",
        "implicit_nvidia": b"no enrolled counted provider route",
        "implicit_unknown": b"selected provider profile is unavailable",
    }
    for mode, expected in modes.items():
        with tempfile.TemporaryDirectory() as home:
            top = Path(home)
            project, config, scratch = top/"project", top/".sakana", top/"temp"
            for directory in (project, config, scratch):
                directory.mkdir()
            source = project/"a.js"
            source.write_text("raw => raw\n")
            before = source.read_bytes()
            routes = config/"provider-routes"
            routes.mkdir()
            # Ordinary, syntactically valid route caches. No credential is
            # present in these files. The counted route must not read either
            # unselected endpoint/model record, even to reject a profile.
            records = {
                "azure-openai": ["https://fixture.openai.azure.com/openai/v1", "fixture-deployment"],
                "nvidia-nim": ["https://fixture.invalid/v1", "fixture/model"],
            }
            watches = []
            child = None
            try:
                for provider, row in records.items():
                    route = routes/(provider+".json")
                    route.write_text(json.dumps(row))
                    watches.append((provider, watch_inert_vault(route)))
                env = {"HOME":home,"SAKANA_HOME":str(config),"PATH":os.defpath,
                       "TMPDIR":str(scratch),"TEMP":str(scratch),"TMP":str(scratch),
                       "TERM":"xterm-256color","CI":"1","OPENAI_API_KEY":"inert-oms199-route-watch"}
                model = "gpt-6.2-sol"
                if mode.startswith("implicit_"):
                    env["SAKANA_PROVIDER"] = {
                        "implicit_azure":"azure-openai",
                        "implicit_nvidia":"nvidia-nim",
                        "implicit_unknown":"not-a-provider",
                    }[mode]
                else:
                    profiles = [{"builtin":"openai"},{"builtin":"azure-openai"},{"builtin":"nvidia-nim"}]
                    if mode == "london_collision":
                        profiles.append({"id":"bedrock-eu-west-2","base_url":"https://fixture.invalid","reasoning_efforts":[]})
                    (config/"providers.json").write_text(json.dumps({"providers":profiles}))
                    if mode == "saved_primary":
                        (config/"state.json").write_text(json.dumps({"provider":"builtin/openai","model":model,"active":True}))
                    elif mode == "explicit_primary" or mode.startswith("london_"):
                        model = "openai/"+model
                    if mode.startswith("london_"):
                        (config/"config.toml").write_text(
                            "[runtime.swarm]\nallowed_providers=['bedrock-eu-west-2']\n"
                            "[runtime.swarm.roles]\nworker='bedrock-eu-west-2/anthropic.claude-sonnet-4-6'\n")
                argv = [binary,"-C",str(project),"--deny-network","--no-web-search","--model",model,
                        "--json","swarm","--project-file","a.js","--check-js","a.js",
                        '[{"input":1,"expected":1}]',"--budget","100","inspect"]
                child = TerminalChild(argv, env, deny=True)
                if mode in ("explicit_primary","saved_primary"):
                    child.action()
                    child.send(b"no\n")
                assert child.finish(timeout=25) != 0, (mode, child.out, child.err)
                assert expected in child.out, (mode, child.out, child.err, child.tty)
                if mode not in ("explicit_primary","saved_primary"):
                    assert b"approval" not in child.tty and b"finished" not in child.out, mode
                opened = [provider for provider, fd in watches if drain_inert_access(fd)]
                assert not opened, (mode, "ordinary route metadata opened/accessed", opened)
                assert source.read_bytes() == before and list(project.iterdir()) == [source], mode
                assert not (config/"cli-log.txt").exists() and not list(scratch.glob("oms-swarm-tree-*")), mode
                print(f"release counted identity without ordinary route reads: {mode} passed")
            finally:
                if child is not None:
                    child.close()
                for _, fd in watches:
                    os.close(fd)

def release_tests(binary):
    overlapping = ("nested_profile", "nested_home", "aliased_profile", "aliased_profile_file", "nested_temp")
    invalid_persistent = {
        "malformed_saved_role": b"saved swarm configuration",
        "malformed_saved_preset": b"saved swarm configuration",
        "non_table_runtime": b"saved swarm configuration",
        "positional_roles": b"saved swarm configuration",
        "top_level_unknown_policy": b"saved swarm configuration",
        "misspelled_saved_role": b"saved swarm configuration",
        "misspelled_saved_effort": b"saved account/model preference",
        "misspelled_preset_field": b"saved swarm configuration",
        "misspelled_pricing_field": b"saved swarm configuration",
        "negative_saved_price": b"saved swarm configuration",
        "nonfinite_saved_price": b"saved swarm configuration",
        "malformed_saved_account": b"saved account/model preference",
        "positional_saved_account": b"saved account/model preference",
        "unreadable_saved_account": b"saved account/model preference",
        "corrupt_saved_profiles": b"saved provider profiles",
        "duplicate_builtin_identity": b"saved provider profiles",
        "duplicate_provider_id": b"saved provider profiles",
        "duplicate_credential_binding": b"saved provider profiles",
        "unknown_mini_alias": b"retired OpenAI model: explicitly select",
        "retired_primary_snapshot": b"retired OpenAI model: explicitly select",
        "retired_saved_worker": b"retired OpenAI model: explicitly select",
        "london_missing_registration": b"no trusted separately registered London inference-only account",
        "london_generic_profile_collision": b"ordinary profile already uses the detached London recipient ID",
        "london_missing_allowlist": b"not explicitly allowed in local swarm settings",
        "london_wrong_region": b"unsupported model/profile selection",
        "london_nonworker": b"unsupported model/profile selection",
        "known_saved_effort": b"enrolled exact model and default effort",
        "ambiguous_absent_account": b"multiple provider profiles",
        "ambiguous_inactive_account": b"multiple provider profiles",
    }
    allowed_stored = ("stored_selected", "explicit_missing_state", "active_saved_account", "single_missing_state", "valid_owned_tables", "split_cli_selection", "split_saved_selection")
    stored = (*allowed_stored, "stored_missing_selected", "invalid_model", "invalid_effort",
              "invalid_role", "invalid_budget", *invalid_persistent)
    profiles = ("cross_profile_saved", "explicit_profile_override", *stored)
    for mode in ("no_tty", "stdout_tty", "no_credential", "reject_project", "reject_role", *overlapping, *profiles):
        with tempfile.TemporaryDirectory() as home:
            top = Path(home)
            project, config, scratch = top/"project", top/"config", top/"temp"
            for directory in (project, config, scratch):
                directory.mkdir()
            source = project/"a.js"
            source.write_text("raw => raw\n")
            before = source.read_bytes()
            # Explicit synthetic environment, no inherited credential,
            # provider routing override or host project context.
            env = {"HOME":home,"SAKANA_HOME":str(config),"PATH":os.defpath,
                   "TMPDIR":str(scratch),"TEMP":str(scratch),"TMP":str(scratch),
                   "TERM":"xterm-256color","CI":"1","SAKANA_PROVIDER":"openai"}
            if mode != "no_credential":
                env["OPENAI_API_KEY"] = "inert-oms199-headless-test-not-a-real-key"
            if mode == "nested_profile":
                profile = project/"profile"
                profile.mkdir()
                (profile/"cli-log.txt").write_text("original inert bytes\n")
                env["SAKANA_HOME"] = str(profile)
            elif mode == "nested_home":
                (project/".sakana").mkdir()
                (project/".sakana"/"cli-log.txt").write_text("original inert bytes\n")
                env["HOME"] = str(project)
                del env["SAKANA_HOME"]
            elif mode == "aliased_profile":
                alias = top/"alias-config"
                alias.symlink_to(project, target_is_directory=True)
                env["SAKANA_HOME"] = str(alias)
            elif mode == "aliased_profile_file":
                (config/"providers.json").symlink_to(source)
            elif mode == "nested_temp":
                temporary = project/"temp"
                temporary.mkdir()
                env.update(TMPDIR=str(temporary), TEMP=str(temporary), TMP=str(temporary))
            vault_watch = None
            if mode in profiles:
                # A default local profile makes accidental ordinary registry
                # activation able to open the file fallback. All values are
                # synthetic. The environment-key cases must never open it;
                # stored-key cases permit only the exact selected slot.
                config = top/".sakana"
                config.mkdir()
                env["SAKANA_HOME"] = str(config)
                (config/"providers.json").write_text(json.dumps({"providers":[
                    {"builtin":"openai"}, {"id":"other", "base_url":"https://other.invalid/v1",
                    "reasoning_efforts":[], "env_keys":{"api_key":"INERT_OTHER_API_KEY"}}]}))
                saved = {"model":"other-model","provider":"other","active":True}
                if mode in stored:
                    saved = {"model":"gpt-6.2-sol","provider":"builtin/openai","active":True}
                    del env["OPENAI_API_KEY"]
                state = config/"state.json"
                if mode in ("malformed_saved_account", "positional_saved_account", "unreadable_saved_account",
                            "ambiguous_absent_account", "ambiguous_inactive_account", "explicit_missing_state",
                            "active_saved_account", "single_missing_state"):
                    del env["SAKANA_PROVIDER"]
                if mode == "malformed_saved_account":
                    saved = {"provider":"other", "active":"PRIVATE-TEST-SENTINEL"}
                elif mode == "misspelled_saved_effort":
                    saved["reasoning_effort"] = "PRIVATE-TEST-SENTINEL"
                elif mode == "known_saved_effort":
                    saved["reasoningEffort"] = "high"
                elif mode == "positional_saved_account":
                    saved = []
                elif mode == "ambiguous_inactive_account":
                    saved = {"model":"other-model","provider":"other","active":False}
                if mode == "unreadable_saved_account":
                    state.mkdir()  # reliably unreadable as a regular file, even for root
                elif mode not in ("ambiguous_absent_account", "explicit_missing_state", "single_missing_state"):
                    state.write_text(json.dumps(saved))
                if mode == "single_missing_state":
                    (config/"providers.json").write_text('{"providers":[{"builtin":"openai"}]}')
                elif mode == "corrupt_saved_profiles":
                    (config/"providers.json").write_text('{"providers":[{"builtin":"PRIVATE-TEST-SENTINEL"}]}')
                elif mode == "duplicate_builtin_identity":
                    (config/"providers.json").write_text('{"providers":[{"builtin":"PRIVATE-TEST-SENTINEL","builtin":"openai"}]}')
                elif mode == "duplicate_provider_id":
                    (config/"providers.json").write_text('{"providers":[{"builtin":"openai"},{"id":"PRIVATE-TEST-SENTINEL","id":"other","base_url":"https://inert.invalid","reasoning_efforts":[]}]}')
                elif mode == "duplicate_credential_binding":
                    (config/"providers.json").write_text('{"providers":[{"builtin":"openai"},{"id":"other","base_url":"https://inert.invalid","reasoning_efforts":[],"env_keys":{"api_key":"PRIVATE-TEST-SENTINEL","api_key":"INERT_OTHER"}}]}')
                elif mode.startswith("london_"):
                    allowed = "" if mode == "london_missing_allowlist" else "allowed_providers=['bedrock-eu-west-2']"
                    role = "coordinator" if mode == "london_nonworker" else "worker"
                    recipient = "bedrock-us-east-1" if mode == "london_wrong_region" else "bedrock-eu-west-2"
                    (config/"config.toml").write_text(f"[runtime.swarm]\n{allowed}\n[runtime.swarm.roles]\n{role}='{recipient}/anthropic.claude-sonnet-4-6'\n")
                    # Neither a broad environment key, a local name, nor
                    # even the exact base model can establish IAM authority.
                    env["AWS_BEARER_TOKEN_BEDROCK"]="INERT-UNREGISTERED-AWS"
                    if mode == "london_generic_profile_collision":
                        (config/"providers.json").write_text(json.dumps({"providers":[{"builtin":"openai"},
                            {"id":"bedrock-eu-west-2","base_url":"https://inert.invalid","reasoning_efforts":[]}]}))
                elif mode == "retired_saved_worker":
                    (config/"config.toml").write_text("[runtime.swarm.roles]\nworker='openai/gpt-5-mini-2025-08-07'\n")
                elif mode == "split_saved_selection":
                    (config/"config.toml").write_text("[runtime.swarm.roles]\nworker='openai/gpt-6.1-terra'\n")
                elif mode == "valid_owned_tables":
                    (config/"config.toml").write_text(
                        "[runtime.unrelated_feature]\nfuture_setting = true\n"
                        "[runtime.swarm]\ndefault_preset='balanced'\nallow_cross_provider_context=false\nallowed_providers=[]\n"
                        "[runtime.swarm.roles]\nworker='openai/gpt-6.2-sol'\n"
                        "[runtime.swarm.presets.eco]\nmax_agents=1\nmax_rounds=1\ntoken_budget=100\n"
                        '[runtime.swarm.pricing."openai/gpt-6.2-sol"]\ninput_usd_per_million=1\noutput_usd_per_million=2\ncached_input_usd_per_million=0.5')
                elif mode == "malformed_saved_role":
                    (config/"config.toml").write_text("[runtime.swarm.roles]\nworker = ['PRIVATE-TEST-SENTINEL']")
                elif mode == "malformed_saved_preset":
                    (config/"config.toml").write_text("[runtime.swarm]\ndefault_preset = 'PRIVATE-TEST-SENTINEL'")
                elif mode == "positional_roles":
                    (config/"config.toml").write_text("[runtime.swarm]\nroles=[]")
                elif mode == "top_level_unknown_policy":
                    (config/"config.toml").write_text("[runtime.swarm]\nmax_token_budget=100\nworker=42")
                elif mode == "misspelled_saved_role":
                    (config/"config.toml").write_text("[runtime.swarm.roles]\nwroker='PRIVATE-TEST-SENTINEL'")
                elif mode == "misspelled_preset_field":
                    (config/"config.toml").write_text("[runtime.swarm.presets.eco]\nmax_agents=1\nmax_rounds=1\ntoken_budget=100\nmax_token_budget=10")
                elif mode == "misspelled_pricing_field":
                    (config/"config.toml").write_text("[runtime.swarm.pricing.test]\ninput_usd_per_million=1\noutput_usd_per_million=2\nunknown_rate=0")
                elif mode == "negative_saved_price":
                    (config/"config.toml").write_text("[runtime.swarm.pricing.test]\ninput_usd_per_million=-1\noutput_usd_per_million=2")
                elif mode == "nonfinite_saved_price":
                    (config/"config.toml").write_text("[runtime.swarm.pricing.test]\ninput_usd_per_million=1\noutput_usd_per_million=2\ncached_input_usd_per_million=nan")
                elif mode == "non_table_runtime":
                    (config/"config.toml").write_text("runtime = 'PRIVATE-TEST-SENTINEL'")

                (config/"enabled-providers").mkdir()
                (config/"enabled-providers"/"gemini").write_text("")
                vault = config/"credentials.json"
                slots = {"responses-unselected":"inert unselected value cannot be a bearer"}
                if mode in stored and mode != "stored_missing_selected":
                    slot = "responses-" + hashlib.sha256(b"builtin/openai\x00https://api.openai.com/v1").hexdigest()
                    slots[slot] = "inert-selected-openai-no-real-api-key"
                vault.write_text(json.dumps({"version":1,"credentials":slots}))
                vault.chmod(0o600)
                vault_watch = watch_inert_vault(vault)
            def original_contents():
                return {str(path.relative_to(project)): ("symlink", os.readlink(path))
                    if path.is_symlink() else ("directory",) if path.is_dir()
                    else ("file", path.read_bytes()) for path in project.rglob("*")}
            original = original_contents()
            selection = [] if mode == "cross_profile_saved" else ["--model", "openai/gpt-6.2-sol"]
            if mode == "invalid_model":
                selection = ["--model", "openai/unknown-ineligible-model"]
            elif mode == "retired_primary_snapshot":
                selection = ["--model", "openai/gpt-5-2025-08-07"]
            elif mode == "invalid_effort":
                selection += ["--effort", "medium"]
            if mode in ("malformed_saved_account", "positional_saved_account", "unreadable_saved_account",
                        "ambiguous_absent_account", "ambiguous_inactive_account", "active_saved_account", "single_missing_state"):
                selection = ["--model", "gpt-6.2-sol"]
            role = ["--worker-model", "other/foreign-model"] if mode == "invalid_role" else []
            if mode in ("split_cli_selection","unknown_mini_alias"):
                model = "gpt-6.1-terra" if mode=="split_cli_selection" else "gpt-5-mini"
                role = ["--worker-model","openai/"+model]
            argv = [binary,"-C",str(project),"--deny-network","--no-web-search",*selection,
                "--json","swarm","--project-file","a.js","--check-js","a.js",
                '[{"input":1,"expected":1}]',"--budget","1" if mode == "invalid_budget" else "100",*role,"inspect"]
            if mode == "no_tty":
                result = subprocess.run(argv, env=env, stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True,
                    preexec_fn=deny_socket_egress, timeout=12)
                assert result.returncode != 0 and b"controlling terminal" in result.stdout, result
                assert b"finished" not in result.stdout
            else:
                child = TerminalChild(argv, env, deny=True, stdout_tty=(mode == "stdout_tty"))
                try:
                    if mode in ("reject_project", "explicit_profile_override", *allowed_stored):
                        if mode in ("split_cli_selection","split_saved_selection"):
                            while child.action() is None: child.send(b"\n")
                            from swarm_headless_driver import disclosed
                            page=disclosed(child.tty)
                            assert b"worker=openai/gpt-6.1-terra" in page
                            assert b"coordinator=openai/gpt-6.2-sol" in page and b"reviewer=openai/gpt-6.2-sol" in page
                        else:
                            child.action()
                        child.send(b"no\n")
                    elif mode == "reject_role":
                        # Only the explicit project snapshot is confirmed.
                        # Never confirm any provider role, even with inert key.
                        while True:
                            code = child.action()
                            if code is None:
                                child.send(b"\n")
                            else:
                                assert b"Swarm independent project worktree approval" in child.tty
                                assert b"Separate counted provider role approval" not in child.tty
                                child.send(code + b"\n")
                                break
                        child.expect(re.compile(rb"Separate counted provider role approval"), offset=child.offset)
                        child.action()
                        child.send(b"no\n")
                    code = child.finish(timeout=25)
                    assert code != 0, (mode, child.out, child.err)
                    if mode == "stdout_tty":
                        assert b"redirect stdout" in child.tty
                    elif mode == "no_credential":
                        assert b"OPENAI_API_KEY" in child.out or b"eligible counted" in child.out, child.out
                    elif mode in overlapping:
                        assert b"overlaps the source project" in child.out, child.out
                        assert b"approval" not in child.tty, child.tty
                        assert b"finished" not in child.out, child.out
                    elif mode == "cross_profile_saved":
                        assert b"saved model belongs to a different provider profile" in child.out, child.out
                        assert b"approval" not in child.tty, child.tty
                    elif mode in ("invalid_model", "invalid_effort"):
                        assert b"enrolled exact model and default effort" in child.out, child.out
                        assert b"approval" not in child.tty, child.tty
                    elif mode == "invalid_role":
                        assert b"unsupported model/profile selection" in child.out, child.out
                        assert b"approval" not in child.tty, child.tty
                    elif mode == "invalid_budget":
                        message = json.loads(child.out)
                        assert message == {"type": "turn.failed", "error": {
                            "message": "budget 1 refused; use --budget 16..128000 (inclusive) for this route"
                        }}, message
                        assert b"approval" not in child.tty, child.tty
                    elif mode in invalid_persistent:
                        assert invalid_persistent[mode] in child.out, (mode, child.out)
                        assert b"approval" not in child.tty and b"finished" not in child.out, (mode, child.out, child.tty)
                        assert b"PRIVATE-TEST-SENTINEL" not in child.out + child.err + child.tty, mode
                    elif mode == "stored_missing_selected":
                        assert b"OPENAI_API_KEY" in child.out, child.out
                        assert b"approval" not in child.tty, child.tty
                    elif mode in ("reject_project", "explicit_profile_override", *allowed_stored):
                        assert b"user rejected" in child.out, child.out
                    elif mode == "reject_role":
                        lines = [json.loads(line) for line in child.out.splitlines() if line]
                        final = next(event for event in lines if event["type"] == "finished")
                        report = final["report"]
                        assert report["usage"]["total_tokens"] == 0, report
                        assert report["outcome"]["status"] == "cancelled", report
                        assert len(report["checks"]) == 1 and report["checks"][0]["status"] == "skipped", report
                        assert b"Private project retention" in child.tty, child.tty
                        assert b"oms-swarm-tree-" not in child.out, child.out
                        assert b"oms-swarm-tree-" in child.tty, child.tty
                        assert final["patch_export"]["retention_notice"] == "shown_on_native_tty", final
                finally:
                    child.close()
            if vault_watch is not None:
                assert_inert_vault_access(vault_watch, mode in (*allowed_stored, "stored_missing_selected"))
            assert original_contents() == original, (mode, original_contents(), original)
            assert source.read_bytes() == before
            assert not (config/"cli-log.txt").exists(), mode
            if mode != "reject_role":
                assert not list(scratch.glob("oms-swarm-tree-*")), mode
            print(f"release headless guarded native entry: {mode} passed")
    route_metadata_tests(binary)

if __name__ == "__main__":
    if sys.platform != "linux":
        raise SystemExit("Linux-only real native headless PTY regression")
    binary, test_binary = map(lambda arg: str(Path(arg).resolve()), sys.argv[1:3])
    interrupt_tests(binary)
    offset_test(test_binary)
    fixture_tests(test_binary)
    release_tests(binary)
    from swarm_headless_driver import driver_tests
    driver_tests(test_binary)
