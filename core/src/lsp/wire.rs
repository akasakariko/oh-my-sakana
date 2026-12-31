//! Bounded stdio LSP, supporting versioned push diagnostics. The caller puts a
//! single deadline/cancellation boundary around writes, initialization and reads.
use super::adapters::{self, Language, Mode, Recipe};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::pin::Pin;

use anyhow::{anyhow, ensure, Context as _, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};

use crate::mcp::stdio::ChildGuard;

const MAX_FRAME: usize = 2 * 1024 * 1024;
const MAX_HEADER: usize = 4096;
const MAX_MESSAGES: usize = 128;
const MAX_DIAGNOSTICS: usize = 256;
const MAX_OPEN: usize = 8;

type Input = Pin<Box<dyn AsyncRead + Send + Unpin>>;
type Output = Pin<Box<dyn AsyncWrite + Send + Unpin>>;

pub(super) struct Wire {
    input: BufReader<Input>,
    output: Output,
    _guard: Option<ChildGuard>,
    ts_registration: bool,
}

impl Wire {
    #[cfg(test)]
    pub(super) fn open(program: &Path, root: &Path) -> Result<Self> {
        let mut spec = adapters::recipe(Language::C, "", "").context("missing clangd recipe")?;
        adapters::complete_installed(Language::C, root, program, &mut spec, &|| Ok(()))?;
        Self::open_for(program, root, Language::C, &spec, &|| Ok(()), &|| Ok(()))
    }

    pub(super) fn open_for(
        program: &Path,
        root: &Path,
        language: Language,
        spec: &Recipe,
        progress: &dyn Fn() -> Result<()>,
        authorize: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        let args: Vec<_> = spec.argv.iter().map(|s| (*s).to_owned()).collect();
        let assets = Self::assets(language, spec);
        let io = crate::mcp::stdio::diagnostic_io_for(
            program, &args, root, assets, progress, authorize,
        )?;
        Ok(Self {
            input: BufReader::new(io.stdout),
            output: io.stdin,
            _guard: Some(io.guard),
            ts_registration: false,
        })
    }

    pub(super) fn assets(
        language: Language,
        spec: &Recipe,
    ) -> crate::sandbox::DiagnosticAssets<'_> {
        crate::sandbox::DiagnosticAssets {
            clang_resource_dir: spec.clang_resource_dir.as_deref(),
            cpp_includes: &spec.cpp_includes,
            profile: language.profile(),
            files: spec.resources,
            env: spec.env,
        }
    }
    #[cfg(test)]
    pub(super) fn fixture(input: Input, output: Output) -> Self {
        Self {
            input: BufReader::new(input),
            output,
            _guard: None,
            ts_registration: false,
        }
    }

    pub(super) async fn send(&mut self, value: &Value) -> Result<()> {
        let body = serde_json::to_vec(value)?;
        ensure!(body.len() <= MAX_FRAME, "frame too large");
        self.output
            .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
            .await?;
        self.output.write_all(&body).await?;
        Ok(self.output.flush().await?)
    }

    /// A full frame may span multiple pipe writes. Revoke the remainder
    /// after any wait; the caller discards this partially framed peer.
    async fn send_document(
        &mut self,
        value: &Value,
        guard: Option<&super::Admission>,
    ) -> Result<()> {
        let Some(admission) = guard else {
            return self.send(value).await;
        };
        let body = serde_json::to_vec(value)?;
        ensure!(body.len() <= MAX_FRAME, "frame too large");
        admission.check().await?;
        self.output
            .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
            .await?;
        let mut remaining = body.as_slice();
        while !remaining.is_empty() {
            // AsyncWrite may block even on the first attempted byte. Each
            // wake must regain authority, not just calls to write().
            let sent = admitted_poll(admission, |cx| {
                self.output.as_mut().poll_write(cx, remaining)
            })
            .await?;
            ensure!(sent != 0, "closed diagnostic pipe");
            remaining = &remaining[sent..];
        }
        admitted_poll(admission, |cx| self.output.as_mut().poll_flush(cx)).await?;
        admission.progress()
    }
    pub(super) async fn next(&mut self) -> Result<Value> {
        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            ensure!(header.len() < MAX_HEADER, "oversize headers");
            header.push(self.input.read_u8().await?);
        }
        let mut len = None;
        for line in std::str::from_utf8(&header)?.trim_end().split("\r\n") {
            let (name, value) = line.split_once(':').context("invalid LSP header")?;
            if name.eq_ignore_ascii_case("Content-Length") {
                ensure!(len.is_none(), "duplicate length");
                len = Some(value.trim().parse::<usize>()?);
            }
        }
        let len = len
            .filter(|n| *n != 0 && *n <= MAX_FRAME)
            .context("invalid frame size")?;
        let mut bytes = vec![0; len];
        self.input.read_exact(&mut bytes).await?;
        let value: Value = serde_json::from_slice(&bytes)?;
        ensure!(
            value.get("jsonrpc") == Some(&json!("2.0")),
            "invalid protocol"
        );
        Ok(value)
    }

    async fn await_message<F>(&mut self, accept: F) -> Result<Value>
    where
        F: Fn(&Value) -> bool,
    {
        for _ in 0..MAX_MESSAGES {
            let msg = self.next().await?;
            if msg.get("method").is_some() && msg.get("id").is_some() {
                // No server-initiated actions (applyEdit, commands, network,
                // settings, etc.) are implemented. Never run a request.
                let id = &msg["id"];
                ensure!(
                    id.as_i64().is_some() || id.as_str().is_some_and(|s| s.len() <= 128),
                    "invalid request id"
                );
                if self.ts_registration
                    && msg["method"] == "client/registerCapability"
                    && msg["params"]
                        == json!({"registrations":[{"id":"typescript-config-watch-id","method":"workspace/didChangeConfiguration","registerOptions":{"section":["js/ts","typescript","javascript","editor"]}}]})
                {
                    // A registration receipt is not permission to read any
                    // user configuration or to install a watcher.
                    self.send(&json!({"jsonrpc":"2.0","id":id,"result":null}))
                        .await?;
                } else {
                    self.send(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported"}})).await?;
                }
            } else if accept(&msg) {
                return Ok(msg);
            }
        }
        Err(anyhow!("no matching response within message limit"))
    }
}

