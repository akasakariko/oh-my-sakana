//! Built-in recipes only. Discovery never interprets project configuration, PATH or tool arguments.
use serde_json::{json, Value};
use std::path::Path;

mod clang_flags;
mod crps;
mod jvm_dotnet_swift;
mod rust_web_go;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum Language {
    C,
    Cpp,
    Rust,
    Python,
    JavaScript,
    TypeScript,
    JavaScriptReact,
    TypeScriptReact,
    Go,
    Java,
    CSharp,
    Php,
    Ruby,
    Shell,
    Kotlin,
    Swift,
}

impl Language {
    pub(super) fn from_path(path: &Path) -> Option<Self> {
        Some(match path.extension()?.to_str()? {
            "c" | "h" => Self::C,
            "C" | "cc" | "cpp" | "cxx" | "c++" | "hh" | "hpp" | "hxx" | "h++" | "H" | "ipp"
            | "inl" | "tpp" => Self::Cpp,
            "rs" => Self::Rust,
            "py" | "pyi" => Self::Python,
            "js" | "mjs" | "cjs" => Self::JavaScript,
            "jsx" => Self::JavaScriptReact,
            "ts" | "mts" | "cts" => Self::TypeScript,
            "tsx" => Self::TypeScriptReact,
            "go" => Self::Go,
            "java" => Self::Java,
            "cs" => Self::CSharp,
            "php" => Self::Php,
            "rb" => Self::Ruby,
            "sh" | "bash" => Self::Shell,
            "kt" => Self::Kotlin,
            "swift" => Self::Swift,
            _ => return None,
        })
    }
    /// Closed package inventory for each native backend. Being able to
    /// classify a file is not proof that this architecture has a valid pack.
    pub(super) fn supported_on(self, os: &str, arch: &str) -> bool {
        if !matches!((os, arch), ("linux" | "macos", "x86_64" | "aarch64")) {
            return false;
        }
        if os == "macos" && arch == "x86_64" && !self.clang() {
            return false;
        }
        match self {
            Self::Java | Self::CSharp | Self::Kotlin | Self::Swift => {
                matches!((os, arch), ("linux", "x86_64") | ("macos", "aarch64"))
            }
            Self::Php | Self::Ruby | Self::Shell => os == "linux" || arch == "aarch64",
            Self::C
            | Self::Cpp
            | Self::Rust
            | Self::Go
            | Self::Python
            | Self::JavaScript
            | Self::TypeScript
            | Self::JavaScriptReact
            | Self::TypeScriptReact => true,
        }
    }
    pub(super) const fn profile(self) -> crate::sandbox::DiagnosticProfile {
        use crate::sandbox::DiagnosticProfile as P;
        match self {
            Self::C => P::C,
            Self::Cpp => P::Cpp,
            Self::Rust => P::Rust,
            Self::Python => P::Ty,
            Self::JavaScript | Self::JavaScriptReact | Self::TypeScript | Self::TypeScriptReact => {
                P::TypeScript
            }
            Self::Go => P::Go,
            Self::Java => P::Java,
            Self::CSharp => P::Roslyn,
            Self::Kotlin => P::Kotlin,
            Self::Swift => P::Swift,
            Self::Php => P::Mago,
            Self::Ruby => P::Prism,
            Self::Shell => P::Shuck,
        }
    }
    pub(super) fn detached_rust(self) -> bool {
        self == Self::Rust && !cfg!(target_os = "macos")
    }
    pub(super) fn clang(self) -> bool {
        matches!(self, Self::C | Self::Cpp)
    }
    pub(super) fn header(path: &Path) -> bool {
        matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("h" | "H" | "hh" | "hpp" | "hxx" | "h++" | "ipp" | "inl" | "tpp")
        )
    }
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::Rust => "rust",
            Self::Python => "python",
            Self::JavaScript => "javascript",
            Self::JavaScriptReact => "javascriptreact",
            Self::TypeScript => "typescript",
            Self::TypeScriptReact => "typescriptreact",
            Self::Go => "go",
            Self::Java => "java",
            Self::CSharp => "csharp",
            Self::Kotlin => "kotlin",
            Self::Swift => "swift",
            Self::Php => "php",
            Self::Ruby => "ruby",
            Self::Shell => "shellscript",
        }
    }
    pub(super) fn server_id(self) -> &'static str {
        match self {
            Self::C | Self::Cpp => "clangd",
            Self::Rust => "rust-analyzer",
            Self::Python => "ty",
            Self::JavaScript | Self::TypeScript | Self::JavaScriptReact | Self::TypeScriptReact => {
                "typescript"
            }
            Self::Php => "mago",
            Self::Shell => "shuck",
            other @ (Self::Go
            | Self::Java
            | Self::CSharp
            | Self::Ruby
            | Self::Kotlin
            | Self::Swift) => other.id(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Mode {
    VersionedPush,
    Pull,
}

#[derive(Clone)]
pub(super) struct Recipe {
    pub(super) clang_resource_dir: Option<std::path::PathBuf>,
    pub(super) cpp_includes: Vec<std::path::PathBuf>,
    pub(super) server: &'static str,
    pub(super) docs: &'static str,
    pub(super) candidates: &'static [&'static str],
    pub(super) argv: &'static [&'static str],
    pub(super) env: &'static [(&'static str, &'static str)],
    pub(super) resources: &'static [&'static str],
    pub(super) mode: Mode,
    pub(super) init: Value,
    pub(super) scope: &'static str,
}
pub(super) const RUST_EMPTY: &str =
    "/opt/oms/diagnostics/rust-analyzer/2026-12-21/standalone/lib.rs";
