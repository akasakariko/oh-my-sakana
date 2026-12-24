//! Temporary native diagnostics only; this branch must not be merged.
//! Run the exact core unit tests (including their private commit-boundary hook)
//! using the same native runner that already executes CLI integration tests.
#![cfg(target_os = "macos")]

#[test]
fn exact_native_core_archive_regressions() {
    let cli = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = cli.parent().expect("CLI is under the repository root");
    // Nextest has already built and listed its CLI binaries. Reuse their
    // target cache where possible; cargo test builds only the core lib harness.
    let output = std::process::Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["test", "--locked", "--manifest-path", "core/Cargo.toml"])
        .arg("--target-dir")
        .arg(cli.join("target"))
        .args([
            "--lib",
            "session_archive::tests::",
            "--",
            "--test-threads=6",
            "--color",
            "never",
        ])
        .env("CARGO_TERM_COLOR", "never")
        .env_remove("OMS_ARCHIVE_SYNTHETIC_CHILD")
        .env_remove("OMS_ARCHIVE_SYNTHETIC_PHASE")
        .env_remove("OMS_ARCHIVE_SYNTHETIC_FORK_CASE")
        .output()
        .expect("run the exact native core archive fixtures");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "native core archive tests: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    // An empty selection or a skipped fixture is not verification.
    assert!(
        stdout.contains("test result: ok. 6 passed; 0 failed; 0 ignored;"),
        "expected the exact six-test suite:\n{stdout}\n{stderr}"
    );
    for case in [
        "active_and_conflicting_sessions_are_never_overwritten",
        "child_stops_at_a_commit_boundary",
        "fork_inheritance_child_fixture",
        "interrupted_operations_have_one_recoverable_copy",
        "no_stale_exclusive_archive_gate_after_rename",
        "no_stale_shared_archive_gate_after_active_guard_drop",
    ] {
        assert!(
            stdout
                .lines()
                .any(|line| line == format!("test session_archive::tests::{case} ... ok")),
            "missing native test result for {case}:\n{stdout}\n{stderr}"
        );
    }
}
