//! Host-only native check consent. A permit proves exactly what the user
//! approved; it is not a native process or OS isolation receipt. The release
//! has no trusted executable registry or exact check executor enrolled.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use cap_fs_ext::MetadataExt as _;
use cap_std::fs::{File, Metadata};
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

use super::{PrivateProjectWorktree, ProjectGate, MAX_FILES, MAX_TREE_BYTES};
use crate::session::client::{Conversation, NativeIdentityReadStart};

const MAX_EXECUTABLE_BYTES: u64 = 16 * 1024 * 1024;
pub(in crate::swarm) const APPROVAL_LIFETIME: Duration = Duration::from_secs(120);

/// Logical identity-read start, jointly ordered against the project owner
/// and ordinary session publication. It is not an OS I/O cancellation grant.
///
/// Neither lock spans a filesystem operation. A stale operation is refused
/// before starting; if revocation happens after this point, observations
/// stop the next operation and invalidate the result, but an in-flight
/// syscall may finish. Never use this as proof of zero physical bytes after
/// mid-read revocation or as a production registration/execution issuer.
struct IdentityReadGuard<'a> {
    owner: Arc<ProjectGate>,
    start: NativeIdentityReadStart,
    expires: Instant,
    cancel: Option<&'a CancellationToken>,
}

impl<'a> IdentityReadGuard<'a> {
    fn begin(
        tree: &PrivateProjectWorktree,
        conversation: &Conversation,
        expires: Instant,
        cancel: Option<&'a CancellationToken>,
    ) -> Result<Self> {
        ensure!(
            Instant::now() < expires && cancel.is_none_or(|token| !token.is_cancelled()),
            "native identity read cancelled or expired before start"
        );
        let (binding, session) = tree
            .origin
            .as_ref()
            .context("native identity read has no bound project session")?;
        ensure!(
            conversation.session_id() == session
                && conversation
                    .idle_scratch_binding()
                    .is_some_and(|now| binding.same_as(&now)),
            "native identity read session changed before start"
        );
        // Exact lock order matches the counted provider handoff. While the
        // owner is known live, the short publication gate checks the saved
        // mailbox/stamp and creates an opaque start ticket. No filesystem I/O.
        let live = tree.owner.live()?;
        ensure!(
            cancel.is_none_or(|token| !token.is_cancelled()),
            "native identity read cancelled before start"
        );
        let start = conversation
            .begin_native_identity_read(binding, expires, cancel)
            .context("native identity read session changed before start")?;
        drop(live);
        Ok(Self {
            owner: Arc::clone(&tree.owner),
            start,
            expires,
            cancel,
        })
    }

    fn check(&self) -> Result<()> {
        let _live = self.owner.live()?;
        ensure!(
            self.start.still_current()
                && Instant::now() < self.expires
                && self.cancel.is_none_or(|token| !token.is_cancelled()),
            "native identity read cancelled, expired or session changed"
        );
        Ok(())
    }

    fn open(&self, path: &Path) -> Result<File> {
        self.check()?;
        let file = File::from_std(crate::pathutils::open_nofollow(path)?);
        self.check()?;
        Ok(file)
    }

    fn metadata(&self, file: &File) -> Result<Metadata> {
        self.check()?;
        let metadata = file.metadata()?;
        self.check()?;
        Ok(metadata)
    }
}

fn check_executable_metadata(meta: &Metadata) -> Result<()> {
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.len() <= MAX_EXECUTABLE_BYTES,
        "registered check executable must be a bounded, single-link regular file"
    );
    #[cfg(target_os = "linux")]
    {
        use cap_std::fs::MetadataExt as U;
        // SAFETY: metadata-only effective user query.
        let uid = unsafe { libc::geteuid() };
        ensure!(
            (U::uid(meta) == 0 || U::uid(meta) == uid)
                && U::mode(meta) & 0o100 != 0
                && U::mode(meta) & 0o6022 == 0,
            "registered check executable has unsafe owner or mode"
        );
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    anyhow::bail!("native checker executable identity is not enrolled on this platform")
}