async fn admitted_poll<T>(
    admission: &super::Admission,
    mut attempt: impl FnMut(&mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<T>>,
) -> Result<T> {
    use std::future::{poll_fn, Future as _};
    use std::task::{ready, Poll};
    let mut check = Box::pin(admission.check());
    poll_fn(|cx| {
        ready!(check.as_mut().poll(cx))?;
        match attempt(cx) {
            Poll::Pending => {
                check = Box::pin(admission.check());
                Poll::Pending
            }
            Poll::Ready(Ok(v)) => Poll::Ready(Ok(v)),
            Poll::Ready(Err(e)) => Poll::Ready(Err(e.into())),
        }
    })
    .await
}
#[derive(Deserialize, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Position {
    pub(super) line: u32,
    pub(super) character: u32,
}
#[derive(Deserialize, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Range {
    pub(super) start: Position,
    pub(super) end: Position,
}
#[derive(Deserialize, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Diagnostic {
    pub(super) range: Range,
    pub(super) severity: Option<u8>,
    pub(super) message: String,
}

#[derive(Default)]
pub(super) struct Findings {
    pub(super) rows: BTreeSet<Diagnostic>,
    pub(super) incomplete: bool,
    // Count raw wire entries, not distinct findings: the omitted tail isn't
    // validated, retained, or used as evidence for this document version.
    pub(super) omitted: usize,
}

/// clangd attributes a fatal error in a dependency to the including source.
/// In either case nothing downstream proves a source error was added or fixed.
/// Check the whole bounded frame, not just the retained display/sample rows.
fn require_complete_header_view(language: Language, cindex: bool, rows: &Value) -> Result<()> {
    if cindex && language.clang() {
        // Only the verified Apple CIndex peer uses this typed contract. A
        // user's #error may contain the exact compiler's include-error text.
        // Demand an explicit code on every row; an older or malformed peer
        // must not silently turn an incomplete view into a clean baseline.
        let mut blocked = false;
        for d in rows.as_array().context("invalid CIndex diagnostics")? {
            ensure!(d["source"] == "oms-clang-cindex", "invalid CIndex source");
            match d["code"].as_str() {
                Some("oms_cindex_diagnostic") => {}
                Some("oms_cindex_header_view") => {
                    ensure!(
                        d["severity"].as_u64() == Some(1),
                        "invalid CIndex dependency diagnostic"
                    );
                    blocked = true;
                }
                _ => return Err(anyhow!("invalid CIndex diagnostic code")),
            }
        }
        ensure!(!blocked, super::Unavailable::HeaderView);
        return Ok(());
    }
    // Preserve the historical non-CIndex (clangd) diagnostic contract.
    let blocked = language.clang()
        && rows.as_array().is_some_and(|ds| {
            ds.iter().any(|d| {
                let code = d["code"].as_str();
                code.is_some_and(|c| c.contains("file_not_found"))
                    || (code.is_none()
                        && d["severity"].as_u64() == Some(1)
                        && d["message"]
                            .as_str()
                            .is_some_and(|s| s.contains("file not found")))
            })
        });
    ensure!(!blocked, super::Unavailable::HeaderView);
    Ok(())
}

