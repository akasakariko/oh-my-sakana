use std::io;
use std::path::Path;

// Ubuntu's split coreutils packages supply /usr/bin/cat as a symlink
// (possibly to a multicall image), but both depend on the standalone
// /usr/bin/gnucat. Select a *literal* executable, never the alias target.
// Only ENOENT permits the traditional spelling. A rejected entry or a
// failed kernel challenge never triggers a retry with another executable.
pub(super) fn select<'a>(
    standalone: &'a Path,
    traditional: &'a Path,
    trusted: impl FnOnce(&Path) -> bool,
) -> io::Result<&'a Path> {
    let path = match standalone.symlink_metadata() {
        Ok(meta) if meta.is_file() => standalone,
        Ok(_) => return Err(io::Error::other("untrusted sandbox capability utility")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => traditional,
        Err(e) => return Err(e),
    };
    if trusted(path) {
        Ok(path)
    } else {
        Err(io::Error::other("untrusted sandbox capability utility"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_traditional_packages_select_only_the_direct_cat() {
        use std::os::unix::fs::{symlink, MetadataExt as _};
        let dir = tempfile::tempdir().unwrap();
        let gnu = dir.path().join("gnucat");
        let cat = dir.path().join("cat");
        // Only file shape is simulated here; production additionally requires
        // system ownership, workspace separation and a real confined exchange.
        let direct = |p: &Path| {
            p.canonicalize().is_ok_and(|c| c == p)
                && p.metadata().is_ok_and(|m| m.is_file() && m.nlink() == 1)
        };
        assert!(select(&gnu, &cat, direct).is_err());
        symlink(dir.path().join("not-installed"), &cat).unwrap();
        assert!(select(&gnu, &cat, direct).is_err());
        std::fs::remove_file(&cat).unwrap();
        std::fs::write(&cat, []).unwrap();
        assert_eq!(select(&gnu, &cat, direct).unwrap(), cat);
        std::fs::remove_file(&cat).unwrap();
        std::fs::write(&gnu, []).unwrap();
        let multicall = dir.path().join("multicall");
        std::fs::write(&multicall, []).unwrap();
        std::fs::hard_link(&multicall, dir.path().join("other-applet")).unwrap();
        for target in [&gnu, &multicall] {
            symlink(target, &cat).unwrap();
            assert!(!direct(&cat)); // the old literal-only check rejected both
            assert_eq!(select(&gnu, &cat, direct).unwrap(), gnu);
            std::fs::remove_file(&cat).unwrap();
        }
        std::fs::write(&cat, []).unwrap();
        std::fs::hard_link(&gnu, dir.path().join("other")).unwrap();
        assert!(select(&gnu, &cat, direct).is_err());
        std::fs::remove_file(&gnu).unwrap();
        symlink(&cat, &gnu).unwrap();
        assert!(select(&gnu, &cat, |_| panic!("followed alias")).is_err());
        assert!(select(&cat.join("child"), &cat, |_| panic!("retried I/O error")).is_err());
    }
}
