//! Standalone Windows x64 witness for the exact scratch Windows leaf.
//! rustc --edition 2024 absolute_native.rs -o absolute-native.exe
//! No user inputs, installed executables, network, ACLs, or workflow changes.
mod windows_absolute_leaf;

#[cfg(all(windows, target_arch = "x86_64"))]
mod native {
    use crate::windows_absolute_leaf::amd64::{self, Exclusive, Refusal};
    use std::ffi::c_void;
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, ErrorKind};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const DELETE: u32 = 0x0001_0000;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const SHARE_ALL: u32 = 7;
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ID_INFO_CLASS: i32 = 18;
    const OLD_BYTES: &[u8] = b"old synthetic nightly";
    const STAGE_BYTES: &[u8] = b"new synthetic stable";
    const DECOY_BYTES: &[u8] = b"cwd/source-dir decoy must not be touched";

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn IsWow64Process2(
            h: *mut c_void,
            process_machine: *mut u16,
            native_machine: *mut u16,
        ) -> i32;
        fn GetVolumePathNameW(path: *const u16, volume_root: *mut u16, size: u32) -> i32;
        fn GetVolumeInformationW(
            volume_root: *const u16,
            volume_name: *mut u16,
            volume_name_size: u32,
            serial: *mut u32,
            max_name: *mut u32,
            flags: *mut u32,
            file_system_name: *mut u16,
            file_system_name_size: u32,
        ) -> i32;
        fn GetDriveTypeW(volume_root: *const u16) -> u32;
        fn GetFileInformationByHandleEx(
            handle: *mut c_void,
            class: i32,
            out: *mut c_void,
            size: u32,
        ) -> i32;
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct ObjectId {
        volume: u64,
        file_id: [u8; 16],
    }

    fn observe<T>(step: &str, result: io::Result<T>) -> io::Result<T> {
        match &result {
            Ok(_) => eprintln!("OBS {step}: OK"),
            Err(error) => eprintln!(
                "OBS {step}: {:?}, raw={:?}",
                error.kind(),
                error.raw_os_error()
            ),
        }
        result
    }

    fn obj(handle: &File) -> io::Result<ObjectId> {
        let mut id = ObjectId {
            volume: 0,
            file_id: [0; 16],
        };
        // SAFETY: borrowed file handle and writable fixed 24-byte FILE_ID_INFO.
        let result = unsafe {
            GetFileInformationByHandleEx(
                handle.as_raw_handle(),
                FILE_ID_INFO_CLASS,
                std::ptr::from_mut(&mut id).cast::<c_void>(),
                24,
            )
        };
        if result != 0 {
            Ok(id)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn id_of(path: &Path) -> io::Result<ObjectId> {
        let leaf = path.file_name().unwrap_or_default().to_string_lossy();
        let f = observe(
            &format!("open leaf read attrs: {leaf}"),
            OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(SHARE_ALL)
                .custom_flags(OPEN_REPARSE_POINT)
                .open(path),
        )?;
        observe(&format!("FileIdInfo leaf: {leaf}"), obj(&f))
    }

    fn enforce_host(temp: &Path) -> io::Result<()> {
        let mut process = 0u16;
        let mut machine = 0u16;
        // SAFETY: valid local output cells, current-process pseudo-handle.
        if unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut machine) } == 0 {
            return Err(io::Error::last_os_error());
        }
        assert_eq!((process, machine), (0, 0x8664), "need native Windows AMD64");
        let input: Vec<u16> = temp.as_os_str().encode_wide().chain([0]).collect();
        let mut mount = [0u16; 32768];
        let mut fs_type = [0u16; 128];
        // SAFETY: null-terminated input, buffers allocated to their given sizes.
        if unsafe { GetVolumePathNameW(input.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        assert_eq!(
            unsafe { GetDriveTypeW(mount.as_ptr()) },
            3,
            "need fixed local drive"
        );
        // SAFETY: null-terminated mount, optional output pointers intentionally null.
        if unsafe {
            GetVolumeInformationW(
                mount.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs_type.as_mut_ptr(),
                fs_type.len() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let n = fs_type
            .iter()
            .position(|x| *x == 0)
            .expect("terminated fs name");
        assert_eq!(String::from_utf16_lossy(&fs_type[..n]), "NTFS");
        println!("Host: native AMD64, fixed local NTFS");
        Ok(())
    }

    struct Scratch {
        root: PathBuf,
        original_dir: PathBuf,
    }
    impl Scratch {
        fn new() -> io::Result<Self> {
            let temp = std::env::temp_dir();
            enforce_host(&temp)?;
            let id = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = temp.join(format!("oms220-absolute-{}-{id}", std::process::id()));
            let original_dir = observe("scratch get original cwd", std::env::current_dir())?;
            observe("scratch create root", fs::create_dir(&root))?; // no reuse of existing location
            Ok(Self { root, original_dir })
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.original_dir);
            // Cleanup precisely the synthetic read-only links if a test panics.
            for name in ["readonly/install/oms.exe", "readonly/anchors/old.exe"] {
                let path = self.root.join(name);
                if path.exists() {
                    let _ = set_readonly(&path, false);
                }
            }
            if let Err(err) = fs::remove_dir_all(&self.root) {
                eprintln!("fixture cleanup failed: {err}");
                if !std::thread::panicking() {
                    panic!("fixture cleanup was not verified");
                }
            }
        }
    }

    struct Scenario {
        install: PathBuf,
        source_dir: PathBuf,
        cwd: PathBuf,
        target: PathBuf,
        stage: PathBuf,
        old_anchor: PathBuf,
        new_anchor: PathBuf,
        old_receipt: PathBuf,
        new_receipt: PathBuf,
    }

    impl Scenario {
        fn setup(root: &Path, name: &str) -> io::Result<Self> {
            let dir = root.join(name);
            observe("scenario create root", fs::create_dir(&dir))?;
            for child in ["install", "source", "cwd", "anchors", "config"] {
                observe(
                    &format!("create {child} directory"),
                    fs::create_dir(dir.join(child)),
                )?;
            }
            let install = dir.join("install");
            let source_dir = dir.join("source");
            let cwd = dir.join("cwd");
            let target = install.join("oms.exe");
            let stage = source_dir.join("prepared.exe");
            let old_anchor = dir.join("anchors/old.exe");
            let new_anchor = dir.join("anchors/new.exe");
            let old_receipt = dir.join("config/old");
            let new_receipt = dir.join("config/new");
            observe("create target", fs::write(&target, OLD_BYTES))?;
            observe("create staged file", fs::write(&stage, STAGE_BYTES))?;
            observe(
                "create cwd decoy",
                fs::write(cwd.join("oms.exe"), DECOY_BYTES),
            )?;
            observe(
                "create stage-directory decoy",
                fs::write(source_dir.join("oms.exe"), DECOY_BYTES),
            )?;
            observe(
                "create old hardlink anchor",
                fs::hard_link(&target, &old_anchor),
            )?;
            observe(
                "create new hardlink anchor",
                fs::hard_link(&stage, &new_anchor),
            )?;
            observe(
                "create scratch writer gate",
                File::create(install.join("oms.exe.lock")),
            )?;
            observe(
                "create scratch live gate",
                File::create(install.join("oms.exe.live")),
            )?;
            observe("create old receipt", fs::write(&old_receipt, b"nightly"))?;
            observe("create new receipt", fs::write(&new_receipt, b"stable"))?;
            Ok(Self {
                install,
                source_dir,
                cwd,
                target,
                stage,
                old_anchor,
                new_anchor,
                old_receipt,
                new_receipt,
            })
        }

        // Test oracle only, not OMS production receipt schema.
        fn channel(&self) -> io::Result<String> {
            let current = id_of(&self.target)?;
            let old = id_of(&self.old_anchor)?;
            let new = id_of(&self.new_anchor)?;
            assert_ne!(old, new);
            if current == old {
                fs::read_to_string(&self.old_receipt)
            } else if current == new {
                fs::read_to_string(&self.new_receipt)
            } else {
                panic!("no synthetic config receipt matches target")
            }
        }

        fn check_decoys(&self) -> io::Result<()> {
            assert_eq!(fs::read(self.cwd.join("oms.exe"))?, DECOY_BYTES);
            assert_eq!(fs::read(self.source_dir.join("oms.exe"))?, DECOY_BYTES);
            Ok(())
        }

        fn pin(&self) -> io::Result<(File, File)> {
            let parent = observe(
                "open root rw + backup and reparse flags",
                OpenOptions::new()
                    .access_mode(GENERIC_READ | GENERIC_WRITE)
                    .share_mode(3) // hold parent without share-delete
                    .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
                    .open(&self.install),
            )?;
            assert!(observe("root handle metadata", parent.metadata())?.is_dir());
            let stage = observe(
                "open stage with delete and read attributes",
                OpenOptions::new()
                    .access_mode(DELETE | FILE_READ_ATTRIBUTES)
                    .share_mode(SHARE_ALL)
                    .custom_flags(OPEN_REPARSE_POINT)
                    .open(&self.stage),
            )?;
            assert_eq!(
                observe("FileIdInfo staged opened handle", obj(&stage))?,
                id_of(&self.new_anchor)?
            );
            assert_eq!(
                observe("FileIdInfo root directory handle", obj(&parent))?.volume,
                obj(&stage)?.volume
            );
            Ok((parent, stage))
        }

        fn check_committed(&self, old: ObjectId, stage: ObjectId) -> io::Result<()> {
            assert_eq!(id_of(&self.target)?, stage);
            assert_eq!(id_of(&self.old_anchor)?, old);
            assert_eq!(id_of(&self.new_anchor)?, stage);
            assert_eq!(fs::read(&self.target)?, STAGE_BYTES);
            assert_eq!(fs::read(&self.old_anchor)?, OLD_BYTES);
            assert_eq!(fs::read(&self.new_anchor)?, STAGE_BYTES);
            assert_eq!(fs::read(&self.old_receipt)?, b"nightly");
            assert_eq!(fs::read(&self.new_receipt)?, b"stable");
            assert_eq!(self.channel()?, "stable");
            assert_eq!(
                fs::symlink_metadata(&self.stage).unwrap_err().kind(),
                ErrorKind::NotFound
            );
            self.check_decoys()
        }
    }

    fn set_readonly(path: &Path, readonly: bool) -> io::Result<()> {
        let mut perm = fs::metadata(path)?.permissions();
        perm.set_readonly(readonly);
        fs::set_permissions(path, perm)
    }

    fn authority_ids(s: &Scenario) -> io::Result<(amd64::ObjectId, amd64::ObjectId)> {
        let open = |p: &Path| {
            OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(SHARE_ALL)
                .custom_flags(OPEN_REPARSE_POINT)
                .open(p)
        };
        Ok((
            amd64::object_id(&open(&s.old_anchor)?)?,
            amd64::object_id(&open(&s.new_anchor)?)?,
        ))
    }

    fn platform_result(r: Result<(), Refusal>) -> io::Result<()> {
        r.map_err(|error| io::Error::other(format!("{error:?}")))
    }

    pub fn run() -> io::Result<()> {
        let scratch = Scratch::new()?;
        eprintln!("OBS start ordinary scenario");
        let normal = Scenario::setup(&scratch.root, "normal")?;
        observe(
            "set cwd for ordinary case",
            std::env::set_current_dir(&normal.cwd),
        )?;
        let (parent, staged) = normal.pin()?;
        let old = observe("recheck original old anchor", id_of(&normal.old_anchor))?;
        let candidate = obj(&staged)?;
        assert_eq!(
            observe("resolve initial channel", normal.channel())?,
            "nightly"
        );
        let (expected_old, expected_candidate) = authority_ids(&normal)?;
        let read_shared = OpenOptions::new()
            .access_mode(GENERIC_READ)
            .share_mode(1)
            .open(normal.install.join("oms.exe.live"))?;
        match Exclusive::for_pinned_root(&parent) {
            Err(Refusal::Preflight("existing exclusive live gate", e))
                if e.raw_os_error() == Some(32) => {}
            _ => panic!("shared managed session did not refuse exclusive gate"),
        }
        assert_eq!(normal.channel()?, "nightly");
        drop(read_shared);
        let gates =
            Exclusive::for_pinned_root(&parent).map_err(|e| io::Error::other(format!("{e:?}")))?;
        match Exclusive::for_pinned_root(&parent) {
            Err(Refusal::Preflight("existing writer gate", e)) if e.raw_os_error() == Some(32) => {}
            _ => panic!("second writer did not refuse ownership"),
        }
        // Different synthetic on-disk object; preflight must not commit.
        let decoy = File::open(normal.cwd.join("oms.exe"))?;
        let wrong_old = amd64::object_id(&decoy)?;
        assert!(matches!(
            gates.replace_once(&staged, wrong_old, expected_candidate),
            Err(Refusal::Changed(
                "current target differs from active receipt"
            ))
        ));
        assert_eq!(normal.channel()?, "nightly");
        assert_eq!(id_of(&normal.target)?, old);
        assert_eq!(id_of(&normal.stage)?, candidate);
        normal.check_decoys()?;
        println!(
            "PASS shared managed session, competing writer and mismatched old anchor fail before commit"
        );
        eprintln!("OBS enter ordinary absolute fixed-leaf promotion");
        let result = gates.replace_once(&staged, expected_old, expected_candidate);
        println!("Absolute ordinary promotion: {result:?}");
        platform_result(result)?;
        normal.check_committed(old, candidate)?;
        println!(
            "PASS absolute class-3 commit uses revalidated handle-derived parent, not CWD or stage directory"
        );
        drop(gates);
        drop((parent, staged));

        let refused = Scenario::setup(&scratch.root, "readonly")?;
        std::env::set_current_dir(&refused.cwd)?;
        let (parent, staged) = refused.pin()?;
        let old = id_of(&refused.old_anchor)?;
        let candidate = obj(&staged)?;
        set_readonly(&refused.target, true)?;
        assert!(fs::metadata(&refused.target)?.permissions().readonly());
        assert_eq!(refused.channel()?, "nightly");
        let (expected_old, expected_candidate) = authority_ids(&refused)?;
        let gates =
            Exclusive::for_pinned_root(&parent).map_err(|e| io::Error::other(format!("{e:?}")))?;
        let error = match gates.replace_once(&staged, expected_old, expected_candidate) {
            Err(Refusal::Native(e)) => e,
            result => panic!("expected actual native readonly refusal, not {result:?}"),
        };
        println!(
            "Absolute readonly native WinError: {:?}",
            error.raw_os_error()
        );
        assert_eq!(
            error.raw_os_error(),
            Some(5),
            "must be ordinary DOS readonly access refusal"
        );
        assert_eq!(id_of(&refused.target)?, old);
        assert_eq!(id_of(&refused.stage)?, candidate);
        assert_eq!(id_of(&refused.old_anchor)?, old);
        assert_eq!(id_of(&refused.new_anchor)?, candidate);
        assert_eq!(fs::read(&refused.target)?, OLD_BYTES);
        assert_eq!(fs::read(&refused.stage)?, STAGE_BYTES);
        assert_eq!(fs::read(&refused.old_anchor)?, OLD_BYTES);
        assert_eq!(fs::read(&refused.new_anchor)?, STAGE_BYTES);
        assert_eq!(fs::read(&refused.old_receipt)?, b"nightly");
        assert_eq!(fs::read(&refused.new_receipt)?, b"stable");
        assert!(fs::metadata(&refused.target)?.permissions().readonly());
        assert_eq!(refused.channel()?, "nightly");
        refused.check_decoys()?;
        println!(
            "PASS readonly refusal preserves destination, stage, both anchors and receipts, and channel"
        );
        set_readonly(&refused.target, false)?;
        assert!(!fs::metadata(&refused.target)?.permissions().readonly());
        platform_result(gates.replace_once(&staged, expected_old, expected_candidate))?;
        refused.check_committed(old, candidate)?;
        println!(
            "PASS after clearing scratch readonly attribute retry publishes exact previously pinned stage"
        );
        println!("Primitive leaf witness, not OMS/PowerShell integration or durability proof.");
        Ok(())
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn main() -> std::io::Result<()> {
    native::run()
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn main() {
    eprintln!("UNSUPPORTED: native Windows x64 with local NTFS is required (not a pass)");
    std::process::exit(1);
}
