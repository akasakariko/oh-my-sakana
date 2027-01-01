//! The same process arguments and LSP fallback flags are used for both
//! installed clangd epochs. No argument originates in a workspace or peer.
use anyhow::{ensure, Context as _, Result};
use std::path::{Component, Path, PathBuf};

pub(super) const ARGV: &[&str] = &[
    "--background-index=0",
    "--use-dirty-headers",
    "--compile-commands-dir=/",
    "--enable-config=0",
    "--clang-tidy=0",
    "--pch-storage=memory",
    "-j=1",
];

fn installed_path(path: &Path) -> Result<&str> {
    ensure!(
        path.is_absolute()
            && path.parent().is_some()
            && path
                .components()
                .all(|c| matches!(c, Component::RootDir | Component::Normal(_))),
        "invalid installed compiler path"
    );
    path.to_str().context("invalid installed compiler path")
}
pub(super) fn fallback_flags(
    cpp: bool,
    resource_dir: Option<&Path>,
    cpp_includes: &[PathBuf],
) -> Result<Vec<String>> {
    ensure!(
        cpp_includes.len() <= 2 && (cpp || cpp_includes.is_empty()),
        "invalid C++ include selection"
    );
    let base: &[&str] = if cpp {
        &[
            "-x",
            "c++",
            "-std=c++17",
            "-fno-modules",
            "-fno-implicit-modules",
            "-fno-implicit-module-maps",
        ]
    } else {
        &["-x", "c"]
    };
    let mut flags: Vec<_> = base.iter().map(|s| (*s).to_owned()).collect();
    // Without a host procfs clangd cannot rediscover its compiler resource
    // directory. Use only the exact directory selected by the host inventory.
    if let Some(dir) = resource_dir {
        flags.push(format!("-resource-dir={}", installed_path(dir)?));
    }
    if !cpp_includes.is_empty() {
        flags.push("-nostdinc++".into());
        for path in cpp_includes {
            flags.push("-isystem".into());
            flags.push(installed_path(path)?.into());
        }
    }
    Ok(flags)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn both_modes_emit_a_single_explicit_resource_dir_with_no_query_driver() {
        let dir = Path::new("/usr/lib/llvm-19/lib/clang/19");
        for (cpp, includes) in [
            (false, vec![]),
            (true, vec![PathBuf::from("/usr/include/c++/14")]),
        ] {
            let f = fallback_flags(cpp, Some(dir), &includes).unwrap();
            assert_eq!(
                f.iter().filter(|x| x.starts_with("-resource-dir=")).count(),
                1
            );
            assert!(f
                .iter()
                .any(|x| x == "-resource-dir=/usr/lib/llvm-19/lib/clang/19"));
            assert_eq!(f.iter().any(|x| x == "-nostdinc++"), cpp);
            assert!(!f.iter().any(|x| x.contains("query-driver")));
            assert!(!ARGV.iter().any(|x| x.contains("query-driver")));
        }
        assert!(fallback_flags(false, Some(Path::new("lib/clang/19")), &[]).is_err());
        assert!(fallback_flags(false, Some(Path::new("/x/../lib/clang/19")), &[]).is_err());
        assert!(fallback_flags(false, None, &[dir.into()]).is_err());
    }
}