fn findings(value: &Value, text: &str, encoding: Encoding) -> Result<Findings> {
    let entries = value.as_array().context("invalid diagnostics")?;
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<_> = normalized.split('\n').collect();
    let lengths: Vec<_> = lines
        .iter()
        .map(|line| line.encode_utf16().count())
        .collect();
    // Exact scalar boundaries only: libclang returns byte columns, Shuck
    // returns scalar columns. Neither an invalid UTF-8 continuation offset
    // nor an out-of-line position may be silently rounded into a finding.
    let mappings = (encoding != Encoding::Utf16).then(|| {
        lines
            .iter()
            .map(|line| {
                let (mut column, mut utf16) = (0, 0);
                std::iter::once((0, 0))
                    .chain(line.chars().map(|c| {
                        column += encoding.units(c);
                        utf16 += c.len_utf16() as u32;
                        (column, utf16)
                    }))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    });
    let convert = |p: &mut Position| -> Result<()> {
        if let Some(m) = &mappings {
            let line = m.get(p.line as usize).context("invalid diagnostic line")?;
            let index = line
                .binary_search_by_key(&p.character, |&(offset, _)| offset)
                .ok()
                .context("invalid character boundary")?;
            p.character = line[index].1;
        }
        ensure!(
            lengths
                .get(p.line as usize)
                .is_some_and(|n| (p.character as usize) <= *n),
            "invalid position"
        );
        Ok(())
    };
    let mut result = BTreeSet::new();
    for entry in entries.iter().take(MAX_DIAGNOSTICS) {
        let mut d: Diagnostic = Diagnostic::deserialize(entry)?;
        convert(&mut d.range.start)?;
        convert(&mut d.range.end)?;
        ensure!(
            d.range.start <= d.range.end
                && d.severity.is_none_or(|s| (1..=4).contains(&s))
                && d.message.len() <= 4096,
            "invalid diagnostic"
        );
        result.insert(d);
    }
    Ok(Findings {
        rows: result,
        incomplete: false,
        omitted: entries.len().saturating_sub(MAX_DIAGNOSTICS),
    })
}

/// Test-only bridge: route actual native CIndex rows through precisely the
/// same peer-encoding conversion as the OMS edit-result renderer.
#[cfg(all(test, target_os = "macos"))]
pub(crate) fn native_cindex_utf16_span(
    rows: &[Value],
    source: &str,
) -> Result<((u32, u32), (u32, u32))> {
    let rows = Value::Array(rows.to_vec());
    require_complete_header_view(Language::C, true, &rows)?;
    let found = findings(&rows, source, Encoding::Utf8)?;
    ensure!(found.rows.len() == 1, "expected one native finding");
    let row = found.rows.first().context("missing native finding")?;
    Ok((
        (row.range.start.line, row.range.start.character),
        (row.range.end.line, row.range.end.character),
    ))
}

/// Test-only bridge for actual native peer rows; the production path rejects
/// the same complete frame before extracting/recording any source findings.
#[cfg(all(test, target_os = "macos"))]
pub(crate) fn native_cindex_header_gap(rows: &[Value]) -> Result<bool> {
    match require_complete_header_view(Language::C, true, &Value::Array(rows.to_vec())) {
        Ok(()) => Ok(false),
        Err(e) if matches!(e.downcast_ref(), Some(super::Unavailable::HeaderView)) => Ok(true),
        Err(e) => Err(e),
    }
}

struct Document {
    end: (u32, u32),
    digest: [u8; 32],
    // Header overlay notifications sent during load_view are not a usable
    // diagnostic baseline: referenced headers may not yet be open.
    diagnostics: Option<std::sync::Arc<Findings>>,
    overlay: bool,
}

fn digest(text: &str) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    Sha256::digest(text.as_bytes()).into()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Encoding {
    Utf8,
    Utf16,
    Utf32,
}
impl Encoding {
    fn for_peer(lang: Language, apple: bool) -> Self {
        if lang == Language::Shell {
            Self::Utf32
        } else if apple && lang.clang() {
            Self::Utf8
        } else {
            Self::Utf16
        }
    }
    const fn id(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16 => "utf-16",
            Self::Utf32 => "utf-32",
        }
    }
    fn units(self, c: char) -> u32 {
        match self {
            Self::Utf8 => c.len_utf8() as u32,
            Self::Utf16 => c.len_utf16() as u32,
            Self::Utf32 => 1,
        }
    }
}
fn end_position(text: &str, encoding: Encoding) -> (u32, u32) {
    // LSP column units are UTF-16; CRLF is a single line ending.
    let mut chars = text.chars().peekable();
    let (mut line, mut column) = (0, 0);
    while let Some(ch) = chars.next() {
        if matches!(ch, '\n' | '\r') {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            line += 1;
            column = 0;
        } else {
            column += encoding.units(ch);
        }
    }
    (line, column)
}

pub(super) struct Client {
    wire: Wire,
    pub(super) view: std::sync::Arc<super::projection::View>,
    files: BTreeMap<String, Document>,
    version: i32,
    incremental: bool,
    pub(super) language: Language,
    pub(super) epoch: Option<PathBuf>,
    mode: Mode,
    encoding: Encoding,
    cindex: bool,
    request: i64,
}

impl Client {
    pub(super) async fn initialize(
        mut wire: Wire,
        root: &str,
        language: Language,
        epoch: Option<PathBuf>,
        spec: Recipe,
        verify: bool,
    ) -> Result<Self> {
        let encoding = Encoding::for_peer(language, cfg!(target_os = "macos"));
        let wire_encoding = encoding.id();
        let mut caps = json!({"general":{"positionEncodings":[wire_encoding]},"textDocument":{"publishDiagnostics":{"versionSupport":true}}});
        if language.detached_rust() {
            caps["experimental"] = json!({"serverStatusNotification":true});
        }
        if spec.mode == Mode::Pull {
            caps["textDocument"]["diagnostic"] =
                json!({"dynamicRegistration":false,"relatedDocumentSupport":false});
        }
        wire.send(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"processId":null,"rootUri":root,"initializationOptions":spec.init,"capabilities":caps}})).await?;
        let msg = wire
            .await_message(|v| v.get("method").is_none() && v["id"] == 1)
            .await?;
        if verify {
            let info = &msg["result"]["serverInfo"];
            ensure!(
                adapters::identity(
                    language,
                    info["name"].as_str().unwrap_or(""),
                    info["version"].as_str().unwrap_or("")
                ),
                super::Unavailable::WrongPin
            );
        }
        let caps = &msg["result"]["capabilities"];
        let sync = &caps["textDocumentSync"];
        ensure!(
            spec.mode != Mode::Pull || caps["diagnosticProvider"].is_object(),
            "server has no document diagnostic provider"
        );
        ensure!(
            sync["openClose"] != false
                && caps["positionEncoding"].as_str().unwrap_or("utf-16") == wire_encoding,
            "incompatible server"
        );
        let mode = sync.as_u64().or_else(|| sync["change"].as_u64());
        ensure!(matches!(mode, Some(1 | 2)), "unsupported document sync");
        wire.ts_registration = !cfg!(target_os = "macos")
            && verify
            && matches!(
                language,
                Language::JavaScript
                    | Language::JavaScriptReact
                    | Language::TypeScript
                    | Language::TypeScriptReact
            );
        wire.send(&json!({"jsonrpc":"2.0","method":"initialized","params":{}}))
            .await?;
        if language.detached_rust() {
            // A detached crate can return a vacuously clean report while it
            // is still being indexed. Wait for the pinned analyzer's ready
            // announcement even before sending a single source byte.
            wire.await_message(|m| {
                m["method"] == "experimental/serverStatus"
                    && m["params"]["health"] == "ok"
                    && m["params"]["quiescent"] == true
            })
            .await?;
        }
        if let Some((name, id, text)) = adapters::bootstrap(language) {
            let config = reqwest::Url::parse(root)?.join(name)?;
            wire.send(&json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":config.as_str(),"languageId":id,"version":1,"text":text}}})).await?;
        }
        Ok(Self {
            wire,
            view: std::sync::Arc::default(),
            files: BTreeMap::new(),
            version: 0,
            incremental: mode == Some(2),
            language,
            epoch,
            mode: spec.mode,
            encoding,
            cindex: verify && cfg!(target_os = "macos") && language.clang(),
            request: 2,
        })
    }

    /// Publish each admitted, immutable header into clangd's open-buffer
    /// overlay. No actual project pathname is opened by the service.
    pub(super) async fn load_view(
        &mut self,
        root: &Path,
        view: std::sync::Arc<super::projection::View>,
        guard: &super::Admission,
    ) -> Result<()> {
        let mut provisional_gaps = Vec::new();
        for (path, text) in &view.headers {
            // A previous header acknowledgement can take time. A dynamic
            // prompt changed while waiting must not admit another buffer.
            guard.check().await?;
            let uri = reqwest::Url::from_file_path(root.join(path))
                .map_err(|()| anyhow!("invalid virtual URI"))?;
            let uri = uri.as_str();
            self.version = self.version.checked_add(1).context("version exhausted")?;
            let version = self.version;
            self.wire.send_document(&json!({"jsonrpc":"2.0","method":"textDocument/didOpen",
                "params":{"textDocument":{"uri":uri,"languageId":self.language.id(),"version":version,"text":text}}}),Some(guard)).await?;
            let (initial, _) = self.diagnostic_rows(uri, version).await?;
            ensure!(initial.is_array(), "invalid header diagnostics");
            if require_complete_header_view(self.language, self.cindex, &initial).is_err() {
                provisional_gaps.push((uri.to_owned(), text));
            }
            self.files.insert(
                uri.to_owned(),
                Document {
                    end: end_position(text, self.encoding),
                    digest: digest(text),
                    diagnostics: None,
                    overlay: true,
                },
            );
        }
        // clangd can publish a missing transitive include only for an open
        // header, leaving the parent source's own report empty. An earlier
        // header may also briefly miss a later, valid editor overlay. Once all
        // bounded buffers exist, require a fresh exact-version forced rebuild
        // of only the flagged headers before accepting any source result.
        for (uri, text) in provisional_gaps {
            guard.check().await?;
            self.check_guarded(&uri, text, true, Some(guard)).await?;
        }
        self.view = view;
        Ok(())
    }

    pub(super) async fn close_document(&mut self, uri: &str) -> Result<()> {
        ensure!(
            self.files.get(uri).is_none_or(|doc| !doc.overlay),
            "cannot close admitted header overlay"
        );
        if self.files.remove(uri).is_some() {
            self.wire.send(&json!({"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":uri}}})).await?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn check(
        &mut self,
        uri: &str,
        text: &str,
        header: bool,
    ) -> Result<std::sync::Arc<Findings>> {
        self.check_guarded(uri, text, header, None).await
    }
    pub(super) async fn check_guarded(
        &mut self,
        uri: &str,
        text: &str,
        header: bool,
        guard: Option<&super::Admission>,
    ) -> Result<std::sync::Arc<Findings>> {
        let digest = digest(text);
        let previous = self.files.get(uri);
        ensure!(
            previous.is_some_and(|doc| doc.overlay) == header,
            "header target outside admitted overlay"
        );
        if let Some(doc) = previous {
            ensure!(!header || doc.digest == digest, "header epoch changed");
            if doc.digest == digest {
                if let Some(diagnostics) = &doc.diagnostics {
                    return Ok(std::sync::Arc::clone(diagnostics));
                }
            }
        }
        self.version = self.version.checked_add(1).context("version exhausted")?;
        let version = self.version;
        let msg = if let Some(doc) = previous {
            let mut change = json!({"text":text});
            if self.incremental {
                change["range"] = json!({"start":{"line":0,"character":0},"end":{"line":doc.end.0,"character":doc.end.1}});
            }
            // For a targeted header whose initial diagnostics were discarded,
            // force a fresh version only after every header is open. clangd's
            // forceRebuild invalidates the cached preamble, including missing
            // includes; wantDiagnostics requires this exact version.
            json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{"textDocument":{"uri":uri,"version":version},"contentChanges":[change],"wantDiagnostics":true,"forceRebuild":header}})
        } else {
            // Header overlays are fixed for this epoch and never subject to
            // the source-document cache's eviction or MAX_OPEN capacity.
            if self.files.values().filter(|doc| !doc.overlay).count() >= MAX_OPEN {
                let oldest = self
                    .files
                    .iter()
                    .find(|(_, doc)| !doc.overlay)
                    .map(|(uri, _)| uri.clone())
                    .context("missing source cache entry")?;
                self.close_document(&oldest).await?;
            }
            json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":uri,"languageId":self.language.id(),"version":version,"text":text}}})
        };
        self.wire.send_document(&msg, guard).await?;
        let (rows, incomplete) = self.diagnostic_rows(uri, version).await?;
        // A project-specific include mechanism/SDK outside the private view is
        // not evidence that the user's real build has a new compiler error.
        require_complete_header_view(self.language, self.cindex, &rows)?;
        let mut parsed = findings(&rows, text, self.encoding)?;
        parsed.incomplete = incomplete;
        let result = std::sync::Arc::new(parsed);
        self.files.insert(
            uri.to_owned(),
            Document {
                end: end_position(text, self.encoding),
                digest,
                diagnostics: Some(std::sync::Arc::clone(&result)),
                overlay: header,
            },
        );
        Ok(result)
    }

    // A versionless push is not evidence for the just-committed buffer.
    async fn diagnostic_rows(&mut self, uri: &str, version: i32) -> Result<(Value, bool)> {
        // One request in flight inside an exclusive document epoch. didOpen/
        // didChange was fully flushed first; a push or a previous response
        // cannot answer this pull and a partial/unchanged report is not proof.
        if self.mode == Mode::Pull {
            self.request = self
                .request
                .checked_add(1)
                .context("request id exhausted")?;
            let id = self.request;
            self.wire.send(&json!({"jsonrpc":"2.0","id":id,"method":"textDocument/diagnostic","params":{"textDocument":{"uri":uri}}})).await?;
            let mut msg = self
                .wire
                .await_message(|m| m.get("method").is_none() && m["id"].as_i64() == Some(id))
                .await?;
            ensure!(
                msg.get("error").is_none()
                    && msg["result"]["kind"] == "full"
                    && msg["result"]["items"].is_array(),
                "incomplete document diagnostic response"
            );
            let incomplete = match msg["result"].get("omsIncomplete") {
                None => false,
                Some(Value::Bool(true))
                    if matches!(
                        self.language,
                        Language::Go
                            | Language::Java
                            | Language::Kotlin
                            | Language::CSharp
                            | Language::Swift
                    ) =>
                {
                    true
                }
                _ => anyhow::bail!("invalid document completeness"),
            };
            return Ok((msg["result"]["items"].take(), incomplete));
        }
        let mut msg = self
            .wire
            .await_message(|m| {
                m["method"] == "textDocument/publishDiagnostics"
                    && m["params"]["uri"].as_str() == Some(uri)
                    && m["params"]["version"].as_i64() == Some(i64::from(version))
            })
            .await?;
        Ok((msg["params"]["diagnostics"].take(), false))
    }

    pub(super) async fn shutdown(mut self) -> Result<()> {
        self.wire
            .send(&json!({"jsonrpc":"2.0","id":2,"method":"shutdown","params":null}))
            .await?;
        self.wire
            .await_message(|v| v.get("method").is_none() && v["id"] == 2)
            .await?;
        self.wire
            .send(&json!({"jsonrpc":"2.0","method":"exit"}))
            .await
    }
}

