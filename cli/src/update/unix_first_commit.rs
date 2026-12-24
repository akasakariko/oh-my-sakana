//! Private cooperative first-publication experiment, reachable only in test
//! builds with caller-provided, independently verified artifact evidence.
//! No legacy/public installer, updater, or config-path routing calls it.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Point {
    Anchor,
    Receipt,
}

// A positive shared-lock observation is not an input. Reopen everything
// under the existing writer lock. For a present incumbent take its existing
// compatibility lock first, as preparation does. A future operational caller
// that already owns that guard must transfer it, not attempt a second flock.
pub(super) fn commit(
    install: &Dir,
    namespace_parent: &Dir,
    req: &Request<'_>,
    artifact: &Artifact<'_>,
    checkpoint: impl FnMut(Point) -> Result<()>,
) -> Result<Published> {
    commit_held(
        install,
        namespace_parent,
        req,
        artifact,
        None,
        || Ok(()),
        checkpoint,
    )
}

pub(super) fn commit_held(
    install: &Dir,
    namespace_parent: &Dir,
    req: &Request<'_>,
    artifact: &Artifact<'_>,
    held: Option<(&Snapshot, &crate::update::LocatedUpdate)>,
    validate_namespace: impl Fn() -> Result<()>,
    mut checkpoint: impl FnMut(Point) -> Result<()>,
) -> Result<Published> {
    validate_parent(install)?;
    validate_private(namespace_parent)?;
    validate_private(req.fresh_stage)?;
    check_request(req, artifact)?;
    let original = Observed::open(install)?;
    let _incumbent_lock = if let Some((snapshot, target)) = held {
        require_incumbent(
            snapshot,
            target,
            original.as_ref().context("lost incumbent")?,
        )?;
        None
    } else if let Some(old) = &original {
        ensure!(
            owned_std(&old.handle.metadata()?),
            "unconfirmed public image"
        );
        Some(lock_incumbent(old)?)
    } else {
        None
    };
    let state = private_child(install, STATE, false)?.context("missing existing state")?;
    let _writer = pin_existing_writer(&state)?;
    let (len, sha256) = artifact.member.parts();
    let hash = sha256
        .iter()
        .map(|v| format!("{v:02x}"))
        .collect::<String>();
    let validate = || -> Result<Evidence> {
        validate_namespace()?;
        ensure!(
            Observed::same(original.as_ref(), Observed::open(install)?.as_ref()),
            "public OMS changed"
        );
        let found = evidence(install, &state, req, Some((len, &hash)), |key| {
            private_child(namespace_parent, key, false)
        })?;
        if let Evidence::Pending(p) = &found {
            let dirs = [
                install,
                &state,
                namespace_parent,
                &p.receipts,
                req.fresh_stage,
                &p.intent,
            ];
            let mut ids = Vec::new();
            for d in dirs {
                let id = FileId::of(&d.dir_metadata()?);
                ensure!(!ids.contains(&id), "overlapping first-adoption directories");
                ids.push(id);
            }
        }
        Ok(found)
    };
    let Evidence::Pending(p) = validate()? else {
        return Ok(Published::Unchanged); // requested active bytes and bound receipt; no mutation
    };
    let layout = p.layout(&slots(&state)?, true)?;
    if layout == Layout::Empty {
        // No existing directory, even an empty one, is assumed to be ours.
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        state.create_dir_with("a", &builder)?;
        let a = private_child(&state, "a", false)?.context("lost new first slot")?;
        p.intent.hard_link("next", &a, &p.generation)?;
    }
    checkpoint(Point::Anchor)?;
    if layout != Layout::Bound {
        // Until canonical oms selects this generation, even a complete "a"
        // receipt is inactive. Any short/truncated record is left untouched
        // and cannot automatically resume; no rename over an existing name.
        let mut opts = OpenOptions::new();
        opts.write(true)
            .create_new(true)
            .follow(FollowSymlinks::No)
            .mode(0o600);
        let mut file = p.receipts.open_with("a", &opts)?;
        file.write_all(p.receipt.as_bytes())?;
        file.sync_all()?;
    }
    checkpoint(Point::Receipt)?;
    let Evidence::Pending(final_state) = validate()? else {
        anyhow::bail!("first adoption is no longer pending");
    };
    ensure!(
        p.next == final_state.next
            && p.generation == final_state.generation
            && final_state.layout(&slots(&state)?, false)? == Layout::Bound,
        "first adoption binding changed"
    );
    // Single commit point. The persistent A anchor is *not* a rename source.
    // No fallible checks after success; independent ordinary readers check
    // the result after we release the lock.
    final_state.intent.rename("next", install, BIN)?;
    Ok(Published::Replaced)
}
