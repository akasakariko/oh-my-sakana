//! Fixed, offline, single-document adapters. There is no workspace package
//! manager and no user-configured command or path in any recipe.
use super::{Language, Mode, Recipe, RUST_EMPTY};
use serde_json::json;

const TY: &str = "/opt/oms/diagnostics/ty/1.5.0/bin/ty";
const RA: &str = "/opt/oms/diagnostics/rust-analyzer/2026-12-21/bin/rust-analyzer";
const TSC: &str = "/opt/oms/diagnostics/typescript/7.1.2/lib/tsc";
const GO: &str = "/opt/oms/diagnostics/oms-go-diagnostics/1/bin/oms-go-diagnostics";
const GO_ENV: &[(&str, &str)] = &[("GOMAXPROCS", "2"), ("GOMEMLIMIT", "192MiB")];
const JSON_JS_CONFIG: &str = r#"{"compilerOptions":{"allowJs":true,"checkJs":true,"jsx":"preserve","noEmit":true,"types":[],"skipLibCheck":true},"typeAcquisition":{"enable":false},"include":["*.js","*.mjs","*.cjs","*.jsx","*.tsx"]}"#;

/// One compiler-owned, immutable editor buffer, not a file from the repo. A
/// tsserver who receives this before the first document checks ordinary JS
/// without the user opting in via //@ts-check. No disk write or watch request.
pub(super) fn bootstrap(lang: Language) -> Option<(&'static str, &'static str, &'static str)> {
    match lang {
        Language::JavaScript | Language::JavaScriptReact | Language::TypeScriptReact => {
            Some(("jsconfig.json", "json", JSON_JS_CONFIG))
        }
        Language::C
        | Language::Cpp
        | Language::Rust
        | Language::Python
        | Language::TypeScript
        | Language::Go
        | Language::Java
        | Language::CSharp
        | Language::Php
        | Language::Ruby
        | Language::Shell
        | Language::Kotlin
        | Language::Swift => None,
    }
}

/// The fixed install path alone cannot distinguish an older, incompatible
/// package in the correct directory. Check before publishing document bytes.
pub(super) fn identity(lang: Language, name: &str, version: &str) -> bool {
    matches!(
        (lang, name, version),
        (Language::Rust, "rust-analyzer", "0.3.3162-standalone")
            | (Language::Python, "ty", "1.5.0")
            | (
                Language::JavaScript
                    | Language::TypeScript
                    | Language::JavaScriptReact
                    | Language::TypeScriptReact,
                "typescript",
                "7.1.2"
            )
            | (Language::Go, "oms-go-diagnostics", "1")
    )
}

