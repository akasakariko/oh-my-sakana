//! Bounded stdio LSP, supporting versioned push diagnostics. The caller puts a
//! single deadline/cancellation boundary around writes, initialization and reads.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::pin::Pin;

use anyhow::{anyhow, ensure, Context as _, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};

use crate::mcp::stdio::{diagnostic_io, ChildGuard};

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
}

impl Wire {
    pub(super) fn open(program: &Path, root: &Path) -> Result<Self> {
        let args = [
            "--background-index=0",
            "--use-dirty-headers",
            // Do not accept project-provided compiler flags, executable paths
            // or plugins. The sandbox root has no read grant for a database.
            "--compile-commands-dir=/",
            "--enable-config=0",
            "--clang-tidy=0",
            "--pch-storage=memory",
            "-j=1",
        ]
        .map(str::to_owned);
        let io = diagnostic_io(program, &args, root)?;
        Ok(Self {
            input: BufReader::new(io.stdout),
            output: io.stdin,
            _guard: Some(io.guard),
        })
    }

    #[cfg(test)]
    pub(super) fn fixture(input: Input, output: Output) -> Self {
        Self {
            input: BufReader::new(input),
            output,
            _guard: None,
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
                self.send(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported"}})).await?;
            } else if accept(&msg) {
                return Ok(msg);
            }
        }
        Err(anyhow!("no matching response within message limit"))
    }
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
    // Count raw wire entries, not distinct findings: the omitted tail isn't
    // validated, retained, or used as evidence for this document version.
    pub(super) omitted: usize,
}

fn findings(value: &Value, text: &str) -> Result<Findings> {
    let entries = value.as_array().context("invalid diagnostics")?;
    let lengths: Vec<_> = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|row| row.encode_utf16().count())
        .collect();
    let within = |p: &Position| {
        lengths
            .get(p.line as usize)
            .is_some_and(|n| (p.character as usize) <= *n)
    };
    let mut result = BTreeSet::new();
    for entry in entries.iter().take(MAX_DIAGNOSTICS) {
        let d: Diagnostic = Diagnostic::deserialize(entry)?;
        ensure!(
            within(&d.range.start)
                && within(&d.range.end)
                && d.range.start <= d.range.end
                && d.severity.is_none_or(|s| (1..=4).contains(&s))
                && d.message.len() <= 4096,
            "invalid diagnostic"
        );
        result.insert(d);
    }
    Ok(Findings {
        rows: result,
        omitted: entries.len().saturating_sub(MAX_DIAGNOSTICS),
    })
}

struct Document {
    end: (u32, u32),
    digest: [u8; 32],
    diagnostics: std::sync::Arc<Findings>,
}

fn end_position(text: &str) -> (u32, u32) {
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
            column += ch.len_utf16() as u32;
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
}

impl Client {
    pub(super) async fn initialize(mut wire: Wire, root: &str) -> Result<Self> {
        wire.send(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"processId":null,"rootUri":root,"capabilities":{"general":{"positionEncodings":["utf-16"]},"textDocument":{"publishDiagnostics":{"versionSupport":true}}}}})).await?;
        let msg = wire
            .await_message(|v| v.get("method").is_none() && v["id"] == 1)
            .await?;
        let caps = &msg["result"]["capabilities"];
        let sync = &caps["textDocumentSync"];
        ensure!(
            sync["openClose"] != false
                && caps["positionEncoding"]
                    .as_str()
                    .is_none_or(|s| s == "utf-16"),
            "incompatible server"
        );
        let mode = sync.as_u64().or_else(|| sync["change"].as_u64());
        ensure!(matches!(mode, Some(1 | 2)), "unsupported document sync");
        wire.send(&json!({"jsonrpc":"2.0","method":"initialized","params":{}}))
            .await?;
        Ok(Self {
            wire,
            view: std::sync::Arc::default(),
            files: BTreeMap::new(),
            version: 0,
            incremental: mode == Some(2),
        })
    }

    /// Publish each admitted, immutable header into clangd's open-buffer
    /// overlay. No actual project pathname is opened by the service.
    pub(super) async fn load_view(
        &mut self,
        root: &Path,
        view: std::sync::Arc<super::projection::View>,
    ) -> Result<()> {
        for (path, text) in &view.headers {
            let uri = reqwest::Url::from_file_path(root.join(path))
                .map_err(|()| anyhow!("invalid virtual URI"))?;
            let uri = uri.as_str();
            self.version = self.version.checked_add(1).context("version exhausted")?;
            let version = self.version;
            self.wire.send(&json!({"jsonrpc":"2.0","method":"textDocument/didOpen",
                "params":{"textDocument":{"uri":uri,"languageId":"c","version":version,"text":text}}})).await?;
            self.wire
                .await_message(|m| {
                    m["method"] == "textDocument/publishDiagnostics"
                        && m["params"]["uri"].as_str() == Some(uri)
                        && m["params"]["version"].as_i64() == Some(i64::from(version))
                })
                .await?;
        }
        self.view = view;
        Ok(())
    }

    pub(super) async fn close_document(&mut self, uri: &str) -> Result<()> {
        if self.files.remove(uri).is_some() {
            self.wire.send(&json!({"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":uri}}})).await?;
        }
        Ok(())
    }

    pub(super) async fn check(
        &mut self,
        uri: &str,
        text: &str,
    ) -> Result<std::sync::Arc<Findings>> {
        use sha2::{Digest as _, Sha256};
        let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
        let previous = self.files.get(uri);
        if let Some(doc) = previous.filter(|d| d.digest == digest) {
            return Ok(std::sync::Arc::clone(&doc.diagnostics));
        }
        self.version = self.version.checked_add(1).context("version exhausted")?;
        let version = self.version;
        let msg = if let Some(doc) = previous {
            let mut change = json!({"text":text});
            if self.incremental {
                change["range"] = json!({"start":{"line":0,"character":0},"end":{"line":doc.end.0,"character":doc.end.1}});
            }
            json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{"textDocument":{"uri":uri,"version":version},"contentChanges":[change]}})
        } else {
            if self.files.len() >= MAX_OPEN {
                if let Some(old) = self.files.keys().next().cloned() {
                    self.close_document(&old).await?;
                }
            }
            json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":uri,"languageId":"c","version":version,"text":text}}})
        };
        self.wire.send(&msg).await?;
        // A versionless push is not evidence for the just-committed buffer.
        let value = self
            .wire
            .await_message(|m| {
                m["method"] == "textDocument/publishDiagnostics"
                    && m["params"]["uri"].as_str() == Some(uri)
                    && m["params"]["version"].as_i64() == Some(i64::from(version))
            })
            .await?;
        // A project-specific include mechanism/SDK outside the private view is
        // not evidence that the user's real build has a new compiler error.
        ensure!(
            !value["params"]["diagnostics"]
                .as_array()
                .is_some_and(|ds| ds.iter().any(|d| {
                    let code = d["code"].as_str();
                    code.is_some_and(|c| c.contains("file_not_found"))
                        || (code.is_none()
                            && d["severity"].as_u64() == Some(1)
                            && d["message"]
                                .as_str()
                                .is_some_and(|s| s.contains("file not found")))
                })),
            super::Unavailable::HeaderView
        );
        let result = std::sync::Arc::new(findings(&value["params"]["diagnostics"], text)?);
        self.files.insert(
            uri.to_owned(),
            Document {
                end: end_position(text),
                digest,
                diagnostics: std::sync::Arc::clone(&result),
            },
        );
        Ok(result)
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
