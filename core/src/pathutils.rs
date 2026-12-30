//! Native-path helpers.
//!
//! The policy decides lexically, then asks where the filesystem would really
//! act. The helpers keep the platform's own path syntax, because a Windows
//! path carries a drive or UNC prefix and separates components with `\`.

mod checked_access;
#[cfg(target_os = "macos")]
pub(crate) use checked_access::diagnostic_mode_only;
pub mod checked_identity;
pub mod commit_gate;

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};

use crate::constants::policy::MAX_SYMLINK_HOPS;

/// `path` with `/` written as `\` on Windows. The module SDK spells every
/// path with `/`, and a verbatim path (`\\?\C:\dir`, what `canonicalize`
/// returns) only keeps its meaning with `\`: `//?/C:/dir` is a UNC share.
pub fn native_separators(path: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.replace('/', "\\"))
    } else {
        PathBuf::from(path)
    }
}

/// A single native file name, with neither separator allowed on any platform.
pub fn is_bare_file_name(name: &str) -> bool {
    if name.contains(['/', '\\']) {
        return false;
    }
    let mut parts = Path::new(name).components();
    matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    )
}

/// Resolve symlinks while preserving native path prefixes and non-existent trailing components.
///
/// A link target is walked as the system walks it: what it treats as a
/// directory, by a `..` or by ending in a separator or `.`, must be one, or
/// the link opens nothing. A `..` in `path` itself is taken lexically, so a
/// missing tail still resolves.
///
/// Return `None` if a symlink cannot be read or the hop cap is exceeded, so resolution fails closed.
pub fn resolve_symlinks(path: &Path) -> Option<PathBuf> {
    let mut hops = 0usize;
    // How many components at the front of the queue a link target supplied.
    let mut linked = 0usize;
    let mut resolved = PathBuf::new();
    let mut queue: VecDeque<_> = path
        .components()
        .map(|component| component.as_os_str().to_owned())
        .collect();
    while let Some(component) = queue.pop_front() {
        let from_link = linked > 0;
        linked = linked.saturating_sub(1);
        if component.is_empty() {
            // The end of a link target spelled as a directory.
            if !resolved.is_dir() {
                return None;
            }
            continue;
        }
        match Path::new(&component).components().next()? {
            Component::ParentDir => {
                // Nothing opens the directory a `..` leaves again, so the
                // system is asked here: it may exist and still refuse the
                // lookup. `is_dir` first, since Windows folds `dir\..`
                // before looking.
                let crossable =
                    || resolved.is_dir() && resolved.join(&component).metadata().is_ok();
                if from_link && !crossable() {
                    return None;
                }
                resolved.pop();
                continue;
            }
            Component::CurDir => continue,
            Component::Prefix(_) | Component::RootDir => {
                // Native push semantics preserve the drive for rooted link targets
                // and replace it when the target includes its own prefix.
                resolved.push(&component);
                continue;
            }
            Component::Normal(_) => {}
        }
        let candidate = resolved.join(&component);
        // A missing tail component is ordinary (the caller may be creating it).
        // Any other stat failure means the walk cannot tell a link from a
        // directory, so it fails closed instead of treating the entry as plain.
        let is_symlink = match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata.file_type().is_symlink(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(_) => return None,
        };
        if is_symlink {
            hops += 1;
            if hops > MAX_SYMLINK_HOPS {
                return None;
            }
            let target = std::fs::read_link(&candidate).ok()?;
            let queued = queue.len();
            if names_directory(&target) {
                queue.push_front(OsString::new());
            }
            for piece in target.components().rev() {
                queue.push_front(piece.as_os_str().to_owned());
            }
            linked += queue.len() - queued;
            continue;
        }
        resolved = candidate;
    }
    Some(resolved)
}

/// Whether `path` is spelled as only a directory can be: it ends in a
/// separator, `.` or `..` instead of in its file name.
fn names_directory(path: &Path) -> bool {
    let spelled = path.as_os_str().as_encoded_bytes();
    !path
        .file_name()
        .is_some_and(|name| spelled.ends_with(name.as_encoded_bytes()))
}

fn is_anchor(component: &Component) -> bool {
    matches!(component, Component::Prefix(_) | Component::RootDir)
}

