//! Append-only JSONL log of the NATIVE sakanacode events, beside the transcript.
//!
//! Best-effort: a log that cannot be opened or written never fails the run —
//! the payload and the exit code always win.

use std::path::{Path, PathBuf};

use sakanacode_core::protocol::Event;

pub struct EventLog {
    file: Option<std::fs::File>,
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
            file,
        }
    }

    pub fn append(&mut self, ev: &Event) {
        use std::io::Write;
        if let (Some(f), Ok(line)) = (self.file.as_mut(), serde_json::to_string(ev)) {
            let _ = f.write_all(line.as_bytes());
            let _ = f.write_all(b"\n");
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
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
        let _ = std::fs::remove_dir_all(&dir);
    }
}
