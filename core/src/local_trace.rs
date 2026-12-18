//! Opt-in timing records. The writer accepts *only* a closed numeric/enum
//! schema, never protocol events, error values, user IDs, or arbitrary text.
use std::cell::Cell;
use std::future::Future;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

mod otlp;

use serde::Serialize;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Turn,
    ModelRequest,
    RetryWait,
    RetryRecovery,
    Tool,
    CodeTool,
    Compaction,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    Error,
    Cancelled,
    Skipped,
}

#[derive(Serialize)]
struct Record {
    session: u64,
    turn: u64,
    seq: u64,
    kind: Kind,
    start_us: u64,
    duration_us: u64,
    outcome: Outcome,
    // Used only by the local OTLP encoder. The compact JSONL schema is unchanged.
    #[serde(skip)]
    turn_unix_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_tokens: Option<u64>,
}

enum Entry {
    Record(Record),
    Flush(SyncSender<()>),
}

#[derive(Clone, Copy)]
enum Format {
    Compact,
    Otlp,
}

struct Sink {
    tx: SyncSender<Entry>,
    format: Format,
}

static WRITER: OnceLock<Option<Sink>> = OnceLock::new();

fn start_writer() -> Option<Sink> {
    let format = match std::env::var("OMS_LOCAL_TRACE").ok()?.as_str() {
        "1" => Format::Compact,
        "otlp" => Format::Otlp,
        _ => return None,
    };
    let dir = crate::project_config::global_config_dir()?.join("traces");
    if !dir.is_absolute() {
        return None;
    }
    let (tx, rx) = mpsc::sync_channel(256);
    std::thread::Builder::new()
        .name("oms-local-trace".into())
        .spawn(move || {
            let _ = write_file(dir, &rx, format);
        })
        .ok()?;
    Some(Sink { tx, format })
}

fn write_file(dir: PathBuf, rx: &Receiver<Entry>, format: Format) -> io::Result<()> {
    let dir = match format {
        Format::Compact => dir,
        // Keep the original summary tool's traces/*.jsonl glob working.
        Format::Otlp => dir.join("otlp"),
    };
    std::fs::create_dir_all(&dir)?;
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(dir.join(format!("{}.jsonl", uuid::Uuid::new_v4())))?;
    let mut otlp = match format {
        Format::Compact => None,
        Format::Otlp => Some(otlp::Encoder::new()),
    };
    let mut bytes = 0;
    while let Ok(entry) = rx.recv() {
        match entry {
            Entry::Record(record) => {
                let mut line = match otlp.as_mut() {
                    None => serde_json::to_vec(&record)?,
                    Some(encoder) => match encoder.encode(&record)? {
                        Some(line) => line,
                        // A clock outside OTLP's range must never abort a turn.
                        None => continue,
                    },
                };
                line.push(b'\n');
                bytes += line.len();
                if bytes > 8 * 1024 * 1024 {
                    break;
                }
                file.write_all(&line)?;
            }
            Entry::Flush(ack) => {
                let _ = ack.try_send(());
            }
        }
    }
    Ok(())
}

