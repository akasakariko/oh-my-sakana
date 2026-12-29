//! Explicit, host-enrolled Linux checker. This is not a command runner: the
//! application has no container API, shell path, remote endpoint or account
//! token. The only subject it can submit is a bounded, consented prefs.rs
//! snapshot over a fixed local socket for one operator-owned recipe.
use std::path::Path;

pub(super) const BASE: &str = "b1aded55c4a4c5844131ea8aecca6e2bb821983a";
pub(in crate::swarm) const PATH: &str = "cli/src/prefs.rs";
pub(in crate::swarm) const RUNTIME_S: u64 = 48 * 60;

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) enum FixedLoginResult {
    Passed(String),
    Failed(String),
    Blocked(&'static str),
    Cancelled,
}

#[cfg(target_os = "linux")]
mod linux;

pub(in crate::swarm) fn available() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::ready()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub(in crate::swarm) fn project_enrolled(project: &Path, original: (u64, u64)) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::enrolled(project, original)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (project, original);
        false
    }
}

pub(super) fn check(
    project: &Path,
    original: (u64, u64),
    source: &[u8],
    snapshot: &str,
    launch_until: std::time::Instant,
    should_stop: impl Fn() -> bool,
) -> FixedLoginResult {
    #[cfg(target_os = "linux")]
    {
        linux::run(
            project,
            original,
            source,
            snapshot,
            launch_until,
            should_stop,
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (
            project,
            original,
            source,
            snapshot,
            launch_until,
            should_stop,
        );
        FixedLoginResult::Blocked("the enrolled OMS login worker is available only on Linux")
    }
}
