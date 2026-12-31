//! Distinguish an absent local package from a rejected or unusable one. Never
//! ask a user to install over an unsafe executable, bad pin or missing sandbox.
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::adapters;
use super::{adapters::Language, Settings};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Status {
    Ready(PathBuf),
    ConfirmedMissing,
    Disabled,
    Unsupported,
    UnsafeOrWrongPin,
    WrongPin,
    Unavailable,
}
impl Status {
    pub(super) fn reason(&self) -> &'static str {
        match self {
        Self::ConfirmedMissing => "installed language server unavailable (not installed in a supported system location)",
        Self::Disabled => "language diagnostics disabled",
        Self::Unsupported => "no supported diagnostics backend for this language or platform",
        Self::WrongPin => "installed language server identity or version does not match the approved package",
        Self::UnsafeOrWrongPin => "installed server or pin is not trusted",
        Self::Unavailable | Self::Ready(_) => "server, sandbox or file snapshot unavailable",
    }
    }
}
enum Entry {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Verified(PathBuf, Vec<PathBuf>, crate::sandbox::DiagnosticManifest),
    Ineligible(Status),
    #[cfg(test)]
    Fixture(Status),
}
type Cache = BTreeMap<Language, Arc<Mutex<Option<Entry>>>>;
pub(super) struct Registry {
    root: PathBuf,
    identity: PathBuf,
    settings: Settings,
    clang_enabled: bool,
    wrong: Mutex<std::collections::BTreeSet<&'static str>>,
    blocked: Mutex<std::collections::BTreeSet<Language>>,
    cache: Mutex<Cache>,
}
impl Registry {
    pub(super) fn new(root: &Path, settings: Settings) -> Option<Self> {
        let identity = root.canonicalize().ok()?;
        let clang_enabled = settings.enabled
            && settings.workspace.as_ref().is_none_or(|w| {
                w.is_absolute() && w.canonicalize().ok().as_ref() == Some(&identity)
            });
        Some(Self {
            root: root.to_owned(),
            identity,
            settings,
            clang_enabled,
            wrong: Mutex::default(),
            blocked: Mutex::default(),
            cache: Mutex::default(),
        })
    }
    #[cfg(test)]
    pub(super) fn seed_test(&self, lang: Language, status: Status) {
        self.cache
            .lock()
            .unwrap()
            .insert(lang, Arc::new(Mutex::new(Some(Entry::Fixture(status)))));
    }
    pub(super) fn still_eligible(&self, lang: Language, path: &Path) -> bool {
        self.root.canonicalize().ok().as_ref() == Some(&self.identity)
            && super::eligible_program(
                path,
                &self.identity,
                !(lang.clang() && self.settings.program.is_some()),
            )
    }
    pub(super) fn enabled(&self, lang: Language) -> bool {
        !lang.clang() || self.clang_enabled
    }
    pub(super) fn failed(&self, lang: Language, why: Status) {
        if why == Status::WrongPin {
            self.wrong.lock().unwrap().insert(lang.server_id());
        } else {
            self.blocked.lock().unwrap().insert(lang);
        }
    }
    fn known_failure(&self, lang: Language) -> Option<Status> {
        if self.wrong.lock().unwrap().contains(lang.server_id()) {
            Some(Status::WrongPin)
        } else if self.blocked.lock().unwrap().contains(&lang) {
            Some(Status::Unavailable)
        } else {
            None
        }
    }
    pub(super) fn status_with(
        self: &Arc<Self>,
        lang: Language,
        live: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Status {
        if !live() {
            return Status::Unavailable;
        }
        if !self.enabled(lang) {
            return Status::Disabled;
        }
        if let Some(failure) = self.known_failure(lang) {
            return failure;
        }
        let slot = Arc::clone(self.cache.lock().unwrap().entry(lang).or_default());
        let this = Arc::clone(self);
        crate::session::bounded_diagnostic_probe(move |end| {
            let mut entry = slot.lock().unwrap();
            if let Some(failure) = this.known_failure(lang) {
                return failure;
            }
            let progress = || -> anyhow::Result<()> {
                anyhow::ensure!(
                    live() && std::time::Instant::now() < end,
                    "package preflight expired"
                );
                Ok(())
            };
            #[cfg(test)]
            if let Some(Entry::Fixture(status)) = entry.as_ref() {
                return status.clone();
            }
            if let Some(Entry::Ineligible(s)) = entry.as_ref() {
                return s.clone();
            }
            if progress().is_err() {
                return Status::Unavailable;
            }
            let discovered = this.discover(lang, end, &live);
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(Entry::Verified(path, selected, evidence)) = entry.as_ref() {
                return if discovered == Status::Ready(path.clone())
                    && (lang != Language::Cpp
                        || adapters::cpp_system_includes(path).is_ok_and(|now| &now == selected))
                    && evidence.current(&progress)
                {
                    discovered
                } else {
                    if progress().is_ok() {
                        *entry = Some(Entry::Ineligible(Status::Unavailable));
                    }
                    Status::Unavailable
                };
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Status::Ready(path) = &discovered {
                let mut selected = Vec::new();
                let audited = crate::sandbox::DiagnosticManifest::capture(&progress, |audit| {
                    let mut spec = adapters::template(lang)
                        .ok_or_else(|| anyhow::anyhow!("unsupported diagnostic package"))?;
                    adapters::complete_installed(lang, &this.identity, path, &mut spec, &progress)?;
                    selected.clone_from(&spec.cpp_includes);
                    let assets = super::Wire::assets(lang, &spec);
                    drop(crate::sandbox::diagnostic_command_for(
                        &this.identity,
                        path,
                        assets,
                        audit,
                    )?);
                    Ok(())
                });
                if let Ok(evidence) = audited {
                    *entry = Some(Entry::Verified(path.clone(), selected, evidence));
                    return discovered;
                }
                if progress().is_ok() {
                    *entry = Some(Entry::Ineligible(Status::Unavailable));
                }
                return Status::Unavailable;
            }
            // Recheck absence on a later eligible write: a complete package
            // may have been installed in the meantime. Other failures do not
            // silently become an install offer, a read, or a relaunch.
            if progress().is_ok() && discovered != Status::ConfirmedMissing {
                *entry = Some(Entry::Ineligible(discovered.clone()));
            }
            discovered
        })
        .unwrap_or(Status::Unavailable)
    }
    pub(super) async fn status_async(
        self: &Arc<Self>,
        lang: Language,
        guard: &super::Admission,
    ) -> anyhow::Result<Status> {
        guard.timing.enter(super::Phase::Package);
        guard.progress()?;
        let registry = Arc::clone(self);
        let token = guard.clone();
        let status = tokio::task::spawn_blocking(move || {
            registry.status_with(lang, move || token.progress().is_ok())
        })
        .await?;
        guard.check().await?;
        Ok(status)
    }
    fn discover(&self, lang: Language, end: Instant, live: &dyn Fn() -> bool) -> Status {
        if !lang.supported_on(std::env::consts::OS, std::env::consts::ARCH) {
            return Status::Unsupported;
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if !crate::sandbox::diagnostic_backend_present() {
                return Status::Unavailable;
            }
            if lang.clang() {
                if let Some(path) = &self.settings.program {
                    return super::select_explicit(path, &self.root, &self.root, &self.identity)
                        .filter(|p| super::eligible_program(p, &self.identity, false))
                        .map_or(Status::UnsafeOrWrongPin, Status::Ready);
                }
            }
            let candidates: Vec<PathBuf> = if lang.clang() {
                clang_candidates()
            } else {
                let Some(spec) = adapters::template(lang) else {
                    return Status::Unsupported;
                };
                if spec.candidates.is_empty() {
                    return Status::Unsupported;
                }
                spec.candidates.iter().map(PathBuf::from).collect()
            };
            for path in candidates {
                if !live() || Instant::now() >= end {
                    return Status::Unavailable;
                }
                match candidate(&path) {
                    Status::Ready(p) if super::eligible_program(&p, &self.identity, true) => {
                        return Status::Ready(p)
                    }
                    Status::ConfirmedMissing => {}
                    Status::Ready(_) => return Status::UnsafeOrWrongPin,
                    other @ (Status::Disabled
                    | Status::Unsupported
                    | Status::UnsafeOrWrongPin
                    | Status::WrongPin
                    | Status::Unavailable) => return other,
                }
            }
            if !live() || Instant::now() >= end {
                return Status::Unavailable;
            }
            #[cfg(target_os = "linux")]
            if lang.clang() && !clang_package_layout() {
                return Status::Unsupported;
            }
            Status::ConfirmedMissing
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (lang, end, live);
            Status::Unsupported
        }
    }
}
// Organic absence on an unsupported distro is not an actionable install.
#[cfg(target_os = "linux")]
fn clang_package_layout() -> bool {
    let info = Path::new("/var/lib/dpkg/info");
    cfg!(any(target_arch = "x86_64", target_arch = "aarch64"))
        && info.symlink_metadata().is_ok_and(|m| m.is_dir())
        && info.canonicalize().is_ok_and(|p| p == info)
        && crate::sandbox::trusted_compiler_resource(info)
}

#[cfg(target_os = "linux")]
fn clang_candidates() -> Vec<PathBuf> {
    std::iter::once(PathBuf::from("/usr/bin/clangd"))
        .chain(
            (14..=99)
                .rev()
                .map(|n| PathBuf::from(format!("/usr/bin/clangd-{n}"))),
        )
        .collect()
}
#[cfg(target_os = "macos")]
fn clang_candidates() -> Vec<PathBuf> {
    ["/Library/Developer/CommandLineTools/usr/bin/clangd","/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clangd"].into_iter().map(PathBuf::from).collect()
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn candidate(path: &Path) -> Status {
    use std::io::ErrorKind;
    // An inaccessible or dangling parent is not proof of an absent package.
    let mut ancestors: Vec<_> = path.ancestors().skip(1).collect();
    while let Some(parent) = ancestors.pop() {
        match parent.symlink_metadata() {
            Ok(meta) if meta.is_dir() && crate::sandbox::trusted_compiler_resource(parent) => {}
            Ok(_) => return Status::UnsafeOrWrongPin,
            Err(e) if e.kind() == ErrorKind::NotFound => return Status::ConfirmedMissing,
            Err(_) => return Status::Unavailable,
        }
    }
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => Status::ConfirmedMissing,
        Err(_) => Status::Unavailable,
        Ok(_) => super::trusted_installed(path).map_or(Status::UnsafeOrWrongPin, Status::Ready),
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::lsp::{adapters, Wire};

    #[test]
    fn no_native_diagnostics_backend_never_probes_or_launches() {
        let workspace = tempfile::tempdir().unwrap();
        let operator_path = workspace.path().with_extension("exe");
        for program in [None, Some(operator_path.clone())] {
            let registry = Registry::new(
                workspace.path(),
                Settings {
                    enabled: true,
                    workspace: None,
                    program,
                },
            )
            .unwrap();
            for name in [
                "x.c", "x.cpp", "x.rs", "x.py", "x.js", "x.ts", "x.jsx", "x.tsx", "x.go", "X.java",
                "x.cs", "x.php", "x.rb", "x.sh", "x.kt", "x.swift",
            ] {
                let lang = Language::from_path(Path::new(name)).unwrap();
                assert_eq!(
                    registry.discover(lang, Instant::now(), &|| panic!(
                        "probed unsupported language"
                    )),
                    Status::Unsupported,
                    "{name}"
                );
            }
        }
        // Even a direct transport call must refuse, without consulting a
        // backend or borrowing ordinary MCP/MXC launch authority.
        let recipe = adapters::template(Language::C).unwrap();
        let Err(err) = Wire::open_for(
            &operator_path,
            workspace.path(),
            Language::C,
            &recipe,
            &|| panic!("planned an unsupported launch"),
            &|| panic!("authorized an unsupported launch"),
        ) else {
            panic!("unsupported Windows transport must refuse");
        };
        assert_eq!(
            err.to_string(),
            "no workspace-only diagnostics sandbox available"
        );
    }
}