pub(super) fn recipe(lang: Language, root_uri: &str, doc_uri: &str) -> Option<Recipe> {
    Some(match lang {
        Language::Python => Recipe { clang_resource_dir:None, cpp_includes:Vec::new(),
            server: "ty", docs: "https://docs.astral.sh/ty/installation/", candidates: &[TY], argv: &["server"],
            env: &[("RAYON_NUM_THREADS", "2")], resources: &[], mode: Mode::Pull,
            init: json!({"untrustedWorkspace":true,"experimental":{"useUv":"off"}}),
            scope: "Single Python file and ty's bundled standard-library types; no project environment, project imports, uv, or plugins.",
        },
        Language::Rust => {
            // RA returns a misleading full/empty report for a missing root module.
            // Every isolated Rust epoch uses the same zero-length packaged marker;
            // only admitted didOpen/didChange bytes overlay it. The launcher checks
            // the pinned *open* file has length zero. The host waits for initial
            // quiescent/healthy serverStatus before submitting source bytes.
            let doc = reqwest::Url::parse(doc_uri).ok()?.to_file_path().ok()?;
            let root = reqwest::Url::parse(root_uri).ok()?.to_file_path().ok()?;
            if doc != std::path::Path::new(RUST_EMPTY) || doc.parent()? != root {return None;}
            Recipe { clang_resource_dir:None, cpp_includes:Vec::new(),
                server: "rust-analyzer", docs: "https://rust-analyzer.github.io/book/installation.html", candidates: &[RA], argv: &[],
                env: &[("RAYON_NUM_THREADS", "2")], resources: &[RUST_EMPTY], mode: Mode::Pull,
                init: json!({"linkedProjects":[{"crates":[{"root_module":doc.to_str()?,"edition":"2024","deps":[],"cfg":[],"env":{},"is_workspace_member":true}]}],
                    "cargo":{"sysroot":null,"buildScripts":{"enable":false,"useRustcWrapper":false}},"checkOnSave":false,
                    "procMacro":{"enable":false},"cachePriming":{"enable":false},"files":{"watcher":"client"},
                    "numThreads":2,"diagnostics":{"enable":true,"experimental":{"enable":true}}}),
                scope: "Detached Rust source; no Cargo, rustc, stdlib sources, external crates, build scripts, or procedural macros.",
            }
        },
        Language::JavaScript | Language::TypeScript | Language::JavaScriptReact | Language::TypeScriptReact => Recipe { clang_resource_dir:None, cpp_includes:Vec::new(),
            server: "TypeScript", docs: "https://www.npmjs.com/package/typescript/v/7.1.2", candidates: &[TSC],
            argv: &["--lsp", "--stdio"], env: GO_ENV, resources: TS_LIBRARY_FILES, mode: Mode::Pull,
            init: json!({"disablePushDiagnostics":true,"enableTelemetry":false,"runExternalCode":false,"logVerbosity":0,
                "userPreferences":{"tsserver":{"automaticTypeAcquisition":{"enabled":false}}}}),
            scope: "Single JS/JSX or TS/TSX file with the pinned compiler's standard libraries; no node_modules, project config, emit, plugins or type acquisition.",
        },
        Language::Go => Recipe { clang_resource_dir:None, cpp_includes:Vec::new(),
            server: "OMS Go diagnostics", docs: "https://github.com/akasakariko/oh-my-sakana/tree/main/tools/diagnostics/go", candidates: &[GO],
            argv: &[], env: GO_ENV, resources: &[], mode: Mode::Pull, init: json!({}),
            scope: "Single-file go/parser and go/types with embedded public standard-library exports; project modules and sibling source are not loaded.",
        },
        Language::C|Language::Cpp|Language::Java|Language::CSharp|Language::Php|Language::Ruby|Language::Shell|Language::Kotlin|Language::Swift => return None,
    })
}

