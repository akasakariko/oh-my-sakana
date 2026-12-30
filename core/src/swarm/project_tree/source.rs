//! Private consumer of already-admitted, exclusively held readable handles.
//! No caller, path opener, root relationship, policy authorization, source
//! issuer, or worker handoff is implemented here. Tests use only inert
//! synthetic files. Matching held metadata and bytes across two bounded reads
//! is observed stability, not an atomic filesystem snapshot.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{ensure, Context, Result};
use tokio_util::sync::CancellationToken;

use super::{storage, ProjectGate, ProjectSelection, MAX_FILES, MAX_FILE_BYTES, MAX_TREE_BYTES};

mod identity;
use identity::{inspect, Witness};

const CHUNK_BYTES: usize = 8192;

// No production constructor. The future native issuer must establish exact
// current session policy, selected name, rooted read-handle provenance and
// ordinary local-storage semantics independently. ProjectGate is a retirement
// witness, never consent. Only synthetic fixture code populates these today.
struct AdmittedSources {
    owner: Arc<ProjectGate>,
    selection: ProjectSelection,
    files: Vec<AdmittedFile>,
    expires: Instant,
    #[cfg(test)]
    between_passes: Option<Box<dyn FnOnce()>>,
}

struct AdmittedFile {
    name: String,
    handle: File,
    admitted: Witness,
    #[cfg(test)]
    attempts: Arc<std::sync::atomic::AtomicUsize>,
}

struct CapturedText {
    text: String,
    executable: bool,
}

struct CapturedSources {
    // Owner identity and bytes are local only. This is not a permit or
    // publication receipt; any future handoff must revalidate real admission.
    owner: Arc<ProjectGate>,
    files: BTreeMap<String, CapturedText>,
}

impl CapturedSources {
    #[cfg_attr(not(test), expect(dead_code, reason = "no native source handoff yet"))]
    fn entries(&self) -> impl ExactSizeIterator<Item = (&str, &str, bool)> {
        self.files
            .iter()
            .map(|(name, file)| (name.as_str(), file.text.as_str(), file.executable))
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "no native source handoff yet"))]
    fn owner(&self) -> &Arc<ProjectGate> {
        &self.owner
    }
}

struct Lifetime<'a> {
    owner: &'a ProjectGate,
    cancel: &'a CancellationToken,
    expires: Instant,
}

impl Lifetime<'_> {
    fn current(&self) -> Result<()> {
        let live = self.owner.live()?;
        ensure!(
            !self.cancel.is_cancelled() && Instant::now() < self.expires,
            "source capture retired"
        );
        drop(live);
        Ok(())
    }
}

impl AdmittedFile {
    fn check(&self, life: &Lifetime<'_>) -> Result<()> {
        life.current()?;
        ensure!(
            inspect(&self.handle)? == self.admitted,
            "source handle metadata changed or differs from admission"
        );
        life.current()
    }

    fn rewind(&mut self, life: &Lifetime<'_>) -> Result<()> {
        self.check(life)?;
        ensure!(
            self.handle.seek(SeekFrom::Start(0))? == 0,
            "source handle did not seek to the beginning"
        );
        life.current()
    }

    // An interrupted syscall cannot lead to an unchecked retry. A blocking
    // read may finish after cancellation; the result is discarded then.
    fn read(&mut self, buffer: &mut [u8], life: &Lifetime<'_>) -> Result<usize> {
        life.current()?;
        #[cfg(test)]
        self.attempts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let len = self.handle.read(buffer)?;
        life.current()?;
        Ok(len)
    }

    fn finish(&mut self, life: &Lifetime<'_>) -> Result<()> {
        let mut one = [0; 1];
        ensure!(
            self.read(&mut one, life)? == 0,
            "source handle grew during capture"
        );
        self.check(life)
    }