#[cfg(test)]
mod contract {
    use super::*;
    #[test]
    fn nested_compiler_dependency_gap_invalidates_the_entire_clang_frame() {
        let downstream = json!({"source":"clang","severity":1,"code":"typename_nested_not_found"});
        let dependency = json!({"source":"clang","severity":1,"code":"pp_file_not_found",
            "message":"In included file: 'missing-sdk-detail.h' file not found"});
        let mut rows = vec![downstream.clone(); MAX_DIAGNOSTICS];
        rows.push(dependency);
        let rows = Value::Array(rows);
        for language in [Language::C, Language::Cpp] {
            let e = require_complete_header_view(language, false, &rows).unwrap_err();
            assert!(matches!(
                e.downcast_ref(),
                Some(super::super::Unavailable::HeaderView)
            ));
            assert!(require_complete_header_view(language, false, &json!([downstream])).is_ok());
        }
        assert!(require_complete_header_view(Language::Go, false, &rows).is_ok());
    }

    #[test]
    fn cindex_dependency_code_rejects_complete_frame_not_user_error_text() {
        let ordinary = json!({"source":"oms-clang-cindex","severity":1,
            "code":"oms_cindex_diagnostic","message":"'missing.h' file not found"});
        let denial = json!({"source":"oms-clang-cindex","severity":1,
            "code":"oms_cindex_header_view","message":"cannot open file 'denied.h': Permission denied"});
        let absent = json!({"source":"oms-clang-cindex","severity":1,
            "code":"oms_cindex_header_view","message":"'missing.h' file not found"});
        for language in [Language::C, Language::Cpp] {
            assert!(require_complete_header_view(language, true, &json!([ordinary])).is_ok());
            for dependency in [&denial, &absent] {
                let mut rows = vec![ordinary.clone(); MAX_DIAGNOSTICS];
                rows.push(dependency.clone());
                let error = require_complete_header_view(language, true, &json!(rows)).unwrap_err();
                assert!(matches!(
                    error.downcast_ref(),
                    Some(super::super::Unavailable::HeaderView)
                ));
            }
            for invalid in [
                json!({"source":"oms-clang-cindex","severity":1,"message":"Permission denied"}),
                json!({"source":"oms-clang-cindex","severity":1,"code":"unknown"}),
                json!({"source":"clang","severity":1,"code":"oms_cindex_header_view"}),
                json!({"source":"oms-clang-cindex","severity":2,"code":"oms_cindex_header_view"}),
            ] {
                let error =
                    require_complete_header_view(language, true, &json!([invalid])).unwrap_err();
                assert!(!matches!(
                    error.downcast_ref(),
                    Some(super::super::Unavailable::HeaderView)
                ));
            }
        }
        // The CIndex contract neither changes clangd nor other languages.
        assert!(require_complete_header_view(Language::C, false, &json!([denial])).is_ok());
        assert!(require_complete_header_view(Language::Go, false, &json!([absent])).is_ok());
    }

