//! Metadata-only evidence for every admitted installed resource. No source
//! snapshot, project tree or process is needed to establish this manifest.
use anyhow::{ensure, Result};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
pub struct PlanAudit<'a> {
    materialize: bool,
    progress: &'a dyn Fn() -> Result<()>,
    observe: &'a dyn Fn(&Path) -> Result<()>,
}
impl<'a> PlanAudit<'a> {
    #[cfg(test)]
    pub(crate) const NOOP: Self = Self {
        materialize: true,
        progress: &|| Ok(()),
        observe: &|_| Ok(()),
    };
    pub(crate) fn checking(progress: &'a dyn Fn() -> Result<()>) -> Self {
        Self {
            materialize: true,
            progress,
            observe: &|_| Ok(()),
        }
    }
    pub(crate) fn materialize(&self) -> bool {
        self.materialize
    }
    pub(crate) fn check(&self) -> Result<()> {
        (self.progress)()
    }
    pub(crate) fn record(&self, path: &Path) -> Result<()> {
        self.check()?;
        (self.observe)(path)
    }
}
#[derive(Eq, PartialEq)]
struct Stamp {
    dev: u64,
    ino: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    links: u64,
    bytes: u64,
    sec: i64,
    nanos: i64,
}
impl Stamp {
    fn read(p: &Path) -> Result<Self> {
        let m = p.symlink_metadata()?;
        Ok(Self::from_metadata(&m))
    }
    fn from_metadata(m: &std::fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            mode: m.mode(),
            uid: m.uid(),
            gid: m.gid(),
            links: m.nlink(),
            bytes: m.len(),
            sec: m.ctime(),
            nanos: m.ctime_nsec(),
        }
    }
}
struct Proof {
    stamp: Stamp,
    exact: bool,
}
impl Proof {
    #[cfg(all(test, target_os = "macos"))]
    fn current(&self, path: &Path) -> bool {
        self.failure(path).is_none()
    }
    // The existing exact match and descriptor-bound ancestor check are
    // unchanged. This returns only a finite rejection category, never a
    // raw path, stamp value, OS error, or a successful substitute for proof.
    fn failure(&self, path: &Path) -> Option<&'static str> {
        let Ok(m) = path.symlink_metadata() else {
            return Some("stat-unavailable");
        };
        let stamp = Stamp::from_metadata(&m);
        if !self.matches(&stamp) {
            let old = &self.stamp;
            return Some(if old.dev != stamp.dev || old.ino != stamp.ino {
                "identity-changed"
            } else if old.mode != stamp.mode || old.uid != stamp.uid || old.gid != stamp.gid {
                "owner-mode-changed"
            } else if old.links != stamp.links || old.bytes != stamp.bytes {
                "size-links-changed"
            } else {
                "change-time-changed"
            });
        }
        // stat mode alone cannot capture a newly granted Darwin ACL. Recheck
        // the same descriptor-bound permission property as a fresh plan for
        // ancestors, without needing to enumerate any sibling names.
        #[cfg(target_os = "macos")]
        if !self.exact {
            if !m.is_dir() {
                return Some("ancestor-type");
            }
            if !super::diagnostic_access::mac_controlled(path, &m) {
                return Some("ancestor-permission");
            }
        }
        None
    }
    fn matches(&self, current: &Stamp) -> bool {
        if self.exact {
            return self.stamp == *current;
        }
        // An ancestor needed only for traversal does not grant access to
        // its other names; unrelated directory entries may come and go.
        let old = &self.stamp;
        old.dev == current.dev
            && old.ino == current.ino
            && old.mode == current.mode
            && old.uid == current.uid
            && old.gid == current.gid
    }
}
pub struct DiagnosticManifest(BTreeMap<PathBuf, Proof>);
impl DiagnosticManifest {
    pub(crate) fn capture(
        progress: &dyn Fn() -> Result<()>,
        plan: impl FnOnce(&PlanAudit<'_>) -> Result<()>,
    ) -> Result<Self> {
        let entries = RefCell::new(BTreeMap::<PathBuf, Proof>::new());
        let record = |p: &Path| {
            let mut entries = entries.borrow_mut();
            for ancestor in p.ancestors() {
                progress()?;
                if let Some(proof) = entries.get_mut(ancestor) {
                    if ancestor == p && !proof.exact {
                        let now = Stamp::read(p)?;
                        ensure!(proof.matches(&now), "installed ancestor changed");
                        proof.stamp = now;
                        proof.exact = true;
                    }
                    break;
                }
                ensure!(entries.len() < 131_072, "installed manifest entry limit");
                entries.insert(
                    ancestor.to_owned(),
                    Proof {
                        stamp: Stamp::read(ancestor)?,
                        exact: ancestor == p,
                    },
                );
            }
            Ok(())
        };
        plan(&PlanAudit {
            materialize: false,
            progress,
            observe: &record,
        })?;
        progress()?;
        Ok(Self(entries.into_inner()))
    }
    fn first_failure(
        &self,
        progress: &dyn Fn() -> Result<()>,
    ) -> Option<(Option<&Path>, &'static str)> {
        for (path, old) in &self.0 {
            if progress().is_err() {
                return Some((None, "progress-refused"));
            }
            if let Some(reason) = old.failure(path) {
                return Some((Some(path), reason));
            }
        }
        None
    }
    pub(crate) fn current(&self, progress: &dyn Fn() -> Result<()>) -> bool {
        self.first_failure(progress).is_none()
    }
    /// Test-only bounded reporting on the same first rejection checked by
    /// current(). Classify only a fixed resource family; never emit its path.
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn native_failure(
        &self,
        progress: &dyn Fn() -> Result<()>,
    ) -> Option<(&'static str, &'static str)> {
        let (path, reason) = self.first_failure(progress)?;
        let family = if let Some(path) = path {
            if path == Path::new("/") {
                "root"
            } else if path.starts_with("/opt/oms") || path == Path::new("/opt") {
                "component"
            } else if path.starts_with("/Library/Developer/CommandLineTools")
                || path.starts_with("/Applications")
            {
                if path.components().any(|part| part.as_os_str() == "SDKs") {
                    "apple-sdk"
                } else {
                    "apple-toolchain"
                }
            } else if path == Path::new("/Library") || path == Path::new("/Library/Developer") {
                "apple-ancestor"
            } else {
                "other"
            }
        } else {
            "none"
        };
        Some((reason, family))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    #[test]
    fn a_new_acl_on_a_traversal_only_ancestor_invalidates_its_package_proof() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap().join("runtime");
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("reference");
        std::fs::write(&file, b"public fixture").unwrap();
        let evidence =
            DiagnosticManifest::capture(&|| Ok(()), |audit| audit.record(&file)).unwrap();
        let ancestor = evidence.0.get(&dir).unwrap();
        assert!(!ancestor.exact && ancestor.current(&dir));
        // Adding a harmless read-only ACL must not leave an accepted cached
        // mode-only directory. No installed package is modified by this test.
        assert!(std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow read"])
            .arg(&dir)
            .status()
            .unwrap()
            .success());
        assert!(!ancestor.current(&dir) && !evidence.current(&|| Ok(())));
        assert_eq!(
            evidence.native_failure(&|| Ok(())),
            Some(("ancestor-permission", "other"))
        );
    }
    #[test]
    fn nested_package_resources_are_bound_by_inode_and_in_place_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("lib");
        std::fs::create_dir_all(&dir).unwrap();
        let data = dir.join("reference");
        std::fs::write(&data, b"first").unwrap();
        let capture = || {
            DiagnosticManifest::capture(&|| Ok(()), |audit| {
                assert!(!audit.materialize());
                audit.record(&data)
            })
            .unwrap()
        };
        let original = capture();
        assert!(original.current(&|| Ok(())));
        std::fs::write(&data, b"second").unwrap();
        assert!(!original.current(&|| Ok(())));
        let second = capture();
        let replacement = dir.join("replacement");
        std::fs::write(&replacement, b"second").unwrap();
        std::fs::rename(&replacement, &data).unwrap();
        assert!(!second.current(&|| Ok(())));
        let ready = capture();
        assert!(!ready.current(&|| anyhow::bail!("cancelled")));
    }
}
