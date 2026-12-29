//! Exercise the real CLI on synthetic workspaces, with no external API or account.
#[cfg(not(feature = "keychain"))]
#[test]
fn validates_workspace_before_session_and_uses_its_physical_root() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/workspace_selection.py");
    let python = if cfg!(windows) { "python" } else { "python3" };
    let status = std::process::Command::new(python)
        .args(["-B", "-u"])
        .arg(fixture)
        .arg(env!("CARGO_BIN_EXE_oms"))
        .status()
        .expect("run workspace selection fixture");
    assert!(status.success(), "workspace selection fixture: {status}");
}
