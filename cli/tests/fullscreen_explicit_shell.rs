//! Exercise the default fullscreen executable against an isolated workspace and loopback model.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn intentional_command_is_executed_before_its_result_is_shared() {
    let script = r#"
from fullscreen import ALT_ENTER, caret_has, fixture, has, terminal, user_prompts
from pathlib import Path
import sys

def typed(ui, command):
    ui.key(b'!')
    ui.wait(caret_has('!'), 'physical prefix rendered before payload')
    ui.paste(command)
    ui.wait(caret_has(command), 'entire command displayed before review')
    ui.key(b'\r')

def review(ui, server, work, queued_share=False):
    state = ui.wait(lambda s: has(s, 'F8 to run') or has(s, 'piped-reply'),
                    'local confirmation or old model echo')
    assert has(state, 'F8 to run'), ('typed command reached the model rather than local review', state)
    assert server.requests.empty()
    assert not (work / 'composer-witness').exists()
    # F5 in the same native terminal write predates any output or result review.
    ui.key(b'\x1b[19~' + (b'\x1b[15~' if queued_share else b''))

with fixture() as (server, work, env), terminal(sys.argv[1], work, env, 108, 28, (), None) as ui:
    ui.wait(caret_has('Ask OMS'), 'ordinary fullscreen composer')
    assert ALT_ENTER in ui.wire
    cmd = 'printf %s synthetic-result > composer-witness; printf %s output-only; exit 7'
    typed(ui, cmd)
    review(ui, server, work, queued_share=True)
    ui.wait(lambda s: has(s, 'exit 7') and has(s, 'output-only') and has(s, 'F5 to share'),
            'bounded local result and independent exit status')
    assert (work / 'composer-witness').read_text() == 'synthetic-result'
    assert server.requests.empty(), 'local result sent without explicit sharing'
    ui.key(b'\r')  # stale Enter must not share the local result
    ui.wait(lambda s: has(s, 'F5 to share this local result'), 'stale Enter remains local')
    assert server.requests.empty()
    ui.key(b'\x1b[15~')  # fresh F5 share gesture
    req = server.requests.get(timeout=15)
    prompt = list(user_prompts(req))[-1]
    assert 'User command result (exit 7)' in prompt and 'output-only' in prompt, prompt
    ui.wait(lambda s: has(s, 'piped-reply'), 'shared result answered')

with fixture() as (server, work, env), terminal(sys.argv[1], work, env, 108, 28, (), None) as ui:
    ui.wait(caret_has('Ask OMS'), 'new ordinary composer')
    cmd = '!printf no > composer-witness'
    ui.paste(cmd)
    ui.wait(caret_has(cmd), 'pasted leading punctuation is only draft text')
    ui.key(b'\r')
    assert list(user_prompts(server.requests.get(timeout=15)))[-1] == cmd
    ui.wait(lambda s: has(s, 'piped-reply'), 'literal paste answered')
    ui.paste('\\' + cmd)
    ui.wait(caret_has('\\' + cmd), 'literal escape')
    ui.key(b'\r')
    assert list(user_prompts(server.requests.get(timeout=15)))[-1] == cmd
    assert not (work / 'composer-witness').exists()

with fixture() as (server, work, env):
    with (Path(env['SAKANA_HOME']) / 'config.toml').open('a') as cfg:
        cfg.write('\n[runtime.tool_activation.modules]\n"@std/shell" = false\n')
    with terminal(sys.argv[1], work, env, 108, 28, (), None) as ui:
        ui.wait(caret_has('Ask OMS'), 'disabled native runner')
        typed(ui, 'printf no > composer-witness')
        review(ui, server, work)
        state = ui.wait(lambda s: has(s, 'native shell not available'), 'disabled registration denied')
        assert caret_has('!printf no > composer-witness')(state), ('denied shell discarded the draft', state)
        assert not (work / 'composer-witness').exists() and server.requests.empty()

with fixture() as (server, work, env), terminal(sys.argv[1], work, env, 108, 28, (), None) as ui:
    ui.wait(caret_has('Ask OMS'), 'new cancellation composer')
    typed(ui, 'printf begun > started; sleep 30')
    review(ui, server, work)
    ui.wait(lambda s: has(s, 'Running local command'), 'visible in-flight command')
    import time
    deadline = time.monotonic() + 10
    while not (work / 'started').exists() and time.monotonic() < deadline:
        time.sleep(.02)
    assert (work / 'started').read_text() == 'begun'
    ui.key(b'\x03')
    ui.wait(lambda s: has(s, 'Local command cancelled'), 'Ctrl+C stops direct command')
    ui.key(b'!')
    ui.wait(caret_has('!'), 'separate typed prefix')
    ui.paste('printf no\nprintf no > composer-witness')
    ui.wait(caret_has('composer-witness'), 'multiline pasted body remained in draft')
    ui.key(b'\r')
    ui.wait(lambda s: has(s, 'single line'), 'multiline command rejected')
    assert not (work / 'composer-witness').exists() and server.requests.empty()
"#;
    let status = std::process::Command::new("python3")
        .current_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests"))
        .args(["-B", "-c", script, env!("CARGO_BIN_EXE_oms")])
        .status()
        .expect("run the disposable fullscreen PTY");
    assert!(status.success(), "explicit composer shell PTY: {status}");
}
