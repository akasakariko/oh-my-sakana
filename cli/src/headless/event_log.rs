//! Append-only JSONL log of the NATIVE sakanacode events, beside the transcript.
//!
//! Best-effort: a log that cannot be opened or written never fails the run —
//! the payload and the exit code always win.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use sakanacode_core::protocol::{Event, EventMsg};

const LOG_BUFFER_BYTES: usize = 16 * 1024;

pub struct EventLog {
    file: Option<BufWriter<std::fs::File>>,
    path: Option<PathBuf>,
}

impl EventLog {
    /// `<transcript>.events.jsonl` next to the transcript itself.
    pub fn beside(transcript: &Path) -> Self {
        let path = transcript.with_extension("events.jsonl");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        Self::from_file(transcript, file)
    }

    pub fn from_file(transcript: &Path, file: Option<std::fs::File>) -> Self {
        Self {
            path: file
                .is_some()
                .then(|| transcript.with_extension("events.jsonl")),
            file: file.map(|f| BufWriter::with_capacity(LOG_BUFFER_BYTES, f)),
        }
    }

    pub fn append(&mut self, ev: &Event) {
        let Some(writer) = self.file.as_mut() else {
            return;
        };
        if serde_json::to_writer(&mut *writer, ev).is_ok() {
            let _ = writer.write_all(b"\n");
            if !matches!(
                ev.msg,
                EventMsg::AgentMessageDelta { .. } | EventMsg::ReasoningSummaryDelta { .. }
            ) {
                let _ = writer.flush();
            }
        }
    }

    pub fn flush(&mut self) {
        if let Some(writer) = self.file.as_mut() {
            let _ = writer.flush();
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

impl Drop for EventLog {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sakanacode_core::protocol::EventMsg;

    /// The events log keeps the NATIVE event shape, beside the transcript.
    #[test]
    fn the_event_log_sits_beside_the_transcript() {
        let dir = std::env::temp_dir().join(format!("sakanacode-headless-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let transcript = dir.join("0000000000001-abcd.jsonl");
        let mut log = EventLog::beside(&transcript);
        assert_eq!(
            log.path().unwrap(),
            dir.join("0000000000001-abcd.events.jsonl")
        );
        log.append(&Event {
            id: "s".into(),
            sender_id: "sender_agent_id".into(),
            msg: EventMsg::TokenUsage {
                context_tokens: 1,
                context_window: 10,
                compact_limit: 2,
                last_output_tokens: 3,
                total_input_tokens: 4,
                total_output_tokens: 5,
                total_cached_input_tokens: 6,
            },
        });
        let text = std::fs::read_to_string(log.path().unwrap()).unwrap();
        assert!(text.contains("token_usage"));
        log.append(&Event {
            id: "s".into(),
            sender_id: "sender_agent_id".into(),
            msg: EventMsg::AgentMessageDelta {
                delta: "chunk".into(),
            },
        });
        let path = log.path().unwrap().to_path_buf();
        drop(log);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("agent_message_delta"));
        assert!(text.contains("chunk"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
