//! The exited process is the disposable test shell itself, never a PID supplied by the host.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn signalled_user_shell_reports_no_numeric_status_locally_or_when_shared() {
    let script = r#"
from fullscreen import caret_has, fixture, has, terminal, user_prompts
import sys
with fixture() as (server, work, env), terminal(
    sys.argv[1], work, env, 108, 28, ('--permission-mode', 'read-only'), None
) as ui:
    ui.wait(caret_has('Ask OMS'), 'ordinary read-only composer')
    ui.key(b'!')
    ui.wait(caret_has('!'), 'physical shell prefix')
    cmd = 'kill -TERM "$$"'  # only the shell executing this fixture
    ui.paste(cmd)
    ui.wait(caret_has(cmd), 'synthetic command visible')
    ui.key(b'\r')
    ui.wait(lambda s: has(s, 'F8 to run'), 'local review before execution')
    ui.key(b'\x1b[19~')
    state = ui.wait(lambda s: has(s, 'F5 to share'), 'native process has settled')
    assert has(state, 'exit unknown') and not has(state, 'exit code -1'), (
        'signal termination has no numeric native exit code', state)
    assert server.requests.empty()
    ui.key(b'\x1b[15~')  # explicit share, not a queued Enter
    prompt = list(user_prompts(server.requests.get(timeout=15)))[-1]
    assert 'User command result (exit unknown)' in prompt and 'exit code -1' not in prompt, prompt
"#;
    let status = std::process::Command::new("python3")
        .current_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests"))
        .args(["-B", "-c", script, env!("CARGO_BIN_EXE_oms")])
        .status()
        .expect("run isolated fullscreen signal-status fixture");
    assert!(status.success(), "native shell status PTY: {status}");
}
