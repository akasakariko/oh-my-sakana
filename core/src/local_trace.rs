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

use serde::Serialize;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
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
pub(crate) enum Outcome {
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
    #[serde(skip_serializing_if = "Option::is_none")]
    input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_tokens: Option<u64>,
}

enum Entry {
    Record(Record),
    Flush(SyncSender<()>),
}

static WRITER: OnceLock<Option<SyncSender<Entry>>> = OnceLock::new();

fn start_writer() -> Option<SyncSender<Entry>> {
    if std::env::var_os("OMS_LOCAL_TRACE").as_deref() != Some("1".as_ref()) {
        return None;
    }
    let dir = crate::project_config::global_config_dir()?.join("traces");
    if !dir.is_absolute() {
        return None;
    }
    let (tx, rx) = mpsc::sync_channel(256);
    std::thread::Builder::new()
        .name("oms-local-trace".into())
        .spawn(move || {
            let _ = write_file(dir, &rx);
        })
        .ok()?;
    Some(tx)
}

fn write_file(dir: PathBuf, rx: &Receiver<Entry>) -> io::Result<()> {
    std::fs::create_dir_all(&dir)?;
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(dir.join(format!("{}.jsonl", uuid::Uuid::new_v4())))?;
    let mut bytes = 0;
    while let Ok(entry) = rx.recv() {
        match entry {
            Entry::Record(record) => {
                let mut line = serde_json::to_vec(&record)?;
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
        if writer.try_send(Entry::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_millis(100));
        }
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
pub(crate) fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

struct Context {
    writer: SyncSender<Entry>,
    session: u64,
    turn: u64,
    seq: Cell<u64>,
    start: Instant,
    // Match terminals in memory only. Never passed to the sink.
    submission: String,
}

tokio::task_local! {
    static TURN: Context;
    static USAGE: Cell<(Option<u64>, Option<u64>)>;
}

pub(crate) async fn scope<F: Future>(session: u64, id: &str, task: F) -> F::Output {
    let Some(writer) = WRITER.get_or_init(start_writer) else {
        return task.await;
    };
    TURN.scope(
        Context {
            writer: writer.clone(),
            session,
            turn: next_id(),
            seq: Cell::new(0),
            start: Instant::now(),
            submission: id.into(),
        },
        task,
    )
    .await
}

pub(crate) struct Span(Option<(Record, Instant, SyncSender<Entry>)>);

fn micros(duration: Duration) -> u64 {
    duration.as_micros().try_into().unwrap_or(u64::MAX)
}

impl Span {
    pub(crate) fn start(kind: Kind) -> Self {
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

    pub(crate) fn finish(mut self, outcome: Outcome) {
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

pub(crate) fn end_turn(id: &str, outcome: Outcome) {
    if TURN.try_with(|ctx| ctx.submission == id).unwrap_or(false) {
        Span::start(Kind::Turn).finish(outcome);
    }
}

// Only provider-reported sides are present, and snapshots replace rather
// than sum earlier snapshots from the same HTTP attempt.
pub(crate) fn reported(input: Option<u64>, output: Option<u64>) {
    let _ = USAGE.try_with(|usage| {
        let old = usage.get();
        usage.set((input.or(old.0), output.or(old.1)));
    });
}

pub(crate) async fn model_request<T, E, F: Future<Output = Result<T, E>>>(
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
mod tests {
    use super::*;

    fn context(writer: SyncSender<Entry>) -> Context {
        Context {
            writer,
            session: 7,
            turn: 9,
            seq: Cell::new(0),
            start: Instant::now(),
            submission: "private-submission".into(),
        }
    }

    #[tokio::test]
    async fn record_only_reported_sides_even_on_errors() {
        let (writer, reader) = mpsc::sync_channel(8);
        TURN.scope(context(writer), async {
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
    async fn full_or_disconnected_queue_does_not_hold_the_turn() {
        let (writer, reader) = mpsc::sync_channel(1);
        TURN.scope(context(writer), async {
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
