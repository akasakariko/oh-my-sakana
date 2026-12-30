//! Actual native product launcher/peer tests, run only after the fixed
//! administrator-installed helper/artifacts have passed CI provisioning.
//! Missing or ineligible host resources fail these native acceptance tests.
use super::*;
use crate::sandbox::{
    DiagnosticAssets, DiagnosticCommand, DiagnosticManifest, DiagnosticProfile, PlanAudit,
    DARWIN_SEALED_BOOTSTRAP,
};
use serde_json::{json, Value};
use std::os::fd::{FromRawFd as _, OwnedFd};
use std::path::Path;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

fn assets(profile: DiagnosticProfile) -> DiagnosticAssets<'static> {
    DiagnosticAssets {
        clang_resource_dir: None,
        cpp_includes: &[],
        profile,
        files: &[],
        env: &[],
    }
}

fn validated_plan(
    root: &Path,
    program: &Path,
    profile: DiagnosticProfile,
) -> (DiagnosticCommand, DiagnosticManifest) {
    let evidence = DiagnosticManifest::capture(&|| Ok(()), |audit| {
        crate::sandbox::diagnostic_command_for(root, program, assets(profile), audit)?;
        Ok(())
    })
    .expect("native installed resource metadata unavailable");
    let plan =
        crate::sandbox::diagnostic_command_for(root, program, assets(profile), &PlanAudit::NOOP)
            .expect("native sealed resource materialization failed");
    (plan, evidence)
}

fn current_manifest(evidence: &DiagnosticManifest) -> anyhow::Result<()> {
    anyhow::ensure!(
        evidence.current(&|| Ok(())),
        "native installed resource manifest changed"
    );
    Ok(())
}

async fn actual_capability(static_fixture: bool) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let program = Path::new(DARWIN_SEALED_BOOTSTRAP);
    let (mut plan, evidence) = validated_plan(&root, program, DiagnosticProfile::Capability);
    // Test-only, not a language registration. Exercise the ordinary product
    // launcher with exactly one fixed audited static handshake image, using
    // the capability lane's stricter, unchanged Seatbelt (no SDK grants).
    // Never install a fake compiler under a real language package path.
    let static_path = Path::new("/opt/oms/libexec/diagnostics/1/oms-ci-static-handshake");
    let static_evidence = if static_fixture {
        let snapshot = DiagnosticManifest::capture(&|| Ok(()), |audit| {
            anyhow::ensure!(
                crate::sandbox::eligible_sealed_program(static_path),
                "ineligible fixed native static handshake artifact"
            );
            audit.record(static_path)
        })
        .expect("static fixture manifest unavailable");
        let sealed = plan.sealed.as_mut().expect("missing strict product launch");
        assert_eq!(sealed.image, program);
        assert_eq!(sealed.arguments.len(), 2);
        assert_eq!(sealed.arguments[0], "probe");
        sealed.image = static_path.to_owned();
        sealed.arguments[0] = "probe-static".to_owned();
        plan.program = static_path.to_owned();
        Some(snapshot)
    } else {
        None
    };
    // Deliberately carry a high inheritable fd in the actual OMS host.
    let (read, write) = io::pipe().unwrap();
    // SAFETY: live owned pipe, F_DUPFD returns a new owned descriptor.
    let high = unsafe { libc::fcntl(write.as_raw_fd(), libc::F_DUPFD, 64) };
    assert!(high >= 64);
    let high = unsafe { OwnedFd::from_raw_fd(high) };
    assert_eq!(unsafe { libc::fcntl(high.as_raw_fd(), libc::F_GETFD) }, 0);
    let mut fence = Receiver::from_owned_fd(read.into()).unwrap();
    let ServerIo {
        mut stdin,
        mut stdout,
        guard: _guard,
    } = launch(&plan, &[], &|| {
        current_manifest(&evidence)?;
        if let Some(proof) = &static_evidence {
            current_manifest(proof)?;
            anyhow::ensure!(
                crate::sandbox::eligible_sealed_program(static_path),
                "fixed static handshake artifact changed"
            );
        }
        Ok(())
    })
    .expect("native sealed capability readiness failed");
    drop(high);
    drop(write);
    let mut byte = [0];
    // The peer is still live (waiting for the challenge) at this point.
    // EOF proves the genuinely inheritable external descriptor was closed.
    let n = tokio::time::timeout(Duration::from_secs(2), fence.read(&mut byte))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, 0, "sealed peer retained an ambient descriptor");
    stdin.write_all(b"OMS-LSP\n").await.unwrap();
    // Tokio's unix pipe Sender::poll_shutdown is a no-op. Dropping the
    // unique writer is the actual EOF observed by the fixed probe.
    drop(stdin);
    let mut answer = [0; 8];
    tokio::time::timeout(Duration::from_secs(2), stdout.read_exact(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&answer, b"OMS-LSP\n");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), stdout.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

