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
    fn current(&self, path: &Path) -> bool {
        let Ok(m) = path.symlink_metadata() else {
            return false;
        };
        self.matches(&Stamp::from_metadata(&m))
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
    pub(crate) fn current(&self, progress: &dyn Fn() -> Result<()>) -> bool {
        self.0
            .iter()
            .all(|(p, old)| progress().is_ok() && old.current(p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
