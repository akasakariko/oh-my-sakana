//! Darwin's descriptor-bound permission view. Accept mode-only files, never
//! synthesize, strip or copy an ACL. This is also used on the empty staging
//! file, before giving it any payload that an inherited ACE might expose.
//! Reject attributes and forks that replacement would otherwise discard.
use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of, MaybeUninit};
use std::os::fd::{AsRawFd as _, RawFd};
use std::ptr;

// Darwin sys/stat.h: ATTR_CMNEXT_EXT_FLAGS includes EF_NO_XATTRS.
const EF_NO_XATTRS: u32 = 0x0000_0002;

#[derive(Eq, PartialEq)]
pub struct Access {
    owner: u32,
    group: u32,
    flags: u32,
    owner_uuid: [u8; 16],
    group_uuid: [u8; 16],
}

// getattrlist(2) packs selected attributes in bitmap order, aligned to four
// bytes (even off_t and uint64_t). The variable-length ACL itself is
// intentionally outside this buffer.
#[repr(C)]
#[derive(Default)]
struct Attributes {
    size: u32,
    owner: u32,
    group: u32,
    flags: u32,
    acl_offset: i32,
    acl_size: u32,
    owner_uuid: [u8; 16],
    group_uuid: [u8; 16],
    resource_length: [u8; 8],
    extended_flags: [u8; 8],
}

fn require_local_acl_semantics(fd: RawFd) -> io::Result<()> {
    let mut volume = MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: fd is borrowed for the call; volume holds a writable statfs.
    if unsafe { libc::fstatfs(fd, volume.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful fstatfs initialized the structure.
    let flags = unsafe { volume.assume_init() }.f_flags;
    // A 0600 staging mode is not evidence of privacy on a volume which
    // ignores ownership or defers authorization to a remote server.
    if flags & libc::MNT_LOCAL as u32 == 0
        || flags & libc::MNT_IGNORE_OWNERSHIP as u32 != 0
        // SAFETY: scalar queries on the same live descriptor.
        || unsafe { libc::fpathconf(fd, libc::_PC_EXTENDED_SECURITY_NP) } != 1
        || unsafe { libc::fpathconf(fd, libc::_PC_AUTH_OPAQUE_NP) } != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot verify local file ownership and ACL enforcement",
        ));
    }
    Ok(())
}

/// An installed compiler only needs immutability evidence, not a guarantee
/// that an editor could copy its resource fork or other read-only attributes.
pub(crate) fn diagnostic_mode_only(file: &File) -> io::Result<()> {
    let fd = file.as_raw_fd();
    require_local_acl_semantics(fd)?;
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_EXTENDED_SECURITY,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    // Darwin's fixed response is u32 length, signed relative offset, u32
    // acl length. Do not request ACL bytes, principal names or permissions.
    let mut answer = [0u32; 3];
    // SAFETY: one held descriptor and initialized request, writable 12-byte
    // aligned fixed response; no pointer from the response is dereferenced.
    if unsafe {
        libc::fgetattrlist(
            fd,
            ptr::from_mut(&mut request).cast(),
            answer.as_mut_ptr().cast(),
            size_of::<[u32; 3]>(),
            libc::FSOPT_REPORT_FULLSIZE,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if answer != [12, 8, 0] {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot verify mode-only installed resource",
        ));
    }
    Ok(())
}

