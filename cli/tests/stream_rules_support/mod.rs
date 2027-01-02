//! Admission for fixtures that must never use a developer's system keychain.

/// Verify the feature at both ends of the linked CLI/core pair before any
/// fixture setup or child process. The storage label is static metadata; it
/// does not open a credential store. Unknown backends must not default to files.
pub(super) fn confirmed_files_backend_flag() -> &'static str {
    assert!(
        !cfg!(feature = "keychain")
            && matches!(
                sakanacode_core::providers::Provider::login_storage_label(),
                "owner-only credentials file (0600)" | "memory only, until OMS exits"
            ),
        "the stream-rule fixture requires an isolated files or memory credential backend; no child was started"
    );
    "--files-backend"
}
