//! A live MCP decision is not a chat interaction. Show it on a temporary
//! screen, never in the composer, model history, or native scrollback.
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use sakanacode_core::mcp::ApprovalView;
use sakanacode_core::session::client::Conversation;
use tokio::sync::mpsc;

use super::terminal::AltScreen;

const TITLE: &str = "MCP tool approval";
const KEYS: &str = "F8 allow once    enter/esc deny";
const DOES_NOT_FIT: &str =
    "MCP tool denied: the full request could not be displayed. Enlarge the terminal and retry.";

/// Core supplies the complete compact, ASCII-escaped JSON, not a summary.
/// Splitting ASCII into hard rows preserves every byte, including whitespace
/// in a string; don't pass approval data through markdown or a words-only wrap.
fn layout(request: &ApprovalView, size: (u16, u16)) -> Option<Vec<Line<'static>>> {
    let (w, h) = (usize::from(size.0), usize::from(size.1));
    if w < KEYS.len() || h < 7 {
        return None;
    }
    let mut rows = vec![Line::from(TITLE), Line::raw("")];
    for (key, value) in [
        ("Server: ", request.server.as_str()),
        ("Tool: ", request.tool.as_str()),
        ("Arguments: ", request.arguments.as_str()),
    ] {
        // If a future API stops escaping bidi, control or wide characters,
        // decline to display an actionable partial/misleading representation.
        if !value.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return None;
        }
        let field = format!("{key}{value}");
        for chunk in field.as_bytes().chunks(w) {
            rows.push(Line::raw(String::from_utf8(chunk.to_vec()).ok()?));
            if rows.len() + 2 > h {
                return None;
            }
        }
    }
    rows.push(Line::raw(""));
    rows.push(Line::from(KEYS));
    Some(rows)
}

fn response(event: &Event) -> Option<bool> {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => match (key.code, key.modifiers) {
            (KeyCode::F(8), KeyModifiers::NONE) => Some(true),
            (KeyCode::Enter | KeyCode::Esc, _)
            | (KeyCode::Char('c' | 'd'), KeyModifiers::CONTROL) => Some(false),
            _ => None,
        },
        Event::Resize(_, _) | Event::FocusLost | Event::Paste(_) => Some(false),
        _ => None,
    }
}

/// No pending id, a terminal read/write failure, clipped arguments, resize,
/// a timeout, a cancelled call, or a new binding can ever produce a grant.
pub(super) async fn review(
    conversation: &Conversation,
    request: ApprovalView,
    input: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<Option<&'static str>> {
    let id = request.id;
    let result = async {
        let mut guard = AltScreen::enter()?;
        guard.clear()?;
        let mut painted = None;
        guard.draw_approval(|frame| {
            let area = frame.area();
            let size = (area.width, area.height);
            if let Some(rows) = layout(&request, size) {
                frame.render_widget(Paragraph::new(rows), area);
                painted = Some(size);
            }
        })?;
        let Some(size) = painted else {
            return Ok((false, Some(DOES_NOT_FIT)));
        };
        // Never interpret already queued input from the previously painted
        // workspace or picker as confirmation of this fresh request.
        if !input.is_empty() {
            return Ok((false, None));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        // Check only while this exact request is waiting. All identity,
        // argument matching, deadlines and cancellation remain authoritative
        // at the call, not at the UI.
        loop {
            if conversation.mcp_approval().is_none_or(|view| view.id != id) {
                return Ok((false, None));
            }
            tokio::select! {
                event = input.recv() => {
                    let Some(event) = event else { return Ok((false, None)); };
                    if let Some(allow) = response(&event) {
                        // Resize events may not reach the input queue until
                        // after an approval key. Verify actual dimensions too.
                        return Ok((allow && crossterm::terminal::size().ok() == Some(size), None));
                    }
                }
                () = tokio::time::sleep_until(deadline) => return Ok((false, None)),
                () = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    }
    .await;
    match result {
        Ok((allow, notice)) => {
            conversation.decide_mcp(id, allow);
            Ok(notice)
        }
        Err(error) => {
            conversation.decide_mcp(id, false);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn ask(args: &str) -> ApprovalView {
        ApprovalView {
            id: 1,
            server: "fixture".into(),
            tool: "echo".into(),
            arguments: args.into(),
        }
    }

    #[test]
    fn complete_visible_arguments_or_no_approval() {
        let text = r#"{"text":"12345     space    \u4e2d"}"#;
        let req = ask(text);
        let rows = layout(&req, (36, 18)).unwrap();
        let rows: Vec<_> = rows.into_iter().map(|l| l.to_string()).collect();
        assert_eq!(
            rows[4..rows.len() - 2].concat(),
            format!("Arguments: {text}")
        );
        assert!(layout(&ask(&"s".repeat(500)), (36, 8)).is_none());
        assert!(layout(&ask("{\"x\":\"小鱼\"}"), (80, 24)).is_none());
        assert!(layout(&ask("{}"), (20, 24)).is_none());
    }

    #[test]
    fn enter_is_deny_and_only_an_unmodified_f8_press_can_grant() {
        let key = |code, modifiers| Event::Key(KeyEvent::new(code, modifiers));
        assert_eq!(
            response(&key(KeyCode::Enter, KeyModifiers::NONE)),
            Some(false)
        );
        assert_eq!(
            response(&key(KeyCode::F(8), KeyModifiers::NONE)),
            Some(true)
        );
        assert_eq!(response(&key(KeyCode::F(8), KeyModifiers::ALT)), None);
        // F9 opens Swarm review outside this modal; it is never an MCP grant.
        assert_eq!(response(&key(KeyCode::F(9), KeyModifiers::NONE)), None);
        assert_eq!(response(&key(KeyCode::Char('y'), KeyModifiers::NONE)), None);
        assert_eq!(response(&Event::Paste("F8".into())), Some(false));
        assert_eq!(response(&Event::Resize(80, 24)), Some(false));
        assert_eq!(
            response(&Event::Key(KeyEvent::new_with_kind(
                KeyCode::F(8),
                KeyModifiers::NONE,
                KeyEventKind::Release
            ))),
            None
        );
    }
}