/// Give accepted records a bounded opportunity to drain on CLI exit. Never
/// starts telemetry or waits on a turn, and does not require durable storage.
pub fn flush_local_trace() {
    if let Some(Some(writer)) = WRITER.get() {
        let (tx, rx) = mpsc::sync_channel(1);
        if writer.tx.try_send(Entry::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_millis(100));
        }
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
pub fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

struct Context {
    writer: SyncSender<Entry>,
    session: u64,
    turn: u64,
    seq: Cell<u64>,
    start: Instant,
    turn_unix_ns: Option<u64>,
    // Match terminals in memory only. Never passed to the sink.
    submission: String,
}

tokio::task_local! {
    static TURN: Context;
    static CHILD: ();
    static USAGE: Cell<(Option<u64>, Option<u64>)>;
}

pub async fn scope<F: Future>(session: u64, id: &str, task: F) -> F::Output {
    let Some(writer) = WRITER.get_or_init(start_writer) else {
        return task.await;
    };
    TURN.scope(
        Context {
            writer: writer.tx.clone(),
            session,
            turn: next_id(),
            seq: Cell::new(0),
            start: Instant::now(),
            turn_unix_ns: match writer.format {
                Format::Compact => None,
                Format::Otlp => otlp::now_unix_ns(),
            },
            submission: id.into(),
        },
        task,
    )
    .await
}

/// An inline child shares its parent's Tokio task, unlike a spawned child.
/// Keep both out of the foreground totals; this scope does not spawn, cancel
/// or otherwise change execution of the child.
pub async fn without_foreground_trace<F: Future>(task: F) -> F::Output {
    CHILD.scope((), task).await
}

fn in_child() -> bool {
    CHILD.try_with(|()| ()).is_ok()
}

pub struct Span(Option<(Record, Instant, SyncSender<Entry>)>);

fn micros(duration: Duration) -> u64 {
    duration.as_micros().try_into().unwrap_or(u64::MAX)
}

impl Span {
    pub fn start(kind: Kind) -> Self {
        if in_child() {
            return Self(None);
        }
        Self(
            TURN.try_with(|ctx| {
                let now = Instant::now();
                let start = if matches!(kind, Kind::Turn) {
                    ctx.start
                } else {
                    now
                };
                let seq = ctx.seq.get();
                ctx.seq.set(seq + 1);
                (
                    Record {
                        session: ctx.session,
                        turn: ctx.turn,
                        seq,
                        kind,
                        outcome: Outcome::Cancelled,
                        turn_unix_ns: ctx.turn_unix_ns,
                        start_us: micros(start.duration_since(ctx.start)),
                        duration_us: 0,
                        input_tokens: None,
                        output_tokens: None,
                    },
                    start,
                    ctx.writer.clone(),
                )
            })
            .ok(),
        )
    }

    pub fn finish(mut self, outcome: Outcome) {
        if let Some((ref mut record, _, _)) = self.0 {
            record.outcome = outcome;
        }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some((mut record, start, writer)) = self.0.take() {
            record.duration_us = micros(start.elapsed());
            let _ = writer.try_send(Entry::Record(record));
        }
    }
}

pub fn end_turn(id: &str, outcome: Outcome) {
    if TURN.try_with(|ctx| ctx.submission == id).unwrap_or(false) {
        Span::start(Kind::Turn).finish(outcome);
    }
}

// Only provider-reported sides are present, and snapshots replace rather
// than sum earlier snapshots from the same HTTP attempt.
pub fn reported(input: Option<u64>, output: Option<u64>) {
    if in_child() {
        return;
    }
    let _ = USAGE.try_with(|usage| {
        let old = usage.get();
        usage.set((input.or(old.0), output.or(old.1)));
    });
}

pub async fn model_request<T, E, F: Future<Output = Result<T, E>>>(
    cancel: &CancellationToken,
    request: F,
) -> Result<T, E> {
    let mut span = Span::start(Kind::ModelRequest);
    if span.0.is_none() {
        return request.await;
    }
    USAGE
        .scope(Cell::default(), async {
            let result = request.await;
            if let Some((ref mut record, _, _)) = span.0 {
                (record.input_tokens, record.output_tokens) = USAGE.with(Cell::get);
            }
            span.finish(if result.is_err() {
                Outcome::Error
            } else if cancel.is_cancelled() {
                Outcome::Cancelled
            } else {
                Outcome::Ok
            });
            result
        })
        .await
}

#[cfg(test)]
pub async fn foreground_counts<F: Future>(task: F) -> (F::Output, usize, usize) {
    let (writer, reader) = mpsc::sync_channel(32);
    let result = TURN.scope(test_context(writer), task).await;
    let mut requests = 0;
    let mut tools = 0;
    for entry in reader.try_iter() {
        if let Entry::Record(record) = entry {
            requests += usize::from(matches!(record.kind, Kind::ModelRequest));
            tools += usize::from(matches!(record.kind, Kind::Tool));
        }
    }
    (result, requests, tools)
}

#[cfg(test)]
fn test_context(writer: SyncSender<Entry>) -> Context {
    Context {
        writer,
        session: 7,
        turn: 9,
        seq: Cell::new(0),
        start: Instant::now(),
        turn_unix_ns: None,
        submission: "private-submission".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn record_only_reported_sides_even_on_errors() {
        let (writer, reader) = mpsc::sync_channel(8);
        TURN.scope(test_context(writer), async {
            let result = model_request(&CancellationToken::new(), async {
                reported(Some(7), None);
                reported(Some(11), None);
                Err::<(), _>("private-error")
            })
            .await;
            assert_eq!(result, Err("private-error"));
            end_turn("other", Outcome::Ok);
            end_turn("private-submission", Outcome::Error);
        })
        .await;
        let values: Vec<_> = reader
            .try_iter()
            .filter_map(|e| {
                if let Entry::Record(r) = e {
                    Some(serde_json::to_value(r).unwrap())
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(values.len(), 2);
        assert_eq!(values[0]["input_tokens"], 11);
        assert!(values[0].get("output_tokens").is_none());
        assert_eq!(values[0]["outcome"], "error");
        assert_eq!(values[1]["kind"], "turn");
        assert!(!serde_json::to_string(&values).unwrap().contains("private"));
    }

    #[tokio::test]
    async fn both_child_modes_leave_parent_request_accounting_unchanged() {
        async fn request() {
            model_request(&CancellationToken::new(), async {
                reported(Some(3), Some(2));
                Ok::<_, ()>(())
            })
            .await
            .unwrap();
        }
        let ((), requests, tools) = foreground_counts(async {
            request().await;
            let outer = Span::start(Kind::Tool);
            without_foreground_trace(request()).await;
            tokio::spawn(without_foreground_trace(request()))
                .await
                .unwrap();
            outer.finish(Outcome::Ok);
            request().await;
        })
        .await;
        assert_eq!((requests, tools), (2, 1));
    }

    #[tokio::test]
    async fn full_or_disconnected_queue_does_not_hold_the_turn() {
        let (writer, reader) = mpsc::sync_channel(1);
        TURN.scope(test_context(writer), async {
            Span::start(Kind::Tool).finish(Outcome::Ok);
            Span::start(Kind::ModelRequest).finish(Outcome::Error);
            assert_eq!(reader.try_iter().count(), 1);
            end_turn("private-submission", Outcome::Ok);
            let Entry::Record(last) = reader.try_recv().unwrap() else {
                panic!("missing terminal")
            };
            assert_eq!(last.seq, 2); // gap identifies a lossy turn
            drop(reader);
            Span::start(Kind::Tool).finish(Outcome::Ok);
        })
        .await;
    }
}
