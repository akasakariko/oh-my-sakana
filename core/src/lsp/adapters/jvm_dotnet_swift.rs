//! Build-time-owned, fixed diagnostic peers. No system JVM/dotnet/Swift project discovery.
use super::{Language, Mode, Recipe};
use serde_json::Value;

#[cfg(target_os = "macos")]
macro_rules! dso {
    () => {
        ".dylib"
    };
}
#[cfg(not(target_os = "macos"))]
macro_rules! dso {
    () => {
        ".so"
    };
}
macro_rules! jvm_resources {
    ($p:literal $(, $extra:literal)*) => { &[
        concat!($p, "/peer.jar"), concat!($p, "/gson.jar"), concat!($p, "/jdk/lib/modules"),
        concat!($p, "/jdk/lib/jrt-fs.jar"), concat!($p, "/jdk/conf/security/java.security"),
        concat!($p, "/jdk/lib/server/libjvm", dso!()), concat!($p, "/jdk/lib/libjava", dso!()),
        concat!($p, "/jdk/lib/libjimage", dso!()), concat!($p, "/jdk/lib/libverify", dso!()),
        concat!($p, "/jdk/lib/libnio", dso!()), concat!($p, "/jdk/lib/libnet", dso!()),
        concat!($p, "/jdk/lib/libzip", dso!()) $(, concat!($p,"/",$extra))*
    ] };
}
// .NET NativeAOT dynamically loads OpenSSL to hash metadata. No certificate stores, configuration,
// sockets, assemblies, dotnet host, project or broader runtime directories are exposed.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const ROSLYN_FILES: &[&str] = &[
    "/usr/lib/x86_64-linux-gnu/libssl.so.3",
    "/usr/lib/x86_64-linux-gnu/libcrypto.so.3",
];
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const ROSLYN_FILES: &[&str] = &[
    "/usr/lib/aarch64-linux-gnu/libssl.so.3",
    "/usr/lib/aarch64-linux-gnu/libcrypto.so.3",
];
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
const ROSLYN_FILES: &[&str] = &[];
// Kept in lockstep with tools/diagnostics/swift/linux-x86_64.files (including the separately
// prebuilt standard SwiftShims PCM). Darwin arm64 has a separate fixed InProc-only manifest.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const SWIFT_FILES: &[&str] = &[
    "/opt/oms/diagnostics/swift/1/SwiftShims.pcm",
    "/opt/oms/diagnostics/swift/1/usr/lib/libsourcekitdInProc.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftBasicFormat.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftCompilerPluginMessageHandling.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftDiagnostics.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftIDEUtils.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftIfConfig.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftLexicalLookup.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftOperators.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftParser.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftParserDiagnostics.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftSyntax.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftSyntaxBuilder.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftSyntaxMacroExpansion.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftSyntaxMacros.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/linux/Swift.swiftmodule/x86_64-unknown-linux-gnu.swiftmodule",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/linux/SwiftOnoneSupport.swiftmodule/x86_64-unknown-linux-gnu.swiftmodule",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/linux/_Concurrency.swiftmodule/x86_64-unknown-linux-gnu.swiftmodule",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/linux/_StringProcessing.swiftmodule/x86_64-unknown-linux-gnu.swiftmodule",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/linux/libBlocksRuntime.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/linux/libdispatch.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/linux/libswiftCore.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/linux/libswiftGlibc.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/linux/libswift_Concurrency.so",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/AssertionReporting.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/CoreFoundationShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/EmbeddedShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/FoundationShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/GlobalObjects.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/HeapObject.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/KeyPath.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/LibcOverlayShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/LibcShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/MetadataSections.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/ObjCShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/Random.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/RefCount.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/Reflection.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/RuntimeShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/RuntimeStubs.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/SwiftStdbool.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/SwiftStddef.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/SwiftStdint.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/System.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/Target.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/ThreadLocalStorage.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/UnicodeData.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/Visibility.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/_SwiftConcurrency.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/_SwiftDistributed.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/_SynchronizationShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/module.modulemap",
];
// All vendor members in this finite list are ordinary files in the official 6.2.2 Mac package BOM.
// No Apple SDK or XPC framework, cache directory, Package.swift or host toolchain is made readable.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const SWIFT_FILES: &[&str] = &[
    "/opt/oms/diagnostics/swift/1/SwiftShims.pcm",
    "/opt/oms/diagnostics/swift/1/usr/lib/sourcekitdInProc.framework/Versions/A/sourcekitdInProc",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftBasicFormat.dylib",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftCompilerPluginMessageHandling.dylib",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftDiagnostics.dylib",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftIDEUtils.dylib",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftIfConfig.dylib",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftLexicalLookup.dylib",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftOperators.dylib",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftParser.dylib",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftParserDiagnostics.dylib",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftSyntax.dylib",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftSyntaxBuilder.dylib",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftSyntaxMacroExpansion.dylib",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/host/compiler/lib_CompilerSwiftSyntaxMacros.dylib",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/macosx/Swift.swiftmodule/arm64-apple-macos.swiftmodule",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/macosx/SwiftOnoneSupport.swiftmodule/arm64-apple-macos.swiftmodule",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/macosx/_Concurrency.swiftmodule/arm64-apple-macos.swiftmodule",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/macosx/_StringProcessing.swiftmodule/arm64-apple-macos.swiftmodule",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/AssertionReporting.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/CoreFoundationShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/EmbeddedShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/FoundationShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/GlobalObjects.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/HeapObject.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/KeyPath.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/LibcOverlayShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/LibcShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/MetadataSections.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/ObjCShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/Random.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/RefCount.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/Reflection.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/RuntimeShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/RuntimeStubs.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/SwiftStdbool.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/SwiftStddef.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/SwiftStdint.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/System.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/Target.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/ThreadLocalStorage.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/UnicodeData.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/Visibility.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/_SwiftConcurrency.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/_SwiftDistributed.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/_SynchronizationShims.h",
    "/opt/oms/diagnostics/swift/1/usr/lib/swift/shims/module.modulemap",
];
pub(super) fn identity(lang: Language, name: &str, version: &str) -> bool {
    version == "1"
        && matches!(
            (lang, name),
            (Language::Java, "oms-javac")
                | (Language::Kotlin, "oms-k2")
                | (Language::CSharp, "oms-roslyn")
                | (Language::Swift, "oms-sourcekit")
        )
}
pub(super) fn recipe(lang: Language, _root_uri: &str, _doc_uri: &str) -> Option<Recipe> {
    let (server, docs, candidates, resources, scope): (_, _, &'static [&'static str], &'static [&'static str], _) = match lang {
        Language::Java => ("java", "https://github.com/akasakariko/oh-my-sakana/tree/main/tools/diagnostics/java",
            &["/opt/oms/diagnostics/java/1/oms-javac"], jvm_resources!("/opt/oms/diagnostics/java/1"),
            "standalone Java 21 source; JDK references only, no processors or build"),
        Language::CSharp => ("csharp", "https://github.com/akasakariko/oh-my-sakana/tree/main/tools/diagnostics/csharp",
            &["/opt/oms/diagnostics/csharp/1/oms-roslyn"], ROSLYN_FILES,
            "standalone C# 14 source; embedded .NET 10 base references, no project or analyzers"),
        Language::Kotlin => ("kotlin", "https://github.com/akasakariko/oh-my-sakana/tree/main/tools/diagnostics/kotlin",
            &["/opt/oms/diagnostics/kotlin/1/oms-k2"],
            jvm_resources!("/opt/oms/diagnostics/kotlin/1", "kotlin-compiler.jar", "kotlin-stdlib.jar",
                "kotlinx-coroutines-core-jvm.jar", "annotations-13.0.jar"),
            "standalone Kotlin/JVM 2.2.21 source; JDK and Kotlin standard library, no scripts or build"),
        #[cfg(any(all(target_os="linux",target_arch="x86_64"),all(target_os="macos",target_arch="aarch64")))]
        Language::Swift => ("swift","https://github.com/akasakariko/oh-my-sakana/tree/main/tools/diagnostics/swift",
            &["/opt/oms/diagnostics/swift/1/oms-sourcekit"],SWIFT_FILES,
            "standalone Swift 6.2.2 source, pinned standard library only; no package, build, plugins or macros"),
        _ => return None,
    };
    Some(Recipe {
        clang_resource_dir: None,
        cpp_includes: Vec::new(),
        server,
        docs,
        candidates,
        argv: &[],
        env: if lang == Language::Swift {
            &[
                ("HOME", "/__oms_c_lsp_buffers"),
                ("XDG_CACHE_HOME", "/__oms_c_lsp_buffers"),
            ]
        } else {
            &[]
        },
        resources,
        mode: Mode::Pull,
        init: Value::Null,
        scope,
    })
}
