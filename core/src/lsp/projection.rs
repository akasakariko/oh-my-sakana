//! Immutable, bounded VFS input for one diagnostics epoch. clangd receives
//! these approved header bytes as open editor documents, never as authority
//! to open the live project. A changed header invalidates the whole epoch.
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{ensure, Context as _, Result};

use super::changes::{Admission, Changes, Snapshot};
use crate::policy::Policy;

mod cpp;
mod preprocessor;
use super::adapters::Language;

const HEADERS: usize = 12;
const HEADER_BYTES: usize = 64 * 1024;
const TOTAL_BYTES: usize = 256 * 1024;
const MAX_INCLUDE_EDGES: usize = 96;
const MAX_DEPTH: usize = 6;

#[derive(Debug, Default, Eq, PartialEq)]
pub(super) struct View {
    pub(super) headers: BTreeMap<PathBuf, String>,
}

pub(super) fn virtual_root(real: &Path) -> PathBuf {
    // Keep the platform's drive/volume syntax; none of the real workspace's
    // path, files or directory handles are given to the language server.
    real.ancestors()
        .last()
        .unwrap_or(real)
        .join("__oms_c_lsp_buffers")
}

fn plain_path(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 512
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
        && Path::new(text).components().all(|c| {
            matches!(
                c,
                Component::Normal(_) | Component::CurDir | Component::ParentDir
            )
        })
}

fn references(
    text: &str,
    source: &Path,
    pending: &mut Vec<(PathBuf, usize)>,
    depth: usize,
) -> Result<()> {
    let parent = source.parent().context("missing file parent")?;
    preprocessor::includes(text, |tail| {
        if let Some(system) = tail.strip_prefix('<') {
            let (name, suffix) = system
                .split_once('>')
                .context("unsupported system include")?;
            ensure!(
                preprocessor::trim(suffix).is_empty()
                    && plain_path(name)
                    && !name.split('/').any(|p| p == ".."),
                "unsupported system include"
            );
            return Ok(()); // Only the backend's trusted installed headers may exist.
        }
        let (name, suffix) = tail
            .strip_prefix('"')
            .and_then(|s| s.split_once('"'))
            .context("only literal header dependencies are supported")?;
        ensure!(
            preprocessor::trim(suffix).is_empty()
                && plain_path(name)
                && Path::new(name).extension().is_some_and(|e| e == "h"),
            "unsupported local header"
        );
        use path_clean::PathClean as _;
        let relative = parent.join(name).clean();
        ensure!(
            relative
                .components()
                .all(|c| matches!(c, Component::Normal(_))),
            "outside project"
        );
        ensure!(
            pending.len() < MAX_INCLUDE_EDGES && depth < MAX_DEPTH,
            "header dependency limit"
        );
        pending.push((relative, depth + 1));
        Ok(())
    })
}

#[derive(Clone, Copy)]
enum Epoch {
    Before,
    After,
}

impl Epoch {
    fn select(self, snapshots: &(Snapshot, Snapshot)) -> &Snapshot {
        match self {
            Self::Before => &snapshots.0,
            Self::After => &snapshots.1,
        }
    }
}

