//! Readonly source import into an already authorized private broker. SQL
//! acceptance and retirement share the same order. Import slots are not edit
//! slots and cannot obtain a broker write lease.

use super::{
    params, Arc, Authority, Failure, OwnerRun, PrivateWorkspaceRun, Result, Revision, MAX_BYTES,
    MAX_FILES, MAX_REVISIONS,
};
use crate::session::client::IdleScratchBinding;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS committed_source_import(
    run_id INTEGER PRIMARY KEY REFERENCES run(id),
    epoch INTEGER NOT NULL CHECK(epoch>0),
    base_revision INTEGER NOT NULL CHECK(base_revision>=0),
    accepted_revision INTEGER NOT NULL CHECK(accepted_revision=base_revision+1),
    commit_oid TEXT NOT NULL CHECK(length(commit_oid)=40)
);
CREATE TABLE IF NOT EXISTS committed_source_body(
    run_id INTEGER NOT NULL REFERENCES committed_source_import(run_id),
    ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 1 AND 4),
    logical_name TEXT NOT NULL CHECK(length(logical_name) BETWEEN 1 AND 240),
    blob_oid TEXT NOT NULL CHECK(length(blob_oid)=40),
    body BLOB NOT NULL CHECK(length(body)<=16384),
    PRIMARY KEY(run_id,ordinal), UNIQUE(run_id,logical_name COLLATE NOCASE)
);";

pub(super) struct SourceImportOrigin {
    host: Arc<()>,
    binding: IdleScratchBinding,
}

/// Immutable comparison token; no transport, DB handle or editable file ID.
pub(in crate::swarm) struct SourceImportTarget {
    owner: Arc<OwnerRun>,
    base: Revision,
}

impl SourceImportTarget {
    pub(in crate::swarm) fn revision(&self) -> i64 {
        self.base.number
    }

    pub(in crate::swarm) fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner) && self.base == other.base
    }
}

#[allow(
    clippy::multiple_inherent_impl,
    reason = "keep the feature-specific source types and admission methods in their private module"
)]
impl PrivateWorkspaceRun {
    pub(in crate::swarm) fn bind_import_origin(
        &mut self,
        host: Arc<()>,
        binding: IdleScratchBinding,
    ) {
        self.import_origin = Some(SourceImportOrigin { host, binding });
    }

    pub(in crate::swarm) fn import_target(
        &self,
        host: &Arc<()>,
        current: &IdleScratchBinding,
    ) -> anyhow::Result<SourceImportTarget> {
        self.read_import_target(host, current)
            .map_err(|_| anyhow::anyhow!("private source destination is unavailable"))
    }

    fn read_import_target(
        &self,
        host: &Arc<()>,
        current: &IdleScratchBinding,
    ) -> Result<SourceImportTarget> {
        if self.retirement.is_some() || self.revoked {
            return Err(Failure::Stopped);
        }
        let origin = self.import_origin.as_ref().ok_or(Failure::Denied)?;
        if !Arc::ptr_eq(host, &origin.host) || !current.same_as(&origin.binding) {
            return Err(Failure::WrongAuthority);
        }
        let authority = self.store.lock().map_err(|_| Failure::Database)?;
        authority.own(self.owner.run)?;
        let base = Authority::live(&authority.db, self.owner.run, self.owner.epoch)?;
        // One import per already approved scratch run. Future editing of
        // imported data requires a different authority, not a second import.
        if base != self.base {
            return Err(Failure::StaleRevision);
        }
        let target = SourceImportTarget {
            owner: Arc::clone(&self.owner),
            base,
        };
        drop(authority);
        Ok(target)
    }

    pub(in crate::swarm) fn accept_checked_import(
        &self,
        target: &SourceImportTarget,
        commit: &str,
        files: &[(&str, &str, &[u8])],
        cancel: &CancellationToken,
        expires: Instant,
    ) -> anyhow::Result<i64> {
        self.accept_import(target, commit, files, cancel, expires)
            .map_err(|_| anyhow::anyhow!("private source import was not confirmed"))
    }

    /// Only synthetic Core fixtures may seed readonly rows without processing
    /// a real host-verified Git handoff. Uses the same private SQL acceptance.
    #[cfg(test)]
    pub(super) fn seed_participant_fixture(
        &self,
        files: &[(&str, &str, &[u8])],
        cancel: &CancellationToken,
    ) -> Result<i64> {
        let target = SourceImportTarget {
            owner: Arc::clone(&self.owner),
            base: self.base,
        };
        self.accept_import(
            &target,
            "abc0000000000000000000000000000000000000",
            files,
            cancel,
            Instant::now() + std::time::Duration::from_secs(30),
        )
    }

