//! An optional addition to the existing user-intent + final recap representation.
//! Never cut a tool exchange or rewrite a provider's replay state. This first
//! slice admits only portable, complete read_file rounds ending in a reply.
use std::collections::HashSet;
use std::io::{self, Write};

use crate::client::message::Message;

const MAX_ROWS: usize = 64;
const MAX_TOKENS: u64 = 4096;

struct BytesLeft(usize);

impl Write for BytesLeft {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(buf.len())
            .ok_or(io::ErrorKind::WriteZero)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn plain(m: &Message) -> bool {
    m.attachments.is_empty()
        && m.tool_output_attachments.is_empty()
        && m.response_items.is_empty()
        && m.anthropic.is_none()
        && m.gemini.is_none()
        && m.glm_reasoning_content.is_none()
        && m.historical_shell_return().is_none()
        && m.tool_interruption.is_none()
        && m.author.is_none()
        && !m.is_cmd
        && !m.is_compaction_recap
        && m.input_origin.is_user()
        && (m.role == "assistant"
            || (m.response_origin.is_none() && m.response_id.is_none() && m.tool_calls.is_none()))
        && (m.role == "tool" || (m.tool_call_id.is_none() && m.exit_code.is_none()))
}

fn question(m: &Message) -> bool {
    m.is_human_input()
        && plain(m)
        && m.content
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty() && !super::is_summary_message(s))
}

fn end(m: &Message) -> bool {
    m.role == "assistant"
        && m.tool_calls.is_none()
        && m.content.as_deref().is_some_and(|s| !s.trim().is_empty())
}

fn complete(rows: &[Message], mut bytes: BytesLeft) -> bool {
    if !rows
        .iter()
        .filter(|m| m.role == "assistant")
        .all(|m| m.portable_chat_complete)
    {
        return false;
    }
    let Some((answer, operations)) = rows.split_last() else {
        return false;
    };
    if operations.is_empty() || !end(answer) {
        return false;
    }
    // Bound both the bytes and the number of rows before copying or parsing
    // any arguments. Count the persisted envelope as well as its content.
    if !rows
        .iter()
        .all(|m| plain(m) && serde_json::to_writer(&mut bytes, m).is_ok())
    {
        return false;
    }
    let mut pending = HashSet::new();
    let mut seen = HashSet::new();
    for m in operations {
        match m.role.as_str() {
            "assistant" if pending.is_empty() => {
                let Some(calls) = m.tool_calls.as_deref() else {
                    return false;
                };
                if calls.is_empty()
                    || !calls.iter().all(|call| {
                        call.kind == "function"
                            && call.function.name == "read_file"
                            && !call.id.is_empty()
                            && seen.insert(call.id.as_str())
                            && pending.insert(call.id.as_str())
                            && serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                                .is_ok_and(|v| v.is_object())
                    })
                {
                    return false;
                }
            }
            "tool"
                if m.observed_native_read
                    && m.content.is_some()
                    && m.exit_code.is_none_or(|code| code == 0)
                    && m.tool_call_id
                        .as_deref()
                        .is_some_and(|id| pending.remove(id)) => {}
            _ => return false,
        }
    }
    !seen.is_empty() && pending.is_empty()
}