/// The root a walk of `path` starts from: `/` on Unix, `C:\` or
/// `\\server\share\` on Windows.
pub fn anchor(path: &Path) -> PathBuf {
    path.components()
        .take_while(is_anchor)
        .map(Component::as_os_str)
        .collect()
}

/// Open the directory holding `rel` beneath `root` and return it with the
/// file name, following no symlink in any component of either path.
///
/// The walk starts at the path's own anchor, so the drive and UNC prefixes
/// survive rather than being flattened into a Unix-looking root. Every
/// component is opened with `O_NOFOLLOW` semantics, which closes the window
/// after [`resolve_symlinks`]: a component that became a symlink after the
/// policy check fails here instead of redirecting the caller. With `create`,
/// directories missing below `root` are made on the way.
pub fn open_parent_nofollow<'a>(
    root: &Path,
    rel: &'a Path,
    create: bool,
) -> io::Result<(Dir, &'a Path)> {
    let (parent, leaf) = rel
        .parent()
        .zip(rel.file_name())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path names no file"))?;
    let mut dir = Dir::open_ambient_dir(anchor(root), ambient_authority())?;
    for part in root.components().skip_while(is_anchor) {
        dir = dir.open_dir_nofollow(part)?;
    }
    for part in parent.components() {
        dir = match dir.open_dir_nofollow(part) {
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                match dir.create_dir(part) {
                    Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                        return Err(error)
                    }
                    _ => dir.open_dir_nofollow(part),
                }
            }
            opened => opened,
        }?;
    }
    Ok((dir, Path::new(leaf)))
}

/// Open a regular file for reading without following a symlink in any
/// component of `path`, the leaf included.
pub fn open_nofollow(path: &Path) -> io::Result<std::fs::File> {
    open_regular_nofollow(path, false)
}

/// Acquire the kernel's nontruncating write permission on the actual regular
/// file. A writable directory alone does not authorize a hashline edit.
pub fn open_edit_nofollow(path: &Path) -> io::Result<std::fs::File> {
    open_regular_nofollow(path, true)
}

fn open_regular_nofollow(path: &Path, write: bool) -> io::Result<std::fs::File> {
    let root = anchor(path);
    let rel = path.strip_prefix(&root).unwrap_or(path);
    let (dir, leaf) = open_parent_nofollow(&root, rel, false)?;
    open_regular_entry_nofollow(&dir, leaf, write)
}

/// Open the regular entry in an already pinned directory (for writer
/// observations). The leaf is never followed, including if it is replaced.
pub fn open_regular_entry_nofollow(
    dir: &Dir,
    leaf: &Path,
    write: bool,
) -> io::Result<std::fs::File> {
    let mut components = leaf.components();
    if !matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected one file entry",
        ));
    }
    let refused = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "only regular files can be read",
        )
    };
    let regular = |meta: cap_std::fs::Metadata| {
        if write && meta.permissions().readonly() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "target is read-only",
            ));
        }
        meta.is_file().then_some(()).ok_or_else(refused)
    };
    // Before the open: opening a FIFO wakes a waiting writer, and closing it
    // again breaks the writer's pipe.
    regular(dir.symlink_metadata(leaf)?)?;
    let mut options = OpenOptions::new();
    options.read(true).write(write).follow(FollowSymlinks::No);
    // The leaf can be replaced after that check: a FIFO with no writer would
    // block in open(2), and a tty would become the controlling terminal.
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK | libc::O_NOCTTY);
    let file = dir.open_with(leaf, &options)?;
    // Again on the handle, which is the file that was really opened.
    regular(file.metadata()?)?;
    Ok(file.into_std())
}

/// Atomic, permission-preserving write of `content` to `rel` within `dir`:
/// temp sibling, then rename over the target, carrying an existing file's
/// mode across so a `0755` script is not silently stripped to `0644`. Every
/// path is resolved from `dir`'s pinned inode, so the write cannot escape it.
pub fn write_atomic_in_dir(dir: &Dir, rel: &Path, content: &[u8]) -> io::Result<()> {
    if let Some(parent) = rel.parent() {
        if !parent.as_os_str().is_empty() {
            dir.create_dir_all(parent)?;
        }
    }
    let permissions = dir.metadata(rel).ok().map(|meta| meta.permissions());
    stage_and_publish(
        dir,
        rel,
        content,
        permissions,
        Publication::Uncoordinated,
        || Ok(()),
    )
}

