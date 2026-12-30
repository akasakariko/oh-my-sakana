//! Hosted Apple Silicon acceptance. Each exact test runs in its own binary
//! invocation before the native CIndex tests. "Cold" means no in-process
//! registry entry or previous lookup; not an assertion about OS disk caches.
use super::*;
use std::time::Duration;

fn first_default_lookup(lang: Language) {
    let temp = tempfile::tempdir().expect("native cold fixture workspace");
    let root = temp.path().canonicalize().unwrap();
    for name in [
        "OMS_LSP",
        "OMS_LSP_C",
        "OMS_LSP_C_WORKSPACE",
        "OMS_LSP_CLANGD",
    ] {
        assert!(
            std::env::var_os(name).is_none(),
            "explicit diagnostic setting in cold default fixture"
        );
    }
    let registry = Arc::new(Registry::new(&root, Settings::from_env()).unwrap());
    assert!(registry.cache.lock().unwrap().is_empty());
    // Exactly the same 500 ms consumer deadline and metadata proof the
    // first default eligible edit uses. No seed, cached fallback, explicit
    // path, retries, warmed-up control, or direct sandbox-plan shortcut.
    let start = Instant::now();
    let status = registry.status_with(lang, || true);
    let elapsed = start.elapsed();
    assert!(
        matches!(&status, Status::Ready(path) if clang_candidates().iter().any(
            |wanted| wanted.canonicalize().ok().as_ref() == Some(path)
        )),
        "first default installed Apple diagnostic preflight was not ready"
    );
    assert!(
        elapsed <= Duration::from_millis(500),
        "first default Apple diagnostic preflight exceeded 500 ms"
    );
}

#[test]
#[ignore = "native Apple Silicon cold C installation and default registry acceptance"]
fn default_c_cold_registry_meets_ready_budget() {
    first_default_lookup(Language::C);
}

#[test]
#[ignore = "native Apple Silicon cold C++ installation and default registry acceptance"]
fn default_cpp_cold_registry_meets_ready_budget() {
    first_default_lookup(Language::Cpp);
}