fn executable_identity(meta: &Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn executable_digest(file: &File, guard: &IdentityReadGuard<'_>) -> Result<String> {
    let before = guard.metadata(file)?;
    check_executable_metadata(&before)?;
    let mut read = file.take(MAX_EXECUTABLE_BYTES + 1);
    let mut hash = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 8192];
    loop {
        guard.check()?;
        let len = read.read(&mut buffer)?;
        guard.check()?;
        if len == 0 {
            break;
        }
        total += len as u64;
        ensure!(
            total <= MAX_EXECUTABLE_BYTES,
            "registered executable exceeded byte bound"
        );
        hash.update(&buffer[..len]);
    }
    let after = guard.metadata(read.get_ref())?;
    check_executable_metadata(&after)?;
    ensure!(
        total == before.len()
            && before.len() == after.len()
            && executable_identity(&before) == executable_identity(&after)
            && before.modified()? == after.modified()?,
        "registered executable changed while verifying bytes"
    );
    Ok(format!("{:x}", hash.finalize()))
}

/// Opaque fixed native recipe, issued only by a trusted native registry.
/// There is no release constructor: ordinary permissions, a planner's
/// command or an arbitrary path cannot become an enrolled checker.
pub struct NativeCheckRecipe {
    name: String,
    executable: PathBuf,
    arguments: Vec<String>,
}

impl NativeCheckRecipe {
    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::swarm) fn fixture(
        name: String,
        executable: PathBuf,
        arguments: Vec<String>,
    ) -> Self {
        Self {
            name,
            executable,
            arguments,
        }
    }

    fn validate_display(&self) -> Result<()> {
        ensure!(
            !self.name.is_empty()
                && self.name.len() <= 96
                && self.name.bytes().all(|b| (b' '..=b'~').contains(&b))
                && self.executable.is_absolute()
                && self.executable.to_str().is_some()
                && self.arguments.len() <= 32
                && self.arguments.iter().all(|argument| {
                    argument.len() <= 1024 && argument.bytes().all(|b| (b' '..=b'~').contains(&b))
                }),
            "fixed native check recipe is not bounded and exactly displayable"
        );
        Ok(())
    }
}

/// A separate native confirmation to bind an opaque trusted recipe to an
/// actual executable identity. Preparing it does not open the executable.
pub struct NativeCheckRegistrationOffer {
    pub(in crate::swarm) epoch: Arc<()>,
    owner: Arc<ProjectGate>,
    session: String,
    run: String,
    recipe: NativeCheckRecipe,
    expires_at: Instant,
    code: String,
}