/// Publish a confined native/Wasm file-tool write through the same directory
/// gate as a checked hashline edit. The caller has already pinned the parent.
pub fn write_policy_file(dir: &Dir, leaf: &Path, content: &[u8]) -> io::Result<()> {
    let permissions = dir.metadata(leaf).ok().map(|meta| meta.permissions());
    stage_and_publish(
        dir,
        leaf,
        content,
        permissions,
        Publication::Ordinary,
        || Ok(()),
    )
}

#[derive(Clone, Copy)]
pub enum Publication<'a> {
    Uncoordinated,
    Ordinary,
    Checked(&'a std::fs::File),
}

/// Stage the entire file before the final check. A refused commit gets the
/// same temp-file cleanup as a failed write or rename.
pub fn stage_and_publish<E, F>(
    dir: &Dir,
    rel: &Path,
    content: &[u8],
    permissions: Option<cap_std::fs::Permissions>,
    publication: Publication<'_>,
    check: F,
) -> Result<(), E>
where
    E: From<io::Error>,
    F: FnOnce() -> Result<(), E>,
{
    // For a checked edit, the stage name is part of the transaction too.
    // No cooperating writer may replace it while we fill it or clean it up.
    let _checked_gate = if matches!(publication, Publication::Checked(_)) {
        Some(commit_gate::Gate::acquire(
            dir,
            commit_gate::Operation::Checked,
        )?)
    } else {
        None
    };
    let tmp = temp_sibling_rel(rel);
    let options = atomic_temp_options(permissions.is_some());
    #[cfg(windows)]
    let options = {
        use cap_std::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
        let mut options = options;
        if matches!(publication, Publication::Checked(_)) {
            options.read(true).share_mode(FILE_SHARE_DELETE);
        }
        options
    };
    let mut file = dir.open_with(&tmp, &options)?;
    let write = || -> Result<(), E> {
        let access = if let Publication::Checked(original) = publication {
            let staged = file.try_clone()?.into_std();
            #[cfg(unix)]
            checked_access::require_private_stage(&staged)?;
            let initial = checked_access::inspect(original)?;
            if checked_access::inspect(&staged)? != initial {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "cannot preserve the original file owner or access permissions",
                )
                .into());
            }
            Some((original, staged, initial))
        } else {
            None
        };
        // Do not place any payload in a stage with unverified permissions.
        file.write_all(content)?;
        let _ordinary_gate = if matches!(publication, Publication::Ordinary) {
            Some(commit_gate::Gate::acquire(
                dir,
                commit_gate::Operation::Ordinary,
            )?)
        } else {
            None
        };
        check()?;
        if let Some((original, staged, initial)) = access {
            // Check the binding before restoring a potentially broader mode.
            require_stage_entry(dir, &tmp, &file)?;
            #[cfg(unix)]
            checked_access::require_private_stage(&staged)?;
            if checked_access::inspect(original)? != initial
                || checked_access::inspect(&staged)? != initial
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "file access permissions changed during edit",
                )
                .into());
            }
        }
        if let Some(permissions) = permissions {
            if matches!(publication, Publication::Checked(_)) {
                file.set_permissions(permissions.clone())?;
                if file.metadata()?.permissions() != permissions {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "checked edit could not restore the original file mode",
                    )
                    .into());
                }
            } else {
                file.set_permissions(permissions)?;
            }
        }
        // A Windows replacement shares DELETE only. Keep the handle through
        // publication (or cleanup) so unaccepted payloads cannot be opened
        // for reading across a failed check.
        if matches!(publication, Publication::Checked(_)) {
            require_stage_entry(dir, &tmp, &file)?;
        }
        Ok(dir.rename(&tmp, dir, rel)?)
    };
    if let Err(error) = write() {
        if matches!(publication, Publication::Checked(_)) {
            // Keep the refused payload out of a leftover temporary if directory
            // permissions changed and removing its name is no longer possible.
            let _ = file.set_len(0);
            remove_owned_stage(dir, &tmp, &file);
        } else {
            // Legacy writers do not require checked file IDs from their
            // filesystem. Preserve their existing best-effort temp cleanup.
            let _ = dir.remove_file(&tmp);
        }
        return Err(error);
    }
    Ok(())
}

