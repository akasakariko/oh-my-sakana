//! Exercise the default fullscreen executable against an isolated workspace and loopback model.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn intentional_command_is_executed_before_its_result_is_shared() {
    let script = r#"
from fullscreen import ALT_ENTER, caret_has, fixture, terminal, user_prompts
import queue, sys
with fixture() as (server, work, env), terminal(sys.argv[1], work, env, 108, 28, (), None) as ui:
    ui.wait(caret_has('Ask OMS'), 'ordinary fullscreen composer')
    assert ALT_ENTER in ui.wire
    # The model never emits a tool call. Only a local runner can create this file.
    cmd = '!printf %s synthetic-result > composer-witness'
    ui.key(b'!')
    ui.wait(caret_has('!'), 'physical prefix rendered separately from payload')
    ui.paste(cmd[1:])
    ui.wait(caret_has(cmd), 'command visibly typed before submission')
    ui.key(b'\r')
    try:
        request = server.requests.get(timeout=20)
    except queue.Empty:
        request = {}
    marker = work / 'composer-witness'
    assert marker.is_file() and marker.read_text() == 'synthetic-result', (
        'explicit typed command did not execute in the workspace',
        list(user_prompts(request)) if request else 'no model request')
"#;
    let status = std::process::Command::new("python3")
        .current_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests"))
        .args(["-B", "-c", script, env!("CARGO_BIN_EXE_oms")])
        .status()
        .expect("run the disposable fullscreen PTY");
    assert!(status.success(), "explicit composer shell PTY: {status}");
}