    fn read_text(&mut self, life: &Lifetime<'_>) -> Result<String> {
        self.rewind(life)?;
        let mut bytes = vec![0; self.admitted.len];
        let mut offset = 0;
        while offset < bytes.len() {
            let end = (offset + CHUNK_BYTES).min(bytes.len());
            let n = self.read(&mut bytes[offset..end], life)?;
            ensure!(n != 0, "source handle shrank during capture");
            offset += n;
        }
        self.finish(life)?;
        let text = String::from_utf8(bytes)
            .map_err(|_| anyhow::anyhow!("source handle is not UTF-8 text"))?;
        ensure!(
            storage::safe_text(&text),
            "source handle is outside supported text bounds"
        );
        Ok(text)
    }

    fn compare_text(&mut self, text: &str, life: &Lifetime<'_>) -> Result<()> {
        self.rewind(life)?;
        let mut buffer = [0; CHUNK_BYTES];
        let mut offset = 0;
        while offset < text.len() {
            let end = (offset + buffer.len()).min(text.len());
            let count = self.read(&mut buffer[..end - offset], life)?;
            ensure!(
                count != 0 && buffer[..count] == text.as_bytes()[offset..offset + count],
                "source bytes changed during capture"
            );
            offset += count;
        }
        self.finish(life)
    }
}

impl AdmittedSources {
    /// Only the opaque held-input value can request capture. Before the first
    /// byte read, validate every handle and aggregate the observed file sizes.
    /// No per-path partial result is returned, even if a final check fails.
    #[cfg_attr(not(test), expect(dead_code, reason = "no native source issuer yet"))]
    fn capture(mut self, cancel: &CancellationToken) -> Result<CapturedSources> {
        let life = Lifetime {
            owner: &self.owner,
            cancel,
            expires: self.expires,
        };
        life.current()?;
        let selected = self.selection.files();
        ensure!(
            !selected.is_empty()
                && selected.len() <= MAX_FILES
                && self.files.len() == selected.len()
                && self.selection.builtin_checks().is_empty()
                && selected.iter().all(|name| storage::safe_relative_name(name)
                    && !name.contains('/')
                    && !self.selection.is_new(name)
                    && !self.selection.can_delete(name)
                    && !self.selection.can_change_executable(name)),
            "source capture requires only an exact existing direct-leaf text selection"
        );
        let mut names = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut total = 0usize;
        for file in &self.files {
            ensure!(
                selected.binary_search(&file.name).is_ok()
                    && names.insert(file.name.as_str())
                    && ids.insert(file.admitted.identity),
                "source handle names or identities differ from the exact selection"
            );
            file.check(&life)?;
            ensure!(
                file.admitted.len <= MAX_FILE_BYTES,
                "source file byte bound"
            );
            total = total
                .checked_add(file.admitted.len)
                .context("source aggregate byte bound")?;
            ensure!(total <= MAX_TREE_BYTES, "source aggregate byte bound");
        }
        // Release borrowed manifest names before mutating file readers.
        drop(names);
        let mut captured = BTreeMap::new();
        for file in &mut self.files {
            let text = file.read_text(&life)?;
            captured.insert(
                file.name.clone(),
                CapturedText {
                    text,
                    executable: file.admitted.executable,
                },
            );
        }
        #[cfg(test)]
        if let Some(hook) = self.between_passes.take() {
            hook();
        }
        life.current()?;
        for file in &self.files {
            file.check(&life)?;
        }
        // The second pass consumes only one fixed-sized stack buffer; the
        // first-pass retained data never exceeds the aggregate byte bound.
        for file in &mut self.files {
            let prior = captured
                .get(&file.name)
                .context("missing first-pass text")?;
            file.compare_text(&prior.text, &life)?;
        }
        for file in &self.files {
            file.check(&life)?;
        }
        life.current()?;
        Ok(CapturedSources {
            owner: Arc::clone(&self.owner),
            files: captured,
        })
    }
}

#[cfg(test)]
mod tests;