pub(super) fn retain(
    source: &[Message],
    replacement: &mut Vec<Message>,
    tokens: u64,
    completed: std::ops::Range<usize>,
) {
    if tokens == 0 {
        return;
    }
    let Some(last) = source.last() else { return };
    // At the beginning of the next turn there can be one new human question.
    // Do not jump backwards across a partial/steered turn or a tool result.
    let following = usize::from(question(last));
    let end_idx = source.len() - following;
    let start_floor = end_idx.saturating_sub(MAX_ROWS + 1);
    let Some(offset) = source[start_floor..end_idx]
        .iter()
        .rposition(|m| m.role == "user")
    else {
        return;
    };
    let start = start_floor + offset;
    if completed != (start..end_idx) {
        return;
    }
    if !question(&source[start])
        || (start > 0 && {
            let previous = &source[start - 1];
            previous.role != "system"
                && !previous.is_compaction_recap
                && !(plain(previous) && end(previous))
        })
    {
        return;
    }
    let tail = &source[start + 1..end_idx];
    let Some(anchor) = replacement.len().checked_sub(2 + following) else {
        return;
    };
    // Existing user selection is authoritative, including its budget and
    // truncation decision. Never insert results for an omitted/partial user.
    if replacement[anchor].role != "user"
        || replacement[anchor].content != source[start].content
        || (following != 0 && replacement[anchor + 1].content != last.content)
    {
        return;
    }
    if complete(tail, BytesLeft((tokens.min(MAX_TOKENS) * 4) as usize)) {
        replacement.splice(anchor + 1..anchor + 1, tail.iter().cloned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::protocol::{FunctionCall, ToolCall};
    use crate::constants::agent::SUMMARY_PREFIX;
    use crate::transcript::{CompactionReason, Record};

    fn sample() -> Vec<Message> {
        let call = |id: &str| ToolCall {
            id: id.to_owned(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read_file".into(),
                arguments: r#"{"path":"example.rs"}"#.into(),
            },
        };
        let mut rows = vec![
            Message::system("policy"),
            Message::user("look here"),
            Message::assistant("old result"),
            Message::user("look here"),
            Message::assistant("").with_tool_calls([call("a"), call("b")]),
            Message::tool_result("b", "second text"),
            Message::tool_result("a", "first text"),
            Message::assistant("finished"),
            Message::user("what was the first text?"),
        ];
        for row in &mut rows[3..] {
            if row.role == "assistant" {
                row.portable_chat_complete = true;
            } else if row.role == "tool" {
                row.observed_native_read = true;
            }
        }
        rows
    }

    fn compact(source: &[Message], allowance: u64, user_budget: u64) -> Vec<Message> {
        let mut replacement = super::super::build_compacted_history(
            super::super::collect_system_prefix(source),
            &super::super::collect_user_messages(source),
            &format!("{SUMMARY_PREFIX}\nsummary"),
            user_budget,
        );
        let end = source.len() - usize::from(source.last().is_some_and(question));
        retain(source, &mut replacement, allowance, 3..end);
        replacement
    }

    #[test]
    fn opt_in_keeps_complete_read_round_with_ids_without_repeating_the_user_on_resume() {
        let source = sample();
        for end in [8, 9] {
            let output = compact(&source[..end], 1024, 200);
            let expected = [&source[..2], &source[3..end]].concat();
            assert_eq!(
                serde_json::to_value(&output[..output.len() - 1]).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
            let record = Record::compaction(
                "summary".into(),
                output.clone(),
                CompactionReason::Manual,
                1000,
                100,
            );
            let records = serde_json::from_slice(&serde_json::to_vec(&[record]).unwrap()).unwrap();
            let rebuilt = crate::session::rebuild(records);
            assert_eq!(
                serde_json::to_value(&rebuilt).unwrap(),
                serde_json::to_value(output).unwrap()
            );
            assert!(rebuilt.last().unwrap().is_compaction_recap);
            assert_eq!(rebuilt.iter().filter(|m| m.is_compaction_recap).count(), 1);
        }
    }

    #[test]
    fn receipt_does_not_survive_serialization_or_mismatch_the_live_boundary() {
        let source = sample();
        let old: Vec<Message> =
            serde_json::from_value(serde_json::to_value(&source).unwrap()).unwrap();
        let legacy = compact(&source, 0, 200);
        assert_eq!(
            serde_json::to_value(compact(&old, 1024, 200)).unwrap(),
            serde_json::to_value(&legacy).unwrap()
        );
        let mut wrong = legacy.clone();
        retain(&source, &mut wrong, 1024, 2..8);
        assert_eq!(
            serde_json::to_value(wrong).unwrap(),
            serde_json::to_value(legacy).unwrap()
        );
    }

    #[test]
    fn unavailable_budget_and_partial_or_opaque_rounds_match_legacy_compaction() {
        let check = |rows: &[Message], tokens, user_budget| {
            assert_eq!(
                serde_json::to_value(compact(rows, tokens, user_budget)).unwrap(),
                serde_json::to_value(compact(rows, 0, user_budget)).unwrap()
            );
        };
        check(&sample(), 1, 200);
        check(&sample(), 1024, 1);
        for end in 5..8 {
            check(&sample()[..end], 1024, 200);
        }
        for edit in 0..12 {
            let mut rows = sample();
            match edit {
                0 => rows[5].tool_call_id = Some("unknown".into()),
                1 => rows[5].tool_call_id = Some("a".into()),
                2 => rows[4]
                    .response_items
                    .push(serde_json::json!({"type":"reasoning","encrypted_content":"synthetic"})),
                3 => rows[4].glm_reasoning_content = Some("synthetic".into()),
                4 => rows[5].tool_interruption = Some(crate::protocol::ToolInterruption::Cancelled),
                5 => rows[4].tool_calls.as_mut().unwrap()[0].function.name = "write_file".into(),
                6 => rows[5].content = Some("x".repeat(20000)),
                7 => rows[7].anthropic = Some(Box::default()),
                8 => rows.insert(6, Message::user("steering")),
                9 => rows[7].portable_chat_complete = false,
                10 => rows[4].portable_chat_complete = false,
                _ => rows[5].observed_native_read = false,
            }
            check(&rows, u64::MAX, 200);
        }
    }
}