    fn accept_import(
        &self,
        target: &SourceImportTarget,
        commit: &str,
        files: &[(&str, &str, &[u8])],
        cancel: &CancellationToken,
        expires: Instant,
    ) -> Result<i64> {
        if !Arc::ptr_eq(&target.owner, &self.owner) || target.base != self.base {
            return Err(Failure::WrongAuthority);
        }
        if files.is_empty()
            || files.len() > MAX_FILES
            || files.iter().any(|(name, oid, body)| {
                name.is_empty() || name.len() > 240 || oid.len() != 40 || body.len() > MAX_BYTES
            })
        {
            return Err(Failure::Limit);
        }
        if cancel.is_cancelled()
            || self.retirement.is_some()
            || self.revoked
            || Instant::now() >= expires
        {
            return Err(Failure::Stopped);
        }
        let mut authority = self.store.lock().map_err(|_| Failure::Database)?;
        authority.own(self.owner.run)?;
        let tx = authority.writer()?;
        Authority::owner_at(&tx, &self.owner, target.base)?;
        let base = target.base;
        if base.number >= MAX_REVISIONS {
            return Err(Failure::Limit);
        }
        let next = base.number + 1;
        tx.execute(
            "INSERT INTO committed_source_import(run_id,epoch,base_revision,accepted_revision,commit_oid)
             VALUES(?1,?2,?3,?4,?5)",
            params![base.run.row, base.epoch, base.number, next, commit],
        )?;
        for (index, (name, blob, body)) in files.iter().enumerate() {
            tx.execute(
                "INSERT INTO committed_source_body(run_id,ordinal,logical_name,blob_oid,body)
                 VALUES(?1,?2,?3,?4,?5)",
                params![base.run.row, (index + 1) as i64, name, blob, body],
            )?;
        }
        let copied = tx.execute(
            "INSERT INTO source(run_id,revision,slot,version,body)
             SELECT run_id,?3,slot,version,body FROM source WHERE run_id=?1 AND revision=?2",
            params![base.run.row, base.number, next],
        )?;
        if copied != self.files.len() {
            return Err(Failure::Scope);
        }
        let committed = tx.execute(
            "UPDATE run SET revision=?4 WHERE id=?1 AND epoch=?2 AND revision=?3 AND active=1",
            params![base.run.row, base.epoch, base.number, next],
        )?;
        if committed != 1 {
            return Err(Failure::StaleRevision);
        }
        {
            let mut rows = tx.prepare(
                "SELECT logical_name,blob_oid,body FROM committed_source_body
                 WHERE run_id=?1 ORDER BY ordinal",
            )?;
            let mut rows = rows.query([base.run.row])?;
            for (name, blob, bytes) in files {
                let row = rows.next()?.ok_or(Failure::Database)?;
                if row.get_ref(0)?.as_str().ok() != Some(name)
                    || row.get_ref(1)?.as_str().ok() != Some(blob)
                    || row.get_ref(2)?.as_blob().ok() != Some(bytes)
                {
                    return Err(Failure::IntentMismatch);
                }
            }
            if rows.next()?.is_some() {
                return Err(Failure::IntentMismatch);
            }
        }
        if cancel.is_cancelled()
            || self.retirement.is_some()
            || self.revoked
            || Instant::now() >= expires
        {
            return Err(Failure::Stopped);
        }
        tx.commit()?;
        drop(authority);
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::sqlite_authority::{FileKey, OwnerApproval, SCRATCH_CONTENTS};
    use rusqlite::Connection;
    use std::sync::Mutex;

    #[tokio::test]
    async fn source_import_readback_is_exact_readonly_and_ordered_with_retirement() {
        let id = [4; 16];
        let mut creator =
            Authority::initialize(Connection::open_in_memory().unwrap(), Some(id)).unwrap();
        let (owner, base, files) = creator
            .create(Some(OwnerApproval {
                destination: id,
                initial: vec![SCRATCH_CONTENTS.as_bytes().to_vec()],
            }))
            .unwrap();
        let mut run = PrivateWorkspaceRun {
            store: Arc::new(Mutex::new(creator)),
            owner: Arc::new(owner),
            retirement: None,
            revoked: false,
            base,
            files,
            import_origin: None,
        };
        let target = SourceImportTarget {
            owner: Arc::clone(&run.owner),
            base,
        };
        let commit = "abc0000000000000000000000000000000000000";
        let one = "abc0000000000000000000000000000000000001";
        let two = "abc0000000000000000000000000000000000002";
        let bytes = "ordinary 日本語\r\n".as_bytes();
        let bundle = [
            ("source.txt", one, bytes),
            ("source.rs", two, b"ordinary source\n".as_slice()),
        ];
        let token = CancellationToken::new();
        let expires = Instant::now() + std::time::Duration::from_secs(10);
        assert!(matches!(
            run.accept_import(&target, commit, &bundle, &token, Instant::now()),
            Err(Failure::Stopped)
        ));
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            run.accept_import(&target, commit, &bundle, &cancelled, expires),
            Err(Failure::Stopped)
        ));
        assert_eq!(
            run.accept_import(&target, commit, &bundle, &token, expires)
                .unwrap(),
            1
        );
        {
            let mut store = run.store.lock().unwrap();
            let current = Authority::live(&store.db, run.owner.run, run.owner.epoch).unwrap();
            let content: (String, String, Vec<u8>) = store.db.query_row(
                "SELECT logical_name,blob_oid,body FROM committed_source_body WHERE run_id=?1 AND ordinal=1",
                [run.owner.run.row], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ).unwrap();
            assert_eq!(content, ("source.txt".into(), one.into(), bytes.to_vec()));
            let metadata: (String, i64, i64) = store.db.query_row(
                "SELECT commit_oid,base_revision,accepted_revision FROM committed_source_import WHERE run_id=?1",
                [run.owner.run.row], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ).unwrap();
            assert_eq!(metadata, (commit.into(), 0, 1));
            let seed: Vec<u8> = store
                .db
                .query_row(
                    "SELECT body FROM source WHERE run_id=?1 AND revision=?2 AND slot=1",
                    params![run.owner.run.row, current.number],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(seed, SCRATCH_CONTENTS.as_bytes());
            assert!(matches!(
                store.issue(
                    &run.owner,
                    current,
                    &[FileKey {
                        run: run.owner.run,
                        slot: 2
                    }]
                ),
                Err(Failure::Scope)
            ));
            drop(store);
        }
        assert!(matches!(
            run.accept_import(&target, commit, &bundle, &token, expires),
            Err(Failure::StaleRevision)
        ));
        run.retire().await.unwrap();
        assert!(matches!(
            run.accept_import(&target, commit, &bundle, &token, expires),
            Err(Failure::Stopped)
        ));
    }
}