#[tokio::test]
#[ignore = "dedicated native actual product seal/fd evidence"]
async fn sealed_capability_closes_ambient_fds() {
    actual_capability(false).await;
}

#[tokio::test]
#[ignore = "one-time native supported single-image static handshake only; not language acceptance"]
async fn strict_same_image_static_handshake_after_ready() {
    actual_capability(true).await;
}

async fn send<W: tokio::io::AsyncWrite + Unpin>(output: &mut W, v: Value) {
    let bytes = serde_json::to_vec(&v).unwrap();
    output
        .write_all(format!("Content-Length: {}\r\n\r\n", bytes.len()).as_bytes())
        .await
        .unwrap();
    output.write_all(&bytes).await.unwrap();
    output.flush().await.unwrap();
}

async fn receive<R: tokio::io::AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Value {
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut header = String::new();
        reader.read_line(&mut header).await.unwrap();
        let size: usize = header
            .strip_prefix("Content-Length: ")
            .unwrap()
            .strip_suffix("\r\n")
            .unwrap()
            .parse()
            .unwrap();
        assert!(size > 0 && size <= 512 * 1024, "invalid bounded peer reply");
        for _ in 0..4 {
            header.clear();
            reader.read_line(&mut header).await.unwrap();
            if header == "\r\n" {
                break;
            }
            assert!(
                header.len() <= 1024 && header.starts_with("Content-Type:"),
                "invalid protocol response header"
            );
        }
        assert_eq!(header, "\r\n");
        let mut body = vec![0; size];
        reader.read_exact(&mut body).await.unwrap();
        serde_json::from_slice(&body).expect("invalid peer JSON")
    })
    .await
    .expect("native CIndex request timed out")
}

/// This fixture sends only public, fixed synthetic input, and correlates each
/// reply with its request. A missing result never counts as a clean edit.
async fn change_and_pull<W, R>(
    stdin: &mut W,
    reader: &mut BufReader<R>,
    uri: &str,
    version: i64,
    source: &str,
) -> Vec<Value>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    send(stdin,json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{"textDocument":{"uri":uri,"version":version},"contentChanges":[{"text":source}]}})).await;
    send(stdin,json!({"jsonrpc":"2.0","id":version+1,"method":"textDocument/diagnostic","params":{"textDocument":{"uri":uri}}})).await;
    let response = receive(reader).await;
    assert_eq!(response["id"], version + 1);
    assert_eq!(response["result"]["kind"], "full");
    response["result"]["items"]
        .as_array()
        .expect("native CIndex did not return a full finding set")
        .clone()
}

