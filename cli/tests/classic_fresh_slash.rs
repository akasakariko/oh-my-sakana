//! Exercise the actual main-screen PTY path on the supported native CI hosts.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn fresh_slash_menu_keeps_its_composer_and_scrollback() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/classic_layout.py");
    let status = std::process::Command::new("python3")
        .arg(fixture)
        .arg("--native-fresh")
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("start the isolated classic PTY fixture");
    assert!(status.success(), "fresh slash palette fixture: {status}");
}
