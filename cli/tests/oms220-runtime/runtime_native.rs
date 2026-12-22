//! Native runtime admission and inactive receipt witness, no app/ACL changes.
mod windows_runtime;

#[cfg(all(windows, target_arch = "x86_64"))]
mod native {
    use crate::windows_runtime::{
        self, Enrollment, FirstObserved,
        amd64::OwnedInstall,
        transaction::{self, Channel, amd64 as leaf},
    };
    use std::{
        fs::{self, File},
        io::{self, ErrorKind},
        path::{Path, PathBuf},
        time::{SystemTime, UNIX_EPOCH},
    };

    const LEGACY: &str = "0.2.30";
    const NIGHTLY: &str = "0.2.31-nightly.20261223.1";
    const GENERATION: &str = "0123456789abcdef0123456789abcdef";
    const OLD: &[u8] = b"old synthetic stable working executable";
    const STAGED: &[u8] = b"prepared synthetic nightly";
    const OTHER: &[u8] = b"unrelated synthetic data";

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> io::Result<Self> {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root =
                std::env::temp_dir().join(format!("oms220-runtime-{}-{now}", std::process::id()));
            fs::create_dir(&root)?;
            Ok(Self(root))
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            if let Err(e) = fs::remove_dir_all(&self.0) {
                eprintln!("scratch cleanup error: {e}");
                if !std::thread::panicking() {
                    panic!("scratch cleanup failed");
                }
            }
        }
    }

    pub fn run() -> io::Result<()> {
        let scratch = Scratch::new()?;
        let first = scratch.0.join("install-one");
        let second = scratch.0.join("install-two");
        let config = scratch.0.join("config");
        let stage_root = scratch.0.join("stage");
        for d in [&first, &second, &config, &stage_root] {
            fs::create_dir(d)?;
        }
        let target = first.join("oms.exe");
        let stage = stage_root.join("prepared.exe");
        let retained = first.join("prepared-anchor");
        let other = second.join("oms.exe");
        fs::write(&target, OLD)?;
        fs::write(&stage, STAGED)?;
        fs::hard_link(&stage, &retained)?;
        fs::write(&other, OTHER)?;
        for d in [&first, &second] {
            File::create(d.join("oms.exe.lock"))?;
            File::create(d.join("oms.exe.live"))?;
        }
        let old = File::open(&target)?;
        let old_id = leaf::object_id(&old)?;
        let prepared = File::open(&stage)?;
        let stage_id = leaf::object_id(&prepared)?;
        let anchor = File::open(&retained)?;
        let unrelated = File::open(&other)?;
        assert_ne!(old_id, stage_id);
        assert_eq!(stage_id, leaf::object_id(&anchor)?);
        assert!(
            OwnedInstall::inspect_install_key(Path::new(r"\\invalid\not-contacted")).is_err(),
            "UNC was not rejected by local scope preflight"
        );
        let a = OwnedInstall::inspect_install_key(&first).map_err(|e| {
            io::Error::other(format!("native install ownership admission at temp: {e}"))
        })?;
        let b = OwnedInstall::inspect_install_key(&second).map_err(|e| {
            io::Error::other(format!("second synthetic install ownership admission: {e}"))
        })?;
        assert_ne!(a, b);
        assert_eq!(a, OwnedInstall::inspect_install_key(&first)?);
        println!("PASS native owned fixed NTFS capability and install-specific physical keys");
        assert!(
            OwnedInstall::acquire(&first, &config).is_err(),
            "missing config namespace silently created or selected a fallback"
        );
        assert!(!config.join(transaction::CONFIG_NAMESPACE).exists());

        // Fixture supplies ordinary inherited existing dirs. Neither runtime
        // nor fixture grants access or attempts to repair default DACLs.
        let parent = config.join(transaction::CONFIG_NAMESPACE);
        let namespace = parent.join(&a);
        let protected = parent.join(&b);
        fs::create_dir(&parent)?;
        fs::create_dir(&namespace)?;
        fs::create_dir(&protected)?;
        fs::write(protected.join("fixture-sentinel"), OTHER)?;
        let scope = OwnedInstall::acquire(&first, &config)
            .map_err(|e| io::Error::other(format!("owned config namespace admission: {e}")))?;
        assert_eq!(scope.install_key(), a);

        let read = scope
            .read_gate()
            .map_err(|e| io::Error::other(format!("shared gate: {e:?}")))?;
        match scope.write_gate() {
            Err(leaf::Refusal::Preflight(_, e)) if e.raw_os_error() == Some(32) => {}
            _ => panic!("cooperating reader did not block actual Windows writer"),
        }
        assert_eq!(fs::read_dir(&namespace)?.count(), 0);
        drop(read);
        assert_eq!(
            windows_runtime::first_enrollment(
                LEGACY,
                Channel::Stable,
                LEGACY,
                Channel::Stable,
                Channel::Stable
            ),
            Ok(Enrollment::AlreadyCurrentNoWrite)
        );
        assert_eq!(fs::read_dir(&namespace)?.count(), 0);
        let writer = scope
            .write_gate()
            .map_err(|e| io::Error::other(format!("owned writer: {e:?}")))?;
        match scope.read_gate() {
            Err(leaf::Refusal::Preflight(_, e)) if e.raw_os_error() == Some(32) => {}
            _ => panic!("owned writer did not block actual Windows reader"),
        }
        assert!(
            writer
                .prepare_first_nightly(
                    LEGACY,
                    Channel::Stable,
                    NIGHTLY,
                    Channel::Stable,
                    old_id,
                    &prepared,
                    &anchor,
                    GENERATION
                )
                .is_err()
        );
        assert!(
            writer
                .prepare_first_nightly(
                    LEGACY,
                    Channel::Stable,
                    NIGHTLY,
                    Channel::Nightly,
                    leaf::object_id(&unrelated)?,
                    &prepared,
                    &anchor,
                    GENERATION
                )
                .is_err()
        );
        assert_eq!(fs::read_dir(&namespace)?.count(), 0);
        assert_eq!(fs::read(&target)?, OLD);
        println!(
            "PASS native shared/exclusive mode, stale installed identity, and channel mismatch refuse with no preparation"
        );
        let receipt = writer.prepare_first_nightly(
            LEGACY,
            Channel::Stable,
            NIGHTLY,
            Channel::Nightly,
            old_id,
            &prepared,
            &anchor,
            GENERATION,
        )?;
        let pending = namespace.join(format!("first-{GENERATION}.pending"));
        assert_eq!(
            fs::read(&pending)?,
            transaction::encode_prepared_receipt(
                GENERATION,
                NIGHTLY,
                Channel::Nightly,
                Channel::Nightly
            )
            .unwrap()
        );
        assert_eq!(fs::read_dir(&namespace)?.count(), 1);
        assert!(!namespace.join("a").exists() && !namespace.join("b").exists());
        assert_eq!(
            windows_runtime::observed_first(
                &leaf::object_id(&File::open(&target)?)?,
                &old_id,
                &stage_id
            ),
            FirstObserved::LegacyStillActive
        );
        assert_eq!(fs::read(&stage)?, STAGED);
        assert_eq!(fs::read(&retained)?, STAGED);
        assert_eq!(fs::read(&other)?, OTHER);
        assert_eq!(fs::read(protected.join("fixture-sentinel"))?, OTHER);
        assert!(
            writer
                .prepare_first_nightly(
                    LEGACY,
                    Channel::Stable,
                    NIGHTLY,
                    Channel::Nightly,
                    old_id,
                    &prepared,
                    &anchor,
                    GENERATION
                )
                .is_err(),
            "overwrote pending receipt"
        );
        drop(receipt);
        drop(writer);
        println!(
            "PASS exact Nightly preparation writes only one unused per-install receipt; legacy binary/channel remain active"
        );
        println!(
            "Runtime prototype only, no marker activation, package verification, helper launch or production OMS"
        );
        Ok(())
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn main() -> std::io::Result<()> {
    native::run()
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
fn main() {
    eprintln!(
        "UNSUPPORTED: native Windows x64 with eligible owned NTFS paths required (not a pass)"
    );
    std::process::exit(1);
}