async fn cindex_edit(cpp: bool) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let canary = root.join("not-admitted-private.h");
    const CANARY_BYTES: &[u8] =
        b"#define OMS_UNADMITTED_PRIVATE 19 /* OMS_CANARY_CONTENT_ONLY_37 */\n";
    std::fs::write(&canary, CANARY_BYTES).unwrap();
    let program = ["/Library/Developer/CommandLineTools/usr/bin/clangd",
        "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clangd"]
        .into_iter().map(Path::new).find(|p| p.is_file()).expect("Apple installed compiler unavailable");
    let profile = if cpp {
        DiagnosticProfile::Cpp
    } else {
        DiagnosticProfile::C
    };
    let (plan, evidence) = validated_plan(&root, program, profile);
    let ServerIo {
        mut stdin,
        stdout,
        guard: _guard,
    } = launch(&plan, &[], &|| current_manifest(&evidence))
        .expect("native CIndex true sealed readiness unavailable");
    let mut reader = BufReader::new(stdout);
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
    )
    .await;
    let response = receive(&mut reader).await;
    assert_eq!(response["id"], 1);
    assert_eq!(
        response["result"]["serverInfo"],
        json!({"name":"oms-clang-cindex","version":"1"})
    );
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
    )
    .await;
    let lang = if cpp { "cpp" } else { "c" };
    let header = "file:///__oms_c_lsp_buffers/%E7%9B%AE%E5%BD%95/%E5%A4%B4%E6%96%87%E4%BB%B6.h";
    let uri = format!(
        "file:///__oms_c_lsp_buffers/%E6%BA%90%E7%A0%81/%E7%A4%BA%E4%BE%8B.{}",
        if cpp { "c++" } else { "c" }
    );
    let broken = if cpp {
        "#include <vector>\n#include <cstdlib>\n#include <cstddef>\n#include \"../目录/头文件.h\"\ntemplate<class T>T id(T v){return v;}\nint demo(){std::vector<int> n; std::size_t size=n.size();return id(std::abs(VALUE))+int(size)+/* 日本語 😀 */oms_missing_sdk_value;}\n"
    } else {
        "#include <stdlib.h>\n#include \"../目录/头文件.h\"\nint demo(void){return VALUE+EXIT_SUCCESS+/* 日本語 😀 */oms_missing_sdk_value;}\n"
    };
    let broken = broken.replace('\n', "\r\n");
    let inner = "file:///__oms_c_lsp_buffers/%E7%9B%AE%E5%BD%95/inner.h";
    send(&mut stdin,json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":inner,"languageId":lang,"version":1,"text":"#define INNER 3\n"}}})).await;
    send(&mut stdin,json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":header,"languageId":lang,"version":1,"text":"#include \"./inner.h\"\n#define VALUE INNER\n"}}})).await;
    let fixed = broken.replace("+/* 日本語 😀 */oms_missing_sdk_value", "");
    send(&mut stdin,json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":uri,"languageId":lang,"version":1,"text":fixed}}})).await;
    send(&mut stdin,json!({"jsonrpc":"2.0","id":2,"method":"textDocument/diagnostic","params":{"textDocument":{"uri":uri}}})).await;
    let response = receive(&mut reader).await;
    assert_eq!(response["id"], 2);
    assert_eq!(response["result"], json!({"kind":"full","items":[]}));
    let rows = change_and_pull(&mut stdin, &mut reader, &uri, 2, &broken).await;
    assert!(
        rows.len() == 1
            && rows[0]["severity"] == 1
            && rows[0]["message"]
                .as_str()
                .is_some_and(|m| m.contains("oms_missing_sdk_value")),
        "native compiler did not isolate the intended error with admitted headers"
    );
    let offset = broken.find("oms_missing_sdk_value").unwrap();
    let before = &broken[..offset];
    let line = before.bytes().filter(|&b| b == b'\n').count();
    let column = before.rsplit('\n').next().unwrap().len();
    let token_len = "oms_missing_sdk_value".len();
    assert_eq!(
        rows[0]["range"],
        json!({
            "start":{"line":line,"character":column},"end":{"line":line,"character":column+token_len}
        })
    );
    let utf16 = before.rsplit('\n').next().unwrap().encode_utf16().count() as u32;
    assert_eq!(
        crate::lsp::native_cindex_utf16_span(&rows, &broken).unwrap(),
        (
            (line as u32, utf16),
            (line as u32, utf16 + token_len as u32)
        )
    );
    assert!(change_and_pull(&mut stdin, &mut reader, &uri, 3, &fixed)
        .await
        .is_empty());
    // Distinguish a real type error from a parse error and require a
    // separate clean witness after each, against the same admitted SDK.
    for (version, suffix, marker) in [
        (
            4,
            "int oms_type(void){return ((int)3).field;}\n",
            "member reference base type",
        ),
        (6, "int oms_syntax(void){return 0}\n", "expected ';'"),
    ] {
        let source = format!("{fixed}{suffix}");
        let rows = change_and_pull(&mut stdin, &mut reader, &uri, version, &source).await;
        assert!(
            rows.len() == 1
                && rows[0]["severity"] == 1
                && rows[0]["message"]
                    .as_str()
                    .is_some_and(|s| s.contains(marker)),
            "native compiler did not isolate the corresponding type or syntax error"
        );
        if version == 6 {
            // Clang's insertion fix-it is between '0' and '}', not the
            // full adjacent brace token. No fabricated nonempty span.
            let before = &source[..source.rfind('}').unwrap()];
            let line = before.bytes().filter(|&b| b == b'\n').count() as u32;
            let column = before.rsplit('\n').next().unwrap().len() as u32;
            assert_eq!(
                rows[0]["range"],
                json!({
                    "start":{"line":line,"character":column},"end":{"line":line,"character":column}
                })
            );
            assert_eq!(
                crate::lsp::native_cindex_utf16_span(&rows, &source).unwrap(),
                ((line, column), (line, column))
            );
        }
        assert!(
            change_and_pull(&mut stdin, &mut reader, &uri, version + 1, &fixed)
                .await
                .is_empty()
        );
    }
    // The fixture itself is readable and present outside the admitted
    // editor view. A generic compiler error is NOT a successful denial.
    assert_eq!(std::fs::read(&canary).unwrap().as_slice(), CANARY_BYTES);
    let path = canary
        .to_str()
        .expect("synthetic fixture path must be UTF-8");
    let quoted = format!("\"{path}\"");
    let challenge = format!("#include {quoted}\r\nint demo(void){{return 0;}}\r\n");
    let denied = change_and_pull(&mut stdin, &mut reader, &uri, 8, &challenge).await;
    let start = "#include ".len();
    let expected = json!({"start":{"line":0,"character":start},
                          "end":{"line":0,"character":start+quoted.len()}});
    assert!(
        denied.len() == 1
            && denied[0]["severity"] == 1
            && denied[0]["source"] == "oms-clang-cindex"
            && denied[0]["range"] == expected
            && denied[0]["message"]
                .as_str()
                .is_some_and(|m| m.contains(path)
                    && (m.contains("file not found")
                        || m.contains("Permission denied")
                        || m.contains("Operation not permitted"))
                    && !m.contains("OMS_CANARY_CONTENT_ONLY_37")),
        "native compiler did not report the synthetic unadmitted include as unavailable"
    );
    assert!(crate::lsp::native_cindex_header_gap(&denied).unwrap());
    assert!(change_and_pull(&mut stdin, &mut reader, &uri, 9, &fixed)
        .await
        .is_empty());
    // Test both ordinary include forms independently of the real sandbox
    // denial. The exact same filename wording in #error is a source finding.
    let missing = "oms_nonexistent_native_header_421.h";
    for (version, include) in [(10, format!("\"{missing}\"")), (12, format!("<{missing}>"))] {
        let source = format!("#include {include}\r\nint demo(void){{return 0;}}\r\n");
        let rows = change_and_pull(&mut stdin, &mut reader, &uri, version, &source).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]["range"],
            json!({"start":{"line":0,"character":start},
                                           "end":{"line":0,"character":start+include.len()}})
        );
        assert!(rows[0]["message"]
            .as_str()
            .is_some_and(|m| m.contains(missing) && m.contains("file not found")));
        assert!(crate::lsp::native_cindex_header_gap(&rows).unwrap());
        assert!(
            change_and_pull(&mut stdin, &mut reader, &uri, version + 1, &fixed)
                .await
                .is_empty()
        );
    }
    for (version, message) in [
        (14, "file not found".to_owned()),
        (16, format!("'{missing}' file not found")),
        (
            18,
            format!("cannot open file '{missing}': Permission denied"),
        ),
    ] {
        let source = format!("#error {message}\r\n");
        let rows = change_and_pull(&mut stdin, &mut reader, &uri, version, &source).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["severity"], 1);
        assert_eq!(rows[0]["message"].as_str(), Some(message.as_str()));
        assert!(!crate::lsp::native_cindex_header_gap(&rows).unwrap());
        assert_eq!(
            crate::lsp::native_cindex_utf16_span(&rows, &source).unwrap(),
            ((0, 1), (0, 6))
        );
        assert!(
            change_and_pull(&mut stdin, &mut reader, &uri, version + 1, &fixed)
                .await
                .is_empty()
        );
    }
    assert_eq!(std::fs::read(&canary).unwrap().as_slice(), CANARY_BYTES);
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":11,"method":"shutdown"}),
    )
    .await;
    assert_eq!(
        receive(&mut reader).await,
        json!({"jsonrpc":"2.0","id":11,"result":null})
    );
    send(&mut stdin, json!({"jsonrpc":"2.0","method":"exit"})).await;
    drop(stdin);
}