// Frozen list of ordinary declaration files in Microsoft's platform-native
// 7.1.2 release. Do not replace with directory grants or runtime globbing.
macro_rules! ts_lib {
    ($name:literal) => {
        concat!("/opt/oms/diagnostics/typescript/7.1.2/lib/", $name)
    };
}
const TS_LIBRARY_FILES: &[&str] = &[
    ts_lib!("lib.d.ts"),
    ts_lib!("lib.decorators.d.ts"),
    ts_lib!("lib.decorators.legacy.d.ts"),
    ts_lib!("lib.dom.asynciterable.d.ts"),
    ts_lib!("lib.dom.d.ts"),
    ts_lib!("lib.dom.iterable.d.ts"),
    ts_lib!("lib.es2015.collection.d.ts"),
    ts_lib!("lib.es2015.core.d.ts"),
    ts_lib!("lib.es2015.d.ts"),
    ts_lib!("lib.es2015.generator.d.ts"),
    ts_lib!("lib.es2015.iterable.d.ts"),
    ts_lib!("lib.es2015.promise.d.ts"),
    ts_lib!("lib.es2015.proxy.d.ts"),
    ts_lib!("lib.es2015.reflect.d.ts"),
    ts_lib!("lib.es2015.symbol.d.ts"),
    ts_lib!("lib.es2015.symbol.wellknown.d.ts"),
    ts_lib!("lib.es2016.array.include.d.ts"),
    ts_lib!("lib.es2016.d.ts"),
    ts_lib!("lib.es2016.full.d.ts"),
    ts_lib!("lib.es2016.intl.d.ts"),
    ts_lib!("lib.es2017.arraybuffer.d.ts"),
    ts_lib!("lib.es2017.d.ts"),
    ts_lib!("lib.es2017.date.d.ts"),
    ts_lib!("lib.es2017.full.d.ts"),
    ts_lib!("lib.es2017.intl.d.ts"),
    ts_lib!("lib.es2017.object.d.ts"),
    ts_lib!("lib.es2017.sharedmemory.d.ts"),
    ts_lib!("lib.es2017.string.d.ts"),
    ts_lib!("lib.es2017.typedarrays.d.ts"),
    ts_lib!("lib.es2018.asyncgenerator.d.ts"),
    ts_lib!("lib.es2018.asynciterable.d.ts"),
    ts_lib!("lib.es2018.d.ts"),
    ts_lib!("lib.es2018.full.d.ts"),
    ts_lib!("lib.es2018.intl.d.ts"),
    ts_lib!("lib.es2018.promise.d.ts"),
    ts_lib!("lib.es2018.regexp.d.ts"),
    ts_lib!("lib.es2019.array.d.ts"),
    ts_lib!("lib.es2019.d.ts"),
    ts_lib!("lib.es2019.full.d.ts"),
    ts_lib!("lib.es2019.intl.d.ts"),
    ts_lib!("lib.es2019.object.d.ts"),
    ts_lib!("lib.es2019.string.d.ts"),
    ts_lib!("lib.es2019.symbol.d.ts"),
    ts_lib!("lib.es2020.bigint.d.ts"),
    ts_lib!("lib.es2020.d.ts"),
    ts_lib!("lib.es2020.date.d.ts"),
    ts_lib!("lib.es2020.full.d.ts"),
    ts_lib!("lib.es2020.intl.d.ts"),
    ts_lib!("lib.es2020.number.d.ts"),
    ts_lib!("lib.es2020.promise.d.ts"),
    ts_lib!("lib.es2020.sharedmemory.d.ts"),
    ts_lib!("lib.es2020.string.d.ts"),
    ts_lib!("lib.es2020.symbol.wellknown.d.ts"),
    ts_lib!("lib.es2021.d.ts"),
    ts_lib!("lib.es2021.full.d.ts"),
    ts_lib!("lib.es2021.intl.d.ts"),
    ts_lib!("lib.es2021.promise.d.ts"),
    ts_lib!("lib.es2021.string.d.ts"),
    ts_lib!("lib.es2021.weakref.d.ts"),
    ts_lib!("lib.es2022.array.d.ts"),
    ts_lib!("lib.es2022.d.ts"),
    ts_lib!("lib.es2022.error.d.ts"),
    ts_lib!("lib.es2022.full.d.ts"),
    ts_lib!("lib.es2022.intl.d.ts"),
    ts_lib!("lib.es2022.object.d.ts"),
    ts_lib!("lib.es2022.regexp.d.ts"),
    ts_lib!("lib.es2022.string.d.ts"),
    ts_lib!("lib.es2023.array.d.ts"),
    ts_lib!("lib.es2023.collection.d.ts"),
    ts_lib!("lib.es2023.d.ts"),
    ts_lib!("lib.es2023.full.d.ts"),
    ts_lib!("lib.es2023.intl.d.ts"),
    ts_lib!("lib.es2024.arraybuffer.d.ts"),
    ts_lib!("lib.es2024.collection.d.ts"),
    ts_lib!("lib.es2024.d.ts"),
    ts_lib!("lib.es2024.full.d.ts"),
    ts_lib!("lib.es2024.object.d.ts"),
    ts_lib!("lib.es2024.promise.d.ts"),
    ts_lib!("lib.es2024.regexp.d.ts"),
    ts_lib!("lib.es2024.sharedmemory.d.ts"),
    ts_lib!("lib.es2024.string.d.ts"),
    ts_lib!("lib.es2025.collection.d.ts"),
    ts_lib!("lib.es2025.d.ts"),
    ts_lib!("lib.es2025.float16.d.ts"),
    ts_lib!("lib.es2025.full.d.ts"),
    ts_lib!("lib.es2025.intl.d.ts"),
    ts_lib!("lib.es2025.iterator.d.ts"),
    ts_lib!("lib.es2025.promise.d.ts"),
    ts_lib!("lib.es2025.regexp.d.ts"),
    ts_lib!("lib.es2026.array.d.ts"),
    ts_lib!("lib.es2026.collection.d.ts"),
    ts_lib!("lib.es2026.d.ts"),
    ts_lib!("lib.es2026.error.d.ts"),
    ts_lib!("lib.es2026.full.d.ts"),
    ts_lib!("lib.es2026.iterator.d.ts"),
    ts_lib!("lib.es2026.json.d.ts"),
    ts_lib!("lib.es2026.math.d.ts"),
    ts_lib!("lib.es2026.typedarrays.d.ts"),
    ts_lib!("lib.es5.d.ts"),
    ts_lib!("lib.es6.d.ts"),
    ts_lib!("lib.esnext.d.ts"),
    ts_lib!("lib.esnext.date.d.ts"),
    ts_lib!("lib.esnext.decorators.d.ts"),
    ts_lib!("lib.esnext.disposable.d.ts"),
    ts_lib!("lib.esnext.full.d.ts"),
    ts_lib!("lib.esnext.intl.d.ts"),
    ts_lib!("lib.esnext.iterator.d.ts"),
    ts_lib!("lib.esnext.modulesource.d.ts"),
    ts_lib!("lib.esnext.promise.d.ts"),
    ts_lib!("lib.esnext.sharedmemory.d.ts"),
    ts_lib!("lib.esnext.temporal.d.ts"),
    ts_lib!("lib.scripthost.d.ts"),
    ts_lib!("lib.webworker.asynciterable.d.ts"),
    ts_lib!("lib.webworker.d.ts"),
    ts_lib!("lib.webworker.importscripts.d.ts"),
    ts_lib!("lib.webworker.iterable.d.ts"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_js_bootstrap_is_fixed_and_cannot_enable_type_acquisition() {
        let (name, kind, text) = bootstrap(Language::JavaScriptReact).unwrap();
        assert_eq!((name, kind), ("jsconfig.json", "json"));
        let config: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(config["compilerOptions"]["checkJs"], true);
        assert_eq!(config["typeAcquisition"]["enable"], false);
        assert_eq!(config["compilerOptions"]["types"], json!([]));
        assert!(bootstrap(Language::Python).is_none());
    }

    #[test]
    fn reject_wrong_peer_and_paths_outside_the_detached_view() {
        assert!(!identity(Language::TypeScript, "tsserver", "7.1.2"));
        assert!(!identity(Language::Python, "ty", "0.1.0"));
        assert!(recipe(
            Language::Rust,
            "file:///__oms_c_lsp_buffers/",
            "file:///outside/main.rs"
        )
        .is_none());
        assert!(recipe(
            Language::Rust,
            "file:///opt/oms/diagnostics/rust-analyzer/2026-12-21/standalone/",
            "file:///opt/oms/diagnostics/rust-analyzer/2026-12-21/standalone/lib.rs"
        )
        .is_some());
        assert_eq!(TS_LIBRARY_FILES.len(), 116);
        assert!(TS_LIBRARY_FILES.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(TS_LIBRARY_FILES.iter().all(|file| file.ends_with(".d.ts")));
    }
}
