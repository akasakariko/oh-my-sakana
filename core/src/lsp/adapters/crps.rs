//! Pinned standalone PHP/Ruby/shell parsers and the C++ clangd epoch.
//! No project launcher, config, plugin, command override or PATH search.
use super::{Language, Mode, Recipe};
use serde_json::json;
use std::path::{Path, PathBuf};

pub(super) fn recipe(lang: Language, _root_uri: &str, _doc_uri: &str) -> Option<Recipe> {
    let native = |server, docs, candidates, argv, init, scope| Recipe {
        clang_resource_dir: None,
        cpp_includes: Vec::new(),
        server,
        docs,
        candidates,
        argv,
        env: &[],
        resources: &[],
        mode: Mode::VersionedPush,
        init,
        scope,
    };
    Some(match lang {
        Language::Cpp => native(
            "clangd",
            "https://clangd.llvm.org/guides/system-headers",
            &[],
            super::clang_flags::ARGV,
            json!({"fallbackFlags":super::clang_flags::fallback_flags(true,None,&[]).ok()?}),
            "C++17, fixed installed standard library and admitted literal headers",
        ),
        Language::Php => native(
            "Mago 1.74.0",
            "https://github.com/carthage-software/mago/releases/tag/1.74.0",
            &["/opt/oms/diagnostics/mago/1.74.0/mago"],
            &[
                "--threads",
                "1",
                "--no-extensions",
                "language-server",
                "--no-analyzer",
                "--no-linter",
                "--no-guard",
                "--no-formatter",
            ],
            json!({}),
            "PHP single-file syntax (no Composer or project types)",
        ),
        Language::Ruby => native(
            "OMS Ruby Prism 1.4.0",
            "https://github.com/akasakariko/oh-my-sakana/tree/main/tools/diagnostics/ruby",
            &["/opt/oms/diagnostics/ruby-prism/1.4.0/oms-ruby-prism"],
            &[],
            json!({}),
            "Ruby single-file syntax (Prism; no execution or project types)",
        ),
        Language::Shell => native(
            "Shuck 0.2.13",
            "https://github.com/ewhauser/shuck/releases/tag/v0.2.13",
            &["/opt/oms/diagnostics/shuck/0.2.13/shuck"],
            &["--isolated", "server"],
            json!({"shuck":{"showSyntaxErrors":true,"lint":{"select":[],"lint-sources":false},
                "server":{"workspaceDiagnostics":{"enabled":false}}}}),
            "Shell single-file syntax (not executed)",
        ),
        Language::C
        | Language::Rust
        | Language::Python
        | Language::JavaScript
        | Language::TypeScript
        | Language::JavaScriptReact
        | Language::TypeScriptReact
        | Language::Go
        | Language::Java
        | Language::CSharp
        | Language::Kotlin
        | Language::Swift => return None,
    })
}

/// Check the native package's real initialize reply before transmitting
/// source. A root-installed file at the expected path can still be the wrong
/// version; absence of serverInfo is not positive evidence for these peers.
pub(super) fn identity(lang: Language, name: &str, version: &str) -> bool {
    match lang {
        Language::Php => name == "mago-server" && version == "1.74.0",
        Language::Shell => name == "shuck" && version == "0.2.13",
        Language::Ruby => name == "oms-ruby-prism" && version == "1.4.0",
        Language::Cpp => name == "clangd" && !version.trim().is_empty() && version.len() <= 1024,
        Language::C
        | Language::Rust
        | Language::Python
        | Language::JavaScript
        | Language::TypeScript
        | Language::JavaScriptReact
        | Language::TypeScriptReact
        | Language::Go
        | Language::Java
        | Language::CSharp
        | Language::Kotlin
        | Language::Swift => false,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn trusted_marker(dir: &Path, relative: &str) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let marker = dir.join(relative);
    // Validate real library entry points as well as their canonical ancestry.
    dir.canonicalize().is_ok_and(|p| p == dir)
        && marker.canonicalize().is_ok_and(|p| p == marker)
        && crate::sandbox::trusted_compiler_resource(&marker)
        && marker
            .metadata()
            .is_ok_and(|m| m.is_file() && m.nlink() == 1)
}

/// Installed-only C++ header search paths. No compiler subprocess or user
/// search path. The serializer appends -nostdinc++ then each returned -isystem
/// path to the fixed C++17 flags, and the platform sandbox validates its grants.
pub(in crate::lsp) fn cpp_system_includes(program: &Path) -> anyhow::Result<Vec<PathBuf>> {
    #[cfg(target_os = "linux")]
    {
        let _ = program;
        let triplet = match std::env::consts::ARCH {
            "x86_64" => "x86_64-linux-gnu",
            "aarch64" => "aarch64-linux-gnu",
            _ => anyhow::bail!("no supported installed C++ standard library for this architecture"),
        };
        for version in (8..=30).rev() {
            let arch = PathBuf::from(format!("/usr/include/{triplet}/c++/{version}"));
            let generic = PathBuf::from(format!("/usr/include/c++/{version}"));
            if trusted_marker(&generic, "vector") && trusted_marker(&arch, "bits/c++config.h") {
                return Ok(vec![generic, arch]);
            }
        }
        // Some distributions keep bits/c++config.h alongside the common headers.
        for version in (8..=30).rev() {
            let base = PathBuf::from(format!("/usr/include/c++/{version}"));
            if trusted_marker(&base, "vector") && trusted_marker(&base, "bits/c++config.h") {
                return Ok(vec![base]);
            }
        }
        let base = PathBuf::from("/usr/include/c++/v1");
        if trusted_marker(&base, "vector") {
            return Ok(vec![base]);
        }
    }
    #[cfg(target_os = "macos")]
    {
        let usr = program
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| anyhow::anyhow!("invalid Apple toolchain"))?;
        let base = if program == Path::new("/Library/Developer/CommandLineTools/usr/bin/clangd") {
            PathBuf::from("/Library/Developer/CommandLineTools/SDKs")
        } else if program
            == Path::new(
                "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clangd",
            )
        {
            PathBuf::from(
                "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs",
            )
        } else {
            anyhow::bail!("unsupported Apple C++ toolchain")
        };
        if let Ok(sdk) = base.join("MacOSX.sdk").canonicalize() {
            let h = sdk.join("usr/include/c++/v1");
            if sdk.parent() == Some(base.as_path()) && trusted_marker(&h, "vector") {
                return Ok(vec![h]);
            }
        }
        let toolchain = usr.join("include/c++/v1");
        if trusted_marker(&toolchain, "vector") {
            return Ok(vec![toolchain]);
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = program;
    anyhow::bail!("trusted installed C++ standard library unavailable")
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    #[test]
    fn require_the_matching_server_and_supported_release() {
        assert!(identity(Language::Php, "mago-server", "1.74.0"));
        assert!(identity(Language::Shell, "shuck", "0.2.13"));
        assert!(identity(Language::Ruby, "oms-ruby-prism", "1.4.0"));
        assert!(identity(
            Language::Cpp,
            "clangd",
            "Apple clangd version 17.0.0"
        ));
        assert!(!identity(Language::Php, "mago-server", "1.75.0"));
        assert!(!identity(Language::Shell, "shuck", ""));
        assert!(!identity(Language::Ruby, "other", "1.4.0"));
        assert!(!identity(Language::Cpp, "clangd", " "));
    }
}