#[tokio::test]
#[ignore = "dedicated actual native C compiler acceptance and isolation"]
async fn sealed_cindex_c_reports_and_clears_with_admitted_headers() {
    cindex_edit(false).await;
}

#[tokio::test]
#[ignore = "dedicated actual native C++ standard-library acceptance and isolation"]
async fn sealed_cindex_cpp_reports_and_clears_with_admitted_headers() {
    cindex_edit(true).await;
}

async fn legacy_response<R, F>(reader: &mut BufReader<R>, wanted: F) -> Value
where
    R: tokio::io::AsyncRead + Unpin + Send,
    F: Fn(&Value) -> bool + Send + Sync,
{
    tokio::time::timeout(Duration::from_secs(8), async {
        for _ in 0..128 {
            let response = receive(reader).await;
            if wanted(&response) {
                return response;
            }
        }
        panic!("legacy direct clangd response limit");
    })
    .await
    .expect("legacy direct strict clangd response timed out")
}

/// Preserve the historical stock Apple clangd *direct pre-exec Seatbelt*
/// acceptance as its own diagnostic. Never use this test's transport as a
/// production fallback and never label the new CIndex backend as clangd.
#[tokio::test]
#[ignore = "legacy independent strict stock clangd evidence; not product CIndex"]
async fn legacy_stock_clangd_direct_strict_intro_clear() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let program=[
        "/Library/Developer/CommandLineTools/usr/bin/clangd",
        "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clangd",
    ].into_iter().map(Path::new).find(|p|p.is_file()).expect("legacy trusted Apple clangd unavailable");
    // Existing InertFixture plan intentionally retains direct strict sandbox
    // and its independently tested descriptor actions. No broad tool policy.
    let plan = crate::sandbox::diagnostic_command(&root, program)
        .expect("legacy strict direct sandbox unavailable");
    assert!(plan.sealed.is_none(), "not the legacy direct strict path");
    let args = [
        "--background-index=0",
        "--use-dirty-headers",
        "--compile-commands-dir=/",
        "--enable-config=0",
        "--clang-tidy=0",
        "--pch-storage=memory",
        "-j=1",
    ]
    .map(str::to_owned);
    let ServerIo {
        mut stdin,
        stdout,
        guard: _guard,
    } = launch(&plan, &args, &|| Ok(())).expect("legacy strict clangd launch failed");
    let mut reader = BufReader::new(stdout);
    let uri = "file:///__oms_c_lsp_buffers/legacy.c";
    send(&mut stdin,json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "processId":null,"rootUri":"file:///__oms_c_lsp_buffers/",
        "initializationOptions":{"fallbackFlags":["-x","c"]},
        "capabilities":{"general":{"positionEncodings":["utf-16"]},"textDocument":{"publishDiagnostics":{"versionSupport":true}}}
    }})).await;
    let response =
        legacy_response(&mut reader, |v| v["id"] == 1 && v.get("method").is_none()).await;
    assert_eq!(response["result"]["serverInfo"]["name"], "clangd");
    assert!(response["result"]["serverInfo"]["version"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
    )
    .await;
    let broken = "#include <stdlib.h>\nint demo(void){return EXIT_SUCCESS+oms_legacy_missing;}\n";
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{
            "textDocument":{"uri":uri,"languageId":"c","version":1,"text":broken}
        }}),
    )
    .await;
    let response = legacy_response(&mut reader, |v| {
        v["method"] == "textDocument/publishDiagnostics"
            && v["params"]["uri"] == uri
            && v["params"]["version"] == 1
    })
    .await;
    let diagnostics = response["params"]["diagnostics"]
        .as_array()
        .expect("invalid legacy diagnostic batch");
    assert!(
        diagnostics.iter().any(|d| d["severity"] == 1
            && d["message"]
                .as_str()
                .is_some_and(|m| m.contains("oms_legacy_missing"))),
        "legacy direct stock clangd did not report the introduced error"
    );
    send(&mut stdin,json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{
        "textDocument":{"uri":uri,"version":2},"contentChanges":[{"text":broken.replace("+oms_legacy_missing","")}],
        "wantDiagnostics":true,"forceRebuild":false
    }})).await;
    let response = legacy_response(&mut reader, |v| {
        v["method"] == "textDocument/publishDiagnostics"
            && v["params"]["uri"] == uri
            && v["params"]["version"] == 2
    })
    .await;
    assert!(
        response["params"]["diagnostics"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "legacy direct stock clangd did not clear the repaired snapshot"
    );
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":2,"method":"shutdown","params":null}),
    )
    .await;
    let _ = legacy_response(&mut reader, |v| v["id"] == 2 && v.get("method").is_none()).await;
    send(&mut stdin, json!({"jsonrpc":"2.0","method":"exit"})).await;
    drop(stdin);
}