impl View {
    fn capture(
        root: &Path,
        policy: &Policy,
        changes: &Changes,
        epoch: Epoch,
        language: Language,
        guard: &Admission,
    ) -> Result<Self> {
        let dependencies = if language == Language::Cpp {
            cpp::references
        } else {
            references
        };
        let mut pending = Vec::new();
        for (file, snapshots) in changes.targets() {
            let relative = file.strip_prefix(root)?;
            let snapshot = epoch.select(snapshots);
            if Language::header(file) {
                match snapshot {
                    Snapshot::Text(_) => pending.push((relative.to_owned(), 0)),
                    Snapshot::Missing => {}
                    Snapshot::Unavailable => anyhow::bail!("could not admit edited header"),
                }
            } else if !matches!(snapshots.0, Snapshot::Unavailable)
                && !matches!(snapshots.1, Snapshot::Unavailable)
            {
                // No comparison will be made for this C document unless
                // both snapshots are available. Its unobserved dependencies
                // cannot affect independently admitted C/header targets.
                if let Snapshot::Text(s) = snapshot {
                    dependencies(s, relative, &mut pending, 0)?;
                }
            }
        }
        let mut view = Self::default();
        let mut bytes = 0;
        let mut edges = 0;
        while let Some((rel, depth)) = pending.pop() {
            edges += 1;
            ensure!(edges <= MAX_INCLUDE_EDGES, "too many include references");
            if view.headers.contains_key(&rel) {
                continue;
            }
            ensure!(view.headers.len() < HEADERS, "too many headers");
            let path = root.join(&rel);
            // A compound patch can change both a C source and its header. Use
            // the actual writer receipt for that epoch, not today's filesystem
            // as the baseline. Never infer header contents from the patch text.
            guard.progress()?;
            let observed = match changes.files.get(&path) {
                Some(snapshots) => epoch.select(snapshots).clone(),
                None => guard.read(&path, policy)?,
            };
            let Snapshot::Text(text) = observed else {
                anyhow::bail!("could not admit header");
            };
            bytes += text.len();
            ensure!(
                text.len() <= HEADER_BYTES && bytes <= TOTAL_BYTES,
                "oversize headers"
            );
            dependencies(&text, &rel, &mut pending, depth)?;
            view.headers.insert(rel, text);
        }
        Ok(view)
    }
}

// All final observations are taken after every asynchronous server wait.
// Neither a header changed by this transaction nor an old-only dependency
// may silently substitute for the actual pre-edit baseline.
pub(super) struct Batch {
    pub(super) changes: Changes,
    pub(super) before: Arc<View>,
    pub(super) after: Arc<View>,
}

impl Batch {
    pub(super) fn capture(
        root: &Path,
        policy: &Policy,
        changes: Changes,
        language: Language,
        guard: &Admission,
    ) -> Result<Self> {
        if !language.clang() {
            return Ok(Self {
                changes,
                before: Arc::default(),
                after: Arc::default(),
            });
        }
        ensure!(!changes.omitted_header, "unrecorded header write in patch");
        let before = Arc::new(View::capture(
            root,
            policy,
            &changes,
            Epoch::Before,
            language,
            guard,
        )?);
        let current = View::capture(root, policy, &changes, Epoch::After, language, guard)?;
        // A live dependency used in both versions must not change between reads.
        for (rel, old) in &before.headers {
            ensure!(
                changes.files.contains_key(&root.join(rel))
                    || current.headers.get(rel).is_none_or(|new| old == new),
                "header changed while constructing views"
            );
        }
        let after = if *before == current {
            Arc::clone(&before)
        } else {
            Arc::new(current)
        };
        Ok(Self {
            changes,
            before,
            after,
        })
    }

    pub(super) fn unchanged(
        &self,
        root: &Path,
        policy: &Policy,
        guard: &Admission,
    ) -> Result<bool> {
        for (rel, text) in &self.after.headers {
            if !matches!(guard.read(&root.join(rel),policy)?, Snapshot::Text(s) if &s==text) {
                return Ok(false);
            }
        }
        for (rel, old) in &self.before.headers {
            if !self.after.headers.contains_key(rel)
                && !self.changes.files.contains_key(&root.join(rel))
                && !matches!(guard.read(&root.join(rel),policy)?,Snapshot::Text(s) if &s==old)
            {
                return Ok(false);
            }
        }
        for (path, (_, expected)) in &self.changes.files {
            let matches = match expected {
                Snapshot::Unavailable => !Language::header(path),
                Snapshot::Missing | Snapshot::Text(_) => &guard.read(path, policy)? == expected,
            };
            if !matches {
                return Ok(false);
            }
        }
        guard.progress()?;
        Ok(true)
    }
}