impl NativeCheckRegistrationOffer {
    pub(in crate::swarm) fn bind(
        tree: &PrivateProjectWorktree,
        session: &str,
        recipe: NativeCheckRecipe,
        epoch: Arc<()>,
        code: String,
    ) -> Result<Self> {
        recipe.validate_display()?;
        let _live = tree.owner.live()?;
        Ok(Self {
            epoch,
            owner: Arc::clone(&tree.owner),
            session: session.to_owned(),
            run: tree.run_id().to_owned(),
            recipe,
            expires_at: Instant::now() + APPROVAL_LIFETIME,
            code,
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session
    }
    pub fn run_id(&self) -> &str {
        &self.run
    }
    pub fn name(&self) -> &str {
        &self.recipe.name
    }
    pub fn executable(&self) -> &Path {
        &self.recipe.executable
    }
    pub fn arguments(&self) -> &[String] {
        &self.recipe.arguments
    }
    pub fn expires_at(&self) -> Instant {
        self.expires_at
    }
    pub fn code(&self) -> &str {
        &self.code
    }

    pub(in crate::swarm) fn confirm(
        self,
        tree: &PrivateProjectWorktree,
        conversation: &Conversation,
        code: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<NativeCheckRegistration> {
        ensure!(
            Instant::now() < self.expires_at
                && self.code == code
                && self.session == conversation.session_id()
                && self.run == tree.run_id()
                && tree.owns_gate(&self.owner),
            "native check registration confirmation expired, changed or did not match"
        );
        let guard = IdentityReadGuard::begin(tree, conversation, self.expires_at, cancel)?;
        // Open only the fixed approved identity, not an arbitrary tool path.
        let held = guard.open(&self.recipe.executable)?;
        let digest = executable_digest(&held, &guard)?;
        self.finish_capture(held, digest, &guard)
    }

    fn finish_capture(
        self,
        held: File,
        digest: String,
        guard: &IdentityReadGuard<'_>,
    ) -> Result<NativeCheckRegistration> {
        guard.check()?;
        let registration = NativeCheckRegistration {
            owner: self.owner,
            session: self.session,
            run: self.run,
            recipe: self.recipe,
            held,
            digest,
        };
        // The bytes were just hashed on this held identity. Recheck the path
        // against its live handle without redundantly reading the contents.
        registration.verify_path_identity(guard)?;
        guard.check()?;
        Ok(registration)
    }
}

/// Host-confirmed executable identity, restricted to the same project run.
/// This is not an execution grant or proof of native sandbox availability.
pub struct NativeCheckRegistration {
    owner: Arc<ProjectGate>,
    session: String,
    run: String,
    recipe: NativeCheckRecipe,
    held: File,
    digest: String,
}

impl NativeCheckRegistration {
    fn verify_binding(&self, tree: &PrivateProjectWorktree, session: &str) -> Result<()> {
        ensure!(
            self.session == session && self.run == tree.run_id() && tree.owns_gate(&self.owner),
            "native executable registration belongs to another session or run"
        );
        drop(self.owner.live()?);
        Ok(())
    }

    fn verify_path_identity(&self, guard: &IdentityReadGuard<'_>) -> Result<()> {
        let held = guard.metadata(&self.held)?;
        check_executable_metadata(&held)?;
        let reopened = guard.open(&self.recipe.executable)?;
        let current = guard.metadata(&reopened)?;
        check_executable_metadata(&current)?;
        ensure!(
            executable_identity(&current) == executable_identity(&held),
            "registered executable path changed"
        );
        Ok(())
    }

    fn verify_identity(&self, guard: &IdentityReadGuard<'_>) -> Result<()> {
        self.recipe.validate_display()?;
        let held = guard.metadata(&self.held)?;
        check_executable_metadata(&held)?;
        let current = guard.open(&self.recipe.executable)?;
        let current_meta = guard.metadata(&current)?;
        check_executable_metadata(&current_meta)?;
        ensure!(
            executable_identity(&held) == executable_identity(&current_meta)
                && executable_digest(&current, guard)? == self.digest,
            "registered check executable identity or bytes changed"
        );
        self.verify_path_identity(guard)
    }
}

struct CheckStamp {
    owner: Arc<ProjectGate>,
    session: String,
    run: String,
    revision: u64,
    digest: String,
    source: Vec<String>,
    output_name: String,
    output: PathBuf,
    registration: NativeCheckRegistration,
}

impl CheckStamp {
    fn bind(
        tree: &PrivateProjectWorktree,
        conversation: &Conversation,
        registration: NativeCheckRegistration,
        expires: Instant,
        cancel: Option<&CancellationToken>,
    ) -> Result<Self> {
        let session = conversation.session_id();
        registration.verify_binding(tree, session)?;
        let guard = IdentityReadGuard::begin(tree, conversation, expires, cancel)?;
        guard.check()?;
        tree.disk.check(&tree.files)?;
        guard.check()?;
        registration.verify_identity(&guard)?;
        let (output_name, output) = tree.placement.reserve_check_output_name()?;
        guard.check()?;
        Ok(Self {
            owner: Arc::clone(&tree.owner),
            session: session.to_owned(),
            run: tree.run_id().to_owned(),
            revision: tree.revision(),
            digest: tree.tree_sha256(),
            source: tree.selected_files().map(str::to_owned).collect(),
            output_name,
            output,
            registration,
        })
    }

    fn check_current(
        &self,
        tree: &PrivateProjectWorktree,
        conversation: &Conversation,
        expires: Instant,
        cancel: Option<&CancellationToken>,
    ) -> Result<()> {
        let session = conversation.session_id();
        ensure!(
            self.session == session
                && tree.owns_gate(&self.owner)
                && tree.run_id() == self.run
                && tree.revision() == self.revision
                && tree.tree_sha256() == self.digest
                && tree
                    .selected_files()
                    .eq(self.source.iter().map(String::as_str)),
            "native check approval belongs to another session, run or private revision"
        );
        let guard = IdentityReadGuard::begin(tree, conversation, expires, cancel)?;
        guard.check()?;
        tree.disk.check(&tree.files)?;
        guard.check()?;
        self.registration.verify_binding(tree, session)?;
        self.registration.verify_identity(&guard)?;
        tree.placement
            .check_reserved_output(&self.output_name, &self.output)?;
        guard.check()
    }
}

/// Exact native approval metadata. The separate output path is only a
/// reservation; preparing an offer neither invokes nor creates a check.
pub struct NativeCheckOffer {
    pub(in crate::swarm) epoch: Arc<()>,
    stamp: CheckStamp,
    pub(in crate::swarm) expires_at: Instant,
    pub(in crate::swarm) code: String,
}

impl NativeCheckOffer {
    pub(in crate::swarm) fn bind(
        tree: &PrivateProjectWorktree,
        conversation: &Conversation,
        registration: NativeCheckRegistration,
        epoch: Arc<()>,
        code: String,
        cancel: Option<&CancellationToken>,
    ) -> Result<Self> {
        let expires_at = Instant::now() + APPROVAL_LIFETIME;
        let stamp = CheckStamp::bind(tree, conversation, registration, expires_at, cancel)?;
        Ok(Self {
            epoch,
            stamp,
            expires_at,
            code,
        })
    }

    pub fn session_id(&self) -> &str {
        &self.stamp.session
    }
    pub fn run_id(&self) -> &str {
        &self.stamp.run
    }
    pub fn revision(&self) -> u64 {
        self.stamp.revision
    }
    pub fn tree_sha256(&self) -> &str {
        &self.stamp.digest
    }
    pub fn source_files(&self) -> &[String] {
        &self.stamp.source
    }
    pub fn name(&self) -> &str {
        &self.stamp.registration.recipe.name
    }
    pub fn executable(&self) -> &Path {
        &self.stamp.registration.recipe.executable
    }
    pub fn executable_sha256(&self) -> &str {
        &self.stamp.registration.digest
    }
    pub fn arguments(&self) -> &[String] {
        &self.stamp.registration.recipe.arguments
    }
    pub fn output_directory(&self) -> &Path {
        &self.stamp.output
    }
    pub const fn max_output_files(&self) -> usize {
        MAX_FILES
    }
    pub const fn max_output_bytes(&self) -> usize {
        MAX_TREE_BYTES
    }
    pub const fn network_allowed(&self) -> bool {
        false
    }
    pub fn expires_at(&self) -> Instant {
        self.expires_at
    }
    pub fn code(&self) -> &str {
        &self.code
    }

    pub(in crate::swarm) fn confirm(
        self,
        tree: &PrivateProjectWorktree,
        conversation: &Conversation,
        epoch: Arc<()>,
        code: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<NativeCheckPermit> {
        ensure!(
            Instant::now() < self.expires_at && self.code == code,
            "native check confirmation expired or did not match"
        );
        self.stamp
            .check_current(tree, conversation, self.expires_at, cancel)?;
        let live = self.stamp.owner.live()?;
        ensure!(
            Instant::now() < self.expires_at && cancel.is_none_or(|token| !token.is_cancelled()),
            "native check confirmation expired or cancelled"
        );
        drop(live);
        Ok(NativeCheckPermit {
            epoch,
            stamp: self.stamp,
            expires_at: self.expires_at,
        })
    }
}

/// Non-cloneable one-use host consent for a particular private revision.
/// It does not prove any command has run and cannot produce a check receipt.
pub struct NativeCheckPermit {
    pub(in crate::swarm) epoch: Arc<()>,
    stamp: CheckStamp,
    expires_at: Instant,
}

impl NativeCheckPermit {
    pub(in crate::swarm) fn admit_once(
        self,
        tree: &PrivateProjectWorktree,
        conversation: &Conversation,
        cancel: &CancellationToken,
    ) -> Result<()> {
        ensure!(
            !cancel.is_cancelled() && Instant::now() < self.expires_at,
            "native check permit expired or cancelled"
        );
        self.stamp
            .check_current(tree, conversation, self.expires_at, Some(cancel))?;
        let _live = self.stamp.owner.live()?;
        ensure!(
            !cancel.is_cancelled() && Instant::now() < self.expires_at,
            "native check permit expired or cancelled"
        );
        // A distinct native issuer must still produce an actual restrictive
        // OS executor and joined command receipt. There is currently no such
        // issuer. This acceptance returns no executable or filesystem grant.
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