pub(super) fn identity(lang: Language, name: &str, version: &str) -> bool {
    #[cfg(target_os = "macos")]
    if lang.clang() {
        return name == "oms-clang-cindex" && version == "1";
    }
    match lang {
        Language::C => name == "clangd" && !version.is_empty(),
        Language::Cpp | Language::Php | Language::Ruby | Language::Shell => {
            crps::identity(lang, name, version)
        }
        Language::Java | Language::CSharp | Language::Kotlin | Language::Swift => {
            jvm_dotnet_swift::identity(lang, name, version)
        }
        Language::Rust
        | Language::Python
        | Language::JavaScript
        | Language::TypeScript
        | Language::JavaScriptReact
        | Language::TypeScriptReact
        | Language::Go => rust_web_go::identity(lang, name, version),
    }
}
pub(super) fn bootstrap(lang: Language) -> Option<(&'static str, &'static str, &'static str)> {
    if matches!(
        lang,
        Language::JavaScript | Language::JavaScriptReact | Language::TypeScriptReact
    ) {
        rust_web_go::bootstrap(lang)
    } else {
        None
    }
}
pub(super) fn cpp_system_includes(program: &Path) -> anyhow::Result<Vec<std::path::PathBuf>> {
    crps::cpp_system_includes(program)
}
pub(super) fn complete_installed(
    lang: Language,
    root: &Path,
    program: &Path,
    spec: &mut Recipe,
    progress: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if !lang.clang() {
        return Ok(());
    }
    progress()?;
    #[cfg(target_os = "linux")]
    {
        spec.clang_resource_dir = Some(crate::sandbox::installed_clang_resource_dir(
            root,
            program,
            &crate::sandbox::PlanAudit::checking(progress),
        )?);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = root;
    if lang == Language::Cpp {
        spec.cpp_includes = cpp_system_includes(program)?;
    }
    progress()?;
    // The isolated Apple peer selects its actual Clang and SDK through the
    // reviewed host profile; no compiler argv are accepted from client data.
    #[cfg(not(target_os = "macos"))]
    {
        spec.init = json!({"fallbackFlags":clang_flags::fallback_flags(
            lang == Language::Cpp, spec.clang_resource_dir.as_deref(), &spec.cpp_includes,
        )?});
    }
    Ok(())
}
/// Discovery and labels do not depend on a caller's path. Dynamic init
/// is built again for the actual verified virtual document before launch.
pub(super) fn template(lang: Language) -> Option<Recipe> {
    if lang.detached_rust() {
        return recipe(
            lang,
            "file:///opt/oms/diagnostics/rust-analyzer/2026-12-21/standalone/",
            "file:///opt/oms/diagnostics/rust-analyzer/2026-12-21/standalone/lib.rs",
        );
    }
    let ext = match lang {
        Language::C => "c",
        Language::Cpp => "cpp",
        Language::Python => "py",
        Language::JavaScript => "js",
        Language::JavaScriptReact => "jsx",
        Language::TypeScript => "ts",
        Language::TypeScriptReact => "tsx",
        Language::Go => "go",
        Language::Java => "java",
        Language::CSharp => "cs",
        Language::Php => "php",
        Language::Ruby => "rb",
        Language::Shell => "sh",
        Language::Kotlin => "kt",
        Language::Swift => "swift",
        Language::Rust => "rs",
    };
    let root = "file:///__oms_c_lsp_buffers/";
    recipe(lang, root, &format!("{root}Sample.{ext}"))
}
pub(super) fn recipe(lang: Language, root_uri: &str, doc_uri: &str) -> Option<Recipe> {
    let spec = base_recipe(lang, root_uri, doc_uri)?;
    #[cfg(target_os = "macos")]
    {
        let mut spec = spec;
        spec.argv = &[]; // the sealed entry has NO user or caller-selected arguments
        if lang.clang() {
            spec.server = "OMS Apple Clang CIndex";
            spec.docs =
                "https://developer.apple.com/documentation/xcode/installing-the-command-line-tools";
            spec.scope = if lang == Language::C {
                "Apple Clang CIndex; C with admitted headers"
            } else {
                "Apple Clang CIndex; C++17 with admitted headers and installed standard library"
            };
            spec.mode = Mode::Pull;
            spec.init = json!({});
        }
        Some(spec)
    }
    #[cfg(not(target_os = "macos"))]
    Some(spec)
}
fn base_recipe(lang: Language, root_uri: &str, doc_uri: &str) -> Option<Recipe> {
    match lang {
        Language::C => Some(Recipe {
            clang_resource_dir: None,
            cpp_includes: Vec::new(),
            server: "clangd",
            docs: "https://clangd.llvm.org/installation",
            candidates: &[],
            argv: clang_flags::ARGV,
            env: &[],
            resources: &[],
            mode: Mode::VersionedPush,
            init: json!({"fallbackFlags":clang_flags::fallback_flags(false,None,&[]).ok()?}),
            scope: "C with admitted headers",
        }),
        Language::Cpp | Language::Php | Language::Ruby | Language::Shell => {
            crps::recipe(lang, root_uri, doc_uri)
        }
        Language::Java | Language::CSharp | Language::Kotlin | Language::Swift => {
            jvm_dotnet_swift::recipe(lang, root_uri, doc_uri)
        }
        Language::Rust
        | Language::Python
        | Language::JavaScript
        | Language::TypeScript
        | Language::JavaScriptReact
        | Language::TypeScriptReact
        | Language::Go => rust_web_go::recipe(lang, root_uri, doc_uri),
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;
    #[test]
    fn unsupported_platforms_cannot_be_promoted_to_an_installable_missing_pack() {
        for lang in [
            Language::Java,
            Language::CSharp,
            Language::Kotlin,
            Language::Swift,
            Language::Php,
            Language::Ruby,
            Language::Shell,
        ] {
            assert!(
                !lang.supported_on("macos", "x86_64")
                    && lang.supported_on("macos", "aarch64")
                    && lang.supported_on("linux", "x86_64")
            );
        }
        for lang in [
            Language::Java,
            Language::CSharp,
            Language::Kotlin,
            Language::Swift,
        ] {
            assert!(!lang.supported_on("linux", "aarch64"));
        }
        for lang in [Language::Php, Language::Ruby, Language::Shell] {
            assert!(lang.supported_on("linux", "aarch64"));
        }
        for lang in [
            Language::C,
            Language::Cpp,
            Language::Python,
            Language::JavaScript,
            Language::Go,
            Language::Rust,
        ] {
            assert_eq!(lang.supported_on("macos", "x86_64"), lang.clang());
            assert!(lang.supported_on("macos", "aarch64") && lang.supported_on("linux", "aarch64"));
            assert!(
                !lang.supported_on("windows", "x86_64") && !lang.supported_on("linux", "riscv64")
            );
        }
    }
    #[test]
    fn language_ids_and_shared_server_keys_are_derived_only_from_supported_files() {
        let cases = [
            ("x.c", "c", "clangd"),
            ("x.h", "c", "clangd"),
            ("x.C", "cpp", "clangd"),
            ("x.hpp", "cpp", "clangd"),
            ("x.rs", "rust", "rust-analyzer"),
            ("x.py", "python", "ty"),
            ("x.mjs", "javascript", "typescript"),
            ("x.jsx", "javascriptreact", "typescript"),
            ("x.d.ts", "typescript", "typescript"),
            ("x.tsx", "typescriptreact", "typescript"),
            ("x.go", "go", "go"),
            ("X.java", "java", "java"),
            ("X.cs", "csharp", "csharp"),
            ("x.php", "php", "mago"),
            ("x.rb", "ruby", "ruby"),
            ("script.sh", "shellscript", "shuck"),
            ("X.kt", "kotlin", "kotlin"),
            ("X.swift", "swift", "swift"),
        ];
        for (file, id, server) in cases {
            let language = Language::from_path(Path::new(file)).unwrap();
            assert_eq!(language.id(), id);
            assert_eq!(language.server_id(), server);
            // Feature recognition does not turn a build script or project
            // configuration into a program, argument or external operation.
        }
        for name in [
            "script.kts",
            "package.json",
            "Cargo.toml",
            "README.md",
            "source.rs.exe",
        ] {
            assert!(Language::from_path(Path::new(name)).is_none(), "{name}");
        }
    }
}