// Never follow the final component. A path used for rename or cleanup must
// still be the sole directory entry for the regular file we created and hold.
fn require_stage_entry(dir: &Dir, name: &Path, file: &cap_std::fs::File) -> io::Result<()> {
    use cap_fs_ext::MetadataExt as _;
    let named = checked_identity::file_entry(dir, name, file)?;
    if named.nlink() == 1 && file.metadata()?.nlink() == 1 {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "staged file identity changed",
    ))
}

fn remove_owned_stage(dir: &Dir, name: &Path, file: &cap_std::fs::File) {
    if require_stage_entry(dir, name, file).is_ok() {
        let _ = dir.remove_file(name);
    }
}

fn atomic_temp_options(_replacing: bool) -> OpenOptions {
    let mut options = OpenOptions::new();
    // Exclusive, so a name planted at the temp path is refused, not written through.
    options.write(true).create_new(true);
    #[cfg(unix)]
    if _replacing {
        use cap_std::fs::OpenOptionsExt as _;

        // A replacement may contain private data. Write it with owner-only
        // permissions, then restore the destination's mode before renaming.
        options.mode(0o600);
    }
    options
}

/// A hidden temp path beside `rel`, sharing its parent so the rename is on
/// one filesystem. A random nonce keeps concurrent writers from colliding.
/// The name leaves `rel`'s out, so a target at the volume's name limit
/// still has a temp sibling.
fn temp_sibling_rel(rel: &Path) -> PathBuf {
    let nonce: u64 = rand::random();
    let tmp = format!(".sakana-{nonce:x}.tmp");
    match rel.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp),
        _ => PathBuf::from(tmp),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    #[test]
    fn bare_names_observe_platform_prefixes_and_both_separators() {
        assert!(is_bare_file_name("helper.exe"));
        for name in ["", ".", "..", "bin/file", r"bin\file", "helper/"] {
            assert!(!is_bare_file_name(name), "{name}");
        }
        assert_eq!(is_bare_file_name("C:helper"), !cfg!(windows));
    }

    #[test]
    fn hashline_off_preserves_ordinary_failure_cleanup() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = Dir::open_ambient_dir(temp.path(), ambient_authority())?;
        let target = Path::new("target");
        dir.write(target, b"original")?;
        for publication in [Publication::Uncoordinated, Publication::Ordinary] {
            let error = stage_and_publish(&dir, target, b"not accepted", None, publication, || {
                Err(io::Error::other("cancelled"))
            })
            .unwrap_err();
            assert_eq!(error.to_string(), "cancelled");
            assert_eq!(dir.read(target)?, b"original");
            assert_eq!(dir.entries()?.count(), 1);
        }
        Ok(())
    }

    #[test]
    fn hashline_stage_identity_and_cleanup_use_the_opened_file() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = Dir::open_ambient_dir(temp.path(), ambient_authority())?;
        let first = Path::new("first");
        let other = Path::new("other");
        dir.write(first, b"same")?;
        dir.write(other, b"same")?;
        let held = dir.open(first)?;
        require_stage_entry(&dir, first, &held)?;
        assert!(require_stage_entry(&dir, other, &held).is_err());
        remove_owned_stage(&dir, other, &held);
        assert_eq!(dir.read(other)?, b"same");
        remove_owned_stage(&dir, first, &held);
        // Windows can keep a deleted name pending until its last handle closes.
        drop(held);
        assert_eq!(
            dir.symlink_metadata(first).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        Ok(())
    }

    /// Resolve a temporary directory to the path its filesystem walk starts from.
    ///
    /// The walk never follows a component, so the platform's own aliases in the
    /// temp path (`/var -> /private/var` on macOS) must be gone before it runs.
    fn canonical_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        (dir, root)
    }

    /// Preserve the native root while normalizing a path that does not exist yet.
    #[test]
    fn resolve_symlinks_preserves_missing_tail() {
        let (_dir, root) = canonical_tempdir();
        assert_eq!(
            resolve_symlinks(&root.join("missing/./nested/../file.txt")),
            Some(root.join("missing/file.txt"))
        );
    }

    /// Preserve drive, UNC, and verbatim prefixes without turning them into Unix paths.
    #[cfg(windows)]
    #[test]
    fn resolve_symlinks_preserves_windows_prefixes() {
        for (input, expected) in [
            (r"C:\", r"C:\"),
            (r"C:\..\..", r"C:\"),
            (
                r"C:\__sakana_missing__\nested\..\file.txt",
                r"C:\__sakana_missing__\file.txt",
            ),
            (
                "C:/__sakana_missing__/nested/../file.txt",
                r"C:\__sakana_missing__\file.txt",
            ),
            (
                r"\\?\C:\__sakana_missing__\nested\..\file.txt",
                r"\\?\C:\__sakana_missing__\file.txt",
            ),
            (r"\\server\share\", r"\\server\share\"),
            (r"\\?\UNC\server\share\", r"\\?\UNC\server\share\"),
        ] {
            assert_eq!(
                resolve_symlinks(Path::new(input)),
                Some(PathBuf::from(expected)),
                "{input}"
            );
        }
    }

    /// Follow relative and absolute link chains before processing parent components.
    #[cfg(unix)]
    #[test]
    fn resolve_symlinks_follows_link_chains_before_parents() {
        let (_dir, root) = canonical_tempdir();
        std::fs::create_dir_all(root.join("real/nested")).unwrap();
        std::os::unix::fs::symlink("real/nested", root.join("relative")).unwrap();
        std::os::unix::fs::symlink(root.join("relative"), root.join("absolute")).unwrap();
        for link in ["relative", "absolute"] {
            assert_eq!(
                resolve_symlinks(&root.join(link).join("../missing/file.txt")),
                Some(root.join("real/missing/file.txt"))
            );
        }
        std::os::unix::fs::symlink("missing/target", root.join("dangling")).unwrap();
        assert_eq!(
            resolve_symlinks(&root.join("dangling/file.txt")),
            Some(root.join("missing/target/file.txt"))
        );
        // What a link target treats as a directory must be one, where the
        // target ends and not only where the walk does.
        for (link, target, path, expected) in [
            ("slash", "real/", "slash/file.txt", Some("real/file.txt")),
            ("dot", "real/.", "dot", Some("real")),
            ("up", "real/nested/..", "up/file.txt", Some("real/file.txt")),
            ("no-slash", "gone/", "no-slash/file.txt", None),
            ("no-dot", "gone/.", "no-dot", None),
            ("no-up", "gone/a/..", "no-up", None),
            ("past-missing", "gone/../file.txt", "past-missing", None),
        ] {
            std::os::unix::fs::symlink(target, root.join(link)).unwrap();
            let expected = expected.map(|rel| root.join(rel));
            assert_eq!(resolve_symlinks(&root.join(path)), expected, "{link}");
        }
    }

    /// Reject link chains beyond the hop cap without rejecting a chain exactly at the cap.
    #[cfg(unix)]
    #[test]
    fn resolve_symlinks_enforces_hop_cap() {
        let (_dir, root) = canonical_tempdir();
        for hop in 0..=MAX_SYMLINK_HOPS {
            std::os::unix::fs::symlink(
                format!("link-{}", hop + 1),
                root.join(format!("link-{hop}")),
            )
            .unwrap();
        }
        assert_eq!(resolve_symlinks(&root.join("link-0")), None);
        assert_eq!(
            resolve_symlinks(&root.join("link-1")),
            Some(root.join(format!("link-{}", MAX_SYMLINK_HOPS + 1)))
        );
    }

    /// Preserve filenames that cannot be represented as UTF-8.
    #[cfg(unix)]
    #[test]
    fn resolve_symlinks_preserves_non_utf8_names() {
        let (_dir, root) = canonical_tempdir();
        let path = root.join(std::ffi::OsStr::from_bytes(b"file-\xff.txt"));
        assert_eq!(resolve_symlinks(&path), Some(path));
    }

    /// A component the walk cannot stat is not assumed to be an ordinary one.
    /// `child` under a regular file fails with `ENOTDIR`, which is not a
    /// missing tail, so the answer is a refusal rather than a lexical path.
    #[test]
    fn resolve_symlinks_fails_closed_when_a_component_cannot_be_stat() {
        let (_dir, root) = canonical_tempdir();
        std::fs::write(root.join("file.txt"), "x").unwrap();

        assert_eq!(resolve_symlinks(&root.join("file.txt/child")), None);
        // A genuinely missing tail still resolves: callers create those.
        assert_eq!(
            resolve_symlinks(&root.join("missing/child")),
            Some(root.join("missing/child"))
        );
    }

    /// Read a regular file through the walk, drive prefix and separators intact.
    #[test]
    fn open_nofollow_reads_a_regular_file() {
        let (_dir, root) = canonical_tempdir();
        std::fs::write(root.join("note.txt"), "hello").unwrap();

        let mut file = open_nofollow(&root.join("note.txt")).unwrap();
        let mut content = String::new();
        file.read_to_string(&mut content).unwrap();
        assert_eq!(content, "hello");
    }

    /// Refuse a parent that is a symlink instead of walking through it.
    #[cfg(unix)]
    #[test]
    fn open_nofollow_refuses_symlinked_parents() {
        let (_dir, root) = canonical_tempdir();
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::write(root.join("real/note.txt"), "hello").unwrap();
        std::os::unix::fs::symlink("real", root.join("alias")).unwrap();

        assert!(open_nofollow(&root.join("alias/note.txt")).is_err());
    }

    /// Refuse a leaf that is a symlink, so a read cannot be redirected after the checks.
    #[cfg(unix)]
    #[test]
    fn open_nofollow_refuses_symlinked_leaves() {
        let (_dir, root) = canonical_tempdir();
        std::fs::write(root.join("note.txt"), "hello").unwrap();
        std::os::unix::fs::symlink("note.txt", root.join("link.txt")).unwrap();

        assert!(open_nofollow(&root.join("link.txt")).is_err());
    }

    /// The walk to a write's parent creates what is missing below the root and
    /// refuses a component that turned into a symlink after the policy check.
    #[cfg(unix)]
    #[test]
    fn open_parent_nofollow_creates_directories_and_refuses_symlinks() {
        let (_dir, root) = canonical_tempdir();
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::os::unix::fs::symlink("real", root.join("alias")).unwrap();

        let (dir, leaf) = open_parent_nofollow(&root, Path::new("a/b/c.txt"), true).unwrap();
        dir.write(leaf, "hi").unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("a/b/c.txt")).unwrap(),
            "hi"
        );

        assert!(open_parent_nofollow(&root, Path::new("missing/c.txt"), false).is_err());
        assert!(open_parent_nofollow(&root, Path::new("alias/c.txt"), true).is_err());
        assert!(open_parent_nofollow(&root.join("alias"), Path::new("c.txt"), true).is_err());
        assert!(open_parent_nofollow(&root, Path::new(""), true).is_err());
    }

    /// Missing parents are created, an existing mode survives the rewrite,
    /// and no temp file is left beside the target.
    #[cfg(unix)]
    #[test]
    fn write_atomic_in_dir_keeps_mode_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, root) = canonical_tempdir();
        let dir = Dir::open_ambient_dir(&root, ambient_authority()).unwrap();
        let script = root.join("a/b/run.sh");

        write_atomic_in_dir(&dir, Path::new("a/b/run.sh"), b"#!/bin/sh\nold\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_atomic_in_dir(&dir, Path::new("a/b/run.sh"), b"#!/bin/sh\nnew\n").unwrap();

        assert_eq!(
            std::fs::read_to_string(&script).unwrap(),
            "#!/bin/sh\nnew\n"
        );
        let mode = std::fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        let names: Vec<_> = std::fs::read_dir(root.join("a/b"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["run.sh"]);
    }

    /// A name at the volume's limit leaves no room for a temp name built on it.
    #[cfg(unix)]
    #[test]
    fn write_atomic_in_dir_takes_the_longest_file_name() {
        let (_dir, root) = canonical_tempdir();
        let dir = Dir::open_ambient_dir(&root, ambient_authority()).unwrap();
        let name = "a".repeat(255);
        write_atomic_in_dir(&dir, Path::new(&name), b"whole").unwrap();
        assert_eq!(std::fs::read(root.join(&name)).unwrap(), b"whole");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_temp_creation_is_private_only_for_replacements() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, root) = canonical_tempdir();
        let dir = Dir::open_ambient_dir(&root, ambient_authority()).unwrap();
        let mode_of = |name: &str| {
            std::fs::metadata(root.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };

        dir.open_with("replacement", &atomic_temp_options(true))
            .unwrap();
        assert_eq!(mode_of("replacement") & 0o077, 0);

        dir.open_with("new", &atomic_temp_options(false)).unwrap();
        std::fs::File::create(root.join("default")).unwrap();
        assert_eq!(mode_of("new"), mode_of("default"));
    }
}