pub fn inspect(file: &File) -> io::Result<Access> {
    let fd = file.as_raw_fd();
    require_local_acl_semantics(fd)?;

    // Darwin listxattr(2): the size-only query needs no allocation, names
    // or values. Include compression metadata even if normally hidden.
    // SAFETY: null buffer with size zero is explicitly supported.
    let names_size =
        unsafe { libc::flistxattr(fd, ptr::null_mut(), 0, libc::XATTR_SHOWCOMPRESSION) };
    if names_size < 0 {
        return Err(io::Error::last_os_error());
    }
    if names_size != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "checked edit does not preserve extended file attributes",
        ));
    }

    // Strict (all requested attrs required). In contrast, RETURNED_ATTRS
    // omits EXTENDED_SECURITY even on ordinary, ACL-free APFS files. With
    // active extended security, XNU's vnode_getattr / attr_pack_common
    // represent an absent ACL as a successful, *empty* attrreference. ACLs
    // (including an explicit empty ACL with flags) have a filesec header.
    // See XNU bsd/vfs/{kpi_vfs,vfs_attrlist}.c. No errno denotes absence.
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_OWNERID
            | libc::ATTR_CMN_GRPID
            | libc::ATTR_CMN_FLAGS
            | libc::ATTR_CMN_EXTENDED_SECURITY
            | libc::ATTR_CMN_UUID
            | libc::ATTR_CMN_GRPUUID,
        volattr: 0,
        dirattr: 0,
        fileattr: libc::ATTR_FILE_RSRCLENGTH,
        forkattr: libc::ATTR_CMNEXT_EXT_FLAGS,
    };
    let mut answer = Attributes::default();
    // SAFETY: the request and fixed-size reply are correctly aligned and
    // live for the call. We never dereference the kernel's ACL offset.
    if unsafe {
        libc::fgetattrlist(
            fd,
            ptr::from_mut(&mut request).cast(),
            ptr::from_mut(&mut answer).cast(),
            size_of::<Attributes>(),
            libc::FSOPT_REPORT_FULLSIZE | libc::FSOPT_ATTR_CMN_EXTENDED,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if answer.acl_size != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "checked edit does not preserve extended file ACLs",
        ));
    }
    let end_offset = size_of::<Attributes>() - offset_of!(Attributes, acl_offset);
    if answer.size as usize != size_of::<Attributes>()
        || usize::try_from(answer.acl_offset) != Ok(end_offset)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete file access attributes",
        ));
    }
    if i64::from_ne_bytes(answer.resource_length) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "checked edit does not preserve resource forks",
        ));
    }
    // listxattr only enumerates accessible attributes. Require positive
    // evidence that none exist, including those hidden from this process.
    // A missing/unsupported flag never counts as evidence of an empty list.
    if u64::from_ne_bytes(answer.extended_flags) & u64::from(EF_NO_XATTRS) == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot verify absence of extended file attributes",
        ));
    }
    Ok(Access {
        owner: answer.owner,
        group: answer.group,
        flags: answer.flags,
        owner_uuid: answer.owner_uuid,
        group_uuid: answer.group_uuid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::process::Command;

    fn chmod(options: &[&str], path: &Path) {
        assert!(Command::new("/bin/chmod")
            .args(options)
            .arg(path)
            .status()
            .expect("macOS chmod")
            .success());
    }

    #[test]
    fn hashline_macos_plain_permissions_and_explicit_acl() {
        let dir = tempfile::tempdir().unwrap();
        chmod(&["-N"], dir.path());
        let source = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        let staged = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        let ordinary = inspect(source.as_file()).expect("ordinary APFS file");
        assert!(ordinary == inspect(staged.as_file()).unwrap());

        chmod(&["+a", "group:everyone allow readattr"], source.path());
        assert_eq!(
            inspect(source.as_file())
                .err()
                .expect("explicit ACL")
                .kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn hashline_macos_inherited_acl_refused_on_empty_stage() {
        let dir = tempfile::tempdir().unwrap();
        chmod(&["-N"], dir.path());
        chmod(
            &["+a", "group:everyone allow read,file_inherit"],
            dir.path(),
        );
        let staged = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        let metadata = staged.as_file().metadata().unwrap();
        assert_eq!(metadata.len(), 0);
        assert_eq!(metadata.permissions().mode() & 0o077, 0);
        assert_eq!(
            inspect(staged.as_file())
                .err()
                .expect("inherited ACL")
                .kind(),
            io::ErrorKind::Unsupported
        );
    }

    // The private project tree uses these same native, handle-relative
    // Unix creation primitives. These tests qualify only their Mac behaviour;
    // they do not enroll project storage or change the swarm platform gate.
    fn private_directory(parent: &cap_std::fs::Dir, leaf: &str) -> cap_std::fs::Dir {
        use cap_fs_ext::DirExt as _;
        use cap_std::fs::{DirBuilder, DirBuilderExt as _, MetadataExt as U};
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        parent.create_dir_with(leaf, &builder).unwrap();
        let directory = parent.open_dir_nofollow(leaf).unwrap();
        let meta = directory.dir_metadata().unwrap();
        // SAFETY: scalar process identity query, no pointers.
        assert_eq!(U::uid(&meta), unsafe { libc::geteuid() });
        assert_eq!(U::mode(&meta) & 0o7777, 0o700);
        directory
    }

    fn private_file(parent: &cap_std::fs::Dir, leaf: &str) -> io::Result<File> {
        use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};
        use cap_std::fs::{OpenOptions, OpenOptionsExt as _};
        use std::os::unix::fs::MetadataExt as _;
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .follow(FollowSymlinks::No);
        let file = parent.open_with(leaf, &options)?.into_std();
        let meta = file.metadata()?;
        // SAFETY: scalar process identity query, no pointers.
        assert_eq!(meta.uid(), unsafe { libc::geteuid() });
        assert_eq!(meta.mode() & 0o7777, 0o600);
        assert!(meta.is_file());
        assert_eq!((meta.nlink(), meta.len()), (1, 0));
        Ok(file)
    }

    // Independent test-only Darwin directory capability probe. The existing
    // file inspector also requests data/resource-fork attributes and is not a
    // directory inspector. Never use this probe as project-runtime authority.
    fn directory_acl_size(directory: &cap_std::fs::Dir) -> u32 {
        #[repr(C)]
        #[derive(Default)]
        struct Reply {
            size: u32,
            acl_offset: i32,
            acl_size: u32,
        }

        let fd = directory.as_raw_fd();
        require_local_acl_semantics(fd).expect("local ownership and ACL enforcement");
        let mut request = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: libc::ATTR_CMN_EXTENDED_SECURITY,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        };
        let mut reply = Reply::default();
        // SAFETY: fixed aligned reply and request are live for this metadata
        // query on our own fixture directory; never dereference the offset.
        assert_eq!(
            unsafe {
                libc::fgetattrlist(
                    fd,
                    ptr::from_mut(&mut request).cast(),
                    ptr::from_mut(&mut reply).cast(),
                    size_of::<Reply>(),
                    libc::FSOPT_REPORT_FULLSIZE,
                )
            },
            0,
            "{}",
            io::Error::last_os_error()
        );
        let end_offset = size_of::<Reply>() - offset_of!(Reply, acl_offset);
        assert_eq!(usize::try_from(reply.acl_offset), Ok(end_offset));
        if reply.acl_size == 0 {
            assert_eq!(reply.size as usize, size_of::<Reply>());
        } else {
            assert!(reply.size as usize >= size_of::<Reply>() + reply.acl_size as usize);
        }
        reply.acl_size
    }

    #[test]
    fn hashline_macos_shared_private_storage_handles() {
        use cap_fs_ext::DirExt as _;
        use std::os::unix::fs::{symlink, MetadataExt as _};
        let fixture = tempfile::tempdir().unwrap();
        chmod(&["-N"], fixture.path());
        let root = std::fs::canonicalize(fixture.path()).unwrap();
        let parent =
            cap_std::fs::Dir::open_ambient_dir(&root, cap_std::ambient_authority()).unwrap();
        let first = private_directory(&parent, "revision-one");
        assert_eq!(directory_acl_size(&first), 0);
        let mut file = private_file(&first, "source.txt").unwrap();
        let meta = file.metadata().unwrap();
        // SAFETY: scalar process identity query, no pointers.
        assert_eq!(meta.uid(), unsafe { libc::geteuid() });
        assert_eq!(meta.mode() & 0o7777, 0o600);
        assert!(meta.is_file());
        assert_eq!((meta.nlink(), meta.len()), (1, 0));
        let identity = (meta.dev(), meta.ino());
        assert_ne!(identity.1, 0);
        super::super::require_private_stage(&file).unwrap();
        let access = inspect(&file).expect("empty ACL-free stage");
        assert_eq!(
            private_file(&first, "source.txt").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        file.write_all(b"synthetic source").unwrap();
        let live = root.join("revision-one/source.txt");
        let reopened = crate::pathutils::open_nofollow(&live).unwrap();
        let meta = reopened.metadata().unwrap();
        assert_eq!((meta.dev(), meta.ino()), identity);
        assert!(access == inspect(&reopened).unwrap());

        // All link targets stay within this test. Check read-only no-follow
        // separately from create-new, which alone would refuse collisions.
        symlink("source.txt", root.join("revision-one/link.txt")).unwrap();
        assert!(crate::pathutils::open_nofollow(&root.join("revision-one/link.txt")).is_err());
        symlink("revision-one", root.join("dir-link")).unwrap();
        assert!(parent.open_dir_nofollow("dir-link").is_err());
        assert!(crate::pathutils::open_nofollow(&root.join("dir-link/source.txt")).is_err());

        let hardlink = root.join("revision-one/hardlink.txt");
        std::fs::hard_link(&live, &hardlink).unwrap();
        assert_eq!(file.metadata().unwrap().nlink(), 2);
        std::fs::remove_file(hardlink).unwrap();
        assert_eq!(file.metadata().unwrap().nlink(), 1);

        let next = private_directory(&parent, "revision-two");
        assert_eq!(directory_acl_size(&next), 0);
        let mut replacement = private_file(&next, "source.txt").unwrap();
        assert!(access == inspect(&replacement).unwrap());
        replacement.write_all(b"synthetic revision").unwrap();
        let new_meta = replacement.metadata().unwrap();
        assert_ne!((new_meta.dev(), new_meta.ino()), identity);

        // Move only the fixture's existing name; held handles must continue
        // referring to the first object, not its independent replacement.
        parent.rename("revision-one", &parent, "retained").unwrap();
        parent
            .rename("revision-two", &parent, "revision-one")
            .unwrap();
        let old_meta = file.metadata().unwrap();
        assert_eq!((old_meta.dev(), old_meta.ino()), identity);
        let retained = crate::pathutils::open_nofollow(&root.join("retained/source.txt")).unwrap();
        let meta = retained.metadata().unwrap();
        assert_eq!((meta.dev(), meta.ino()), identity);
        let active = crate::pathutils::open_nofollow(&live).unwrap();
        let meta = active.metadata().unwrap();
        assert_eq!((meta.dev(), meta.ino()), (new_meta.dev(), new_meta.ino()));
        assert_eq!(
            std::fs::read(root.join("retained/source.txt")).unwrap(),
            b"synthetic source"
        );
        assert_eq!(std::fs::read(&live).unwrap(), b"synthetic revision");
    }

    #[test]
    fn hashline_macos_shared_private_storage_inherited_acl() {
        let fixture = tempfile::tempdir().unwrap();
        chmod(&["-N"], fixture.path());
        let root = cap_std::fs::Dir::open_ambient_dir(fixture.path(), cap_std::ambient_authority())
            .unwrap();
        let stage = private_directory(&root, "stage");
        assert_eq!(directory_acl_size(&stage), 0);
        // Mark only our empty fixture with a metadata-read ACE. Even though
        // its Unix mode remains 0700, explicit ACL metadata is not absent.
        chmod(
            &[
                "+a",
                "group:everyone allow readattr,file_inherit,directory_inherit",
            ],
            &fixture.path().join("stage"),
        );
        assert_ne!(directory_acl_size(&stage), 0);
        let inherited = private_directory(&stage, "child");
        assert_ne!(directory_acl_size(&inherited), 0);
        let file = private_file(&inherited, "empty.txt").unwrap();
        assert_eq!(file.metadata().unwrap().len(), 0);
        super::super::require_private_stage(&file).unwrap();
        assert_eq!(
            inspect(&file).err().expect("inherited ACL").kind(),
            io::ErrorKind::Unsupported
        );
        // An ACL-bearing fixture is used for metadata only, never payload.
        assert_eq!(file.metadata().unwrap().len(), 0);
    }

    #[test]
    fn hashline_macos_extended_attribute_and_resource_fork_refusal() {
        let dir = tempfile::tempdir().unwrap();
        chmod(&["-N"], dir.path());
        for name in [c"com.apple.TextEncoding", c"com.apple.ResourceFork"] {
            let mut source = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            source.write_all(b"ordinary data fork").unwrap();
            let mode = source.as_file().metadata().unwrap().permissions().mode();
            let ordinary = inspect(source.as_file()).expect("ordinary APFS data fork");
            assert!(ordinary == inspect(source.as_file()).unwrap());

            let data: &[u8] = if name == c"com.apple.TextEncoding" {
                b"utf-8;134217984"
            } else {
                b"test resource fork contents"
            };
            set_test_attribute(source.as_file(), name, data);
            assert_eq!(
                inspect(source.as_file())
                    .err()
                    .expect("custom metadata")
                    .kind(),
                io::ErrorKind::Unsupported
            );
            // Check the real publisher as well as the descriptor inspector.
            // Refusal must leave the old file (including its metadata) and
            // remove the temporary sibling, rather than silently replacing it.
            let directory =
                cap_std::fs::Dir::open_ambient_dir(dir.path(), cap_std::ambient_authority())
                    .unwrap();
            let leaf = Path::new(source.path().file_name().unwrap());
            let permissions = directory.metadata(leaf).unwrap().permissions();
            let result: io::Result<()> = crate::pathutils::stage_and_publish(
                &directory,
                leaf,
                b"replacement bytes",
                Some(permissions),
                crate::pathutils::Publication::Checked(source.as_file()),
                || Ok(()),
            );
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Unsupported);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
            assert_eq!(std::fs::read(source.path()).unwrap(), b"ordinary data fork");
            assert_eq!(
                source.as_file().metadata().unwrap().permissions().mode(),
                mode
            );
            assert_test_attribute(source.as_file(), name, data);
        }
    }

    fn set_test_attribute(file: &File, name: &CStr, data: &[u8]) {
        // SAFETY: descriptor, NUL-terminated name and initialized bytes are
        // live for the call. Only the temporary test fixture is modified.
        assert_eq!(
            unsafe {
                libc::fsetxattr(
                    file.as_raw_fd(),
                    name.as_ptr(),
                    data.as_ptr().cast(),
                    data.len(),
                    0,
                    0,
                )
            },
            0,
            "{}",
            io::Error::last_os_error()
        );
    }

    fn assert_test_attribute(file: &File, name: &CStr, expected: &[u8]) {
        assert!(expected.len() < 64);
        let mut found = [0u8; 64];
        // SAFETY: descriptor, NUL-terminated name and writable output buffer
        // are live for the call. Reads only this test's own fixed fixture.
        let result = unsafe {
            libc::fgetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                found.as_mut_ptr().cast(),
                found.len(),
                0,
                0,
            )
        };
        assert_eq!(usize::try_from(result), Ok(expected.len()));
        assert_eq!(&found[..expected.len()], expected);
    }
}