    #[tokio::test]
    async fn readiness_wake_cannot_transmit_after_authority_expires() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        use std::task::Poll;
        let allowed = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&allowed);
        let receipt = super::super::Observer::new(
            Arc::from(std::path::Path::new("/unused")),
            None,
            Some(Arc::new(move || {
                if flag.load(Ordering::SeqCst) {
                    crate::session::Verification::Approved
                } else {
                    crate::session::Verification::Refused
                }
            })),
            None,
        );
        let token = tokio_util::sync::CancellationToken::new();
        let guard = super::super::Admission::new(
            &receipt,
            &token,
            &token,
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        let mut attempts = 0;
        let result: Result<()> = admitted_poll(&guard, |cx| {
            attempts += 1;
            allowed.store(false, Ordering::SeqCst);
            cx.waker().wake_by_ref();
            Poll::Pending
        })
        .await;
        assert!(matches!(
            result
                .unwrap_err()
                .downcast_ref::<super::super::Unavailable>(),
            Some(super::super::Unavailable::TrustRefused)
        ));
        assert_eq!(
            attempts, 1,
            "a writable pipe is not permission to resume sending"
        );
    }
    fn pair() -> (Wire, Wire) {
        let (a, b) = tokio::io::duplex(8192);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        (
            Wire::fixture(Box::pin(ar), Box::pin(aw)),
            Wire::fixture(Box::pin(br), Box::pin(bw)),
        )
    }
    fn recipe(mode: Mode) -> Recipe {
        Recipe {
            clang_resource_dir: None,
            cpp_includes: Vec::new(),
            server: "test",
            docs: "",
            candidates: &[],
            argv: &[],
            env: &[],
            resources: &[],
            mode,
            init: json!({}),
            scope: "test",
        }
    }
    #[test]
    fn apple_cindex_byte_columns_and_lsp_end_use_exact_unicode_boundaries() {
        let source = "/*🌊*/ 你x\r\ny";
        let row = |a, b| serde_json::json!([{"range":{"start":{"line":0,"character":a},"end":{"line":0,"character":b}},"message":"typed failure","severity":1}]);
        assert_eq!(end_position("α\r\n🌊", Encoding::Utf8), (1, 4));
        assert_eq!(Encoding::for_peer(Language::Cpp, true), Encoding::Utf8);
        assert_eq!(Encoding::for_peer(Language::Cpp, false), Encoding::Utf16);
        assert_eq!(Encoding::for_peer(Language::Shell, true), Encoding::Utf32);
        let finding = findings(&row(9, 12), source, Encoding::Utf8).unwrap();
        let range = &finding.rows.first().unwrap().range;
        assert_eq!((range.start.character, range.end.character), (7, 8));
        assert!(findings(&row(10, 12), source, Encoding::Utf8).is_err());
        assert!(findings(&row(9, 14), source, Encoding::Utf8).is_err());
    }
    #[test]
    fn shell_scalar_positions_roundtrip_and_canonical_model_columns_are_utf16() {
        let text = "🌊x\r\na🌊";
        assert_eq!(end_position(text, Encoding::Utf32), (1, 2));
        assert_eq!(end_position(text, Encoding::Utf16), (1, 3));
        let row = |from: u32, to: u32| json!([{"range":{"start":{"line":0,"character":from},"end":{"line":0,"character":to}},"message":"syntax"}]);
        let found = findings(&row(1, 2), text, Encoding::Utf32).unwrap();
        let d = found.rows.first().unwrap();
        assert_eq!((d.range.start.character, d.range.end.character), (2, 3));
        assert!(findings(&row(1, 3), text, Encoding::Utf32).is_err());
        assert!(findings(&row(4, 4), text, Encoding::Utf16).is_err());
    }
    #[tokio::test]
    async fn pull_uses_only_exact_correlated_full_response_after_each_edit() {
        let (wire, mut server) = pair();
        let peer = tokio::spawn(async move {
            assert_eq!(server.next().await.unwrap()["method"], "initialize");
            server.send(&json!({"jsonrpc":"2.0","id":1,"result":{"capabilities":{"textDocumentSync":1,"diagnosticProvider":{}}}})).await.unwrap();
            assert_eq!(server.next().await.unwrap()["method"], "initialized");
            for (v, expected) in [(1, "wrong"), (2, "fixed")] {
                let change = server.next().await.unwrap();
                assert_eq!(change["params"]["textDocument"]["version"], v);
                if v == 1 {
                    assert_eq!(change["params"]["textDocument"]["text"], expected);
                } else {
                    assert_eq!(change["params"]["contentChanges"][0]["text"], expected);
                }
                let request = server.next().await.unwrap();
                let id = request["id"].as_i64().unwrap();
                assert_eq!(request["method"], "textDocument/diagnostic");
                assert_eq!(id, v + 2);
                // An undated push and stale/unrelated response must not clear or add a finding.
                for msg in [
                    json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{"uri":"file:///x.py","diagnostics":[]}}),
                    json!({"jsonrpc":"2.0","id":id-1,"result":{"kind":"full","items":[]}}),
                ] {
                    server.send(&msg).await.unwrap();
                }
                let rows = if v == 1 {
                    json!([{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},"severity":1,"message":"error"}])
                } else {
                    json!([])
                };
                server
                    .send(&json!({"jsonrpc":"2.0","id":id,"result":{"kind":"full","items":rows}}))
                    .await
                    .unwrap();
            }
        });
        let mut client = Client::initialize(
            wire,
            "file:///",
            Language::Python,
            None,
            recipe(Mode::Pull),
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            client
                .check("file:///x.py", "wrong", false)
                .await
                .unwrap()
                .rows
                .len(),
            1
        );
        assert!(client
            .check("file:///x.py", "fixed", false)
            .await
            .unwrap()
            .rows
            .is_empty());
        peer.await.unwrap();
    }
    #[tokio::test]
    async fn wrong_pinned_identity_never_receives_document_or_initialized() {
        let (wire, mut server) = pair();
        let peer = tokio::spawn(async move {
            assert_eq!(server.next().await.unwrap()["method"], "initialize");
            server.send(&json!({"jsonrpc":"2.0","id":1,"result":{"serverInfo":{"name":"unexpected","version":"99"},"capabilities":{"textDocumentSync":1,"diagnosticProvider":{}}}})).await.unwrap();
            assert!(server.next().await.is_err());
        });
        let r = Client::initialize(
            wire,
            "file:///",
            Language::Python,
            None,
            recipe(Mode::Pull),
            true,
        )
        .await;
        assert!(matches!(
            r.err().unwrap().downcast_ref(),
            Some(super::super::Unavailable::WrongPin)
        ));
        peer.await.unwrap();
    }
}
