//! Keep the browser fallback URL on a temporary screen, out of chat history.

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::widgets::{Paragraph, Wrap};
use sakanacode_core::{chatgpt, providers};
use tokio::sync::mpsc;

use super::terminal::TerminalGuard;

/// An explicit /login may reuse a previous CLI sign-in. Running it again on
/// the ChatGPT provider always opens the browser to renew the session.
pub(super) async fn run(
    guard: &mut TerminalGuard,
    input: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<Option<Vec<String>>> {
    let login = if !providers::active().is_chatgpt() && chatgpt::check().is_ok() {
        None
    } else {
        Some(chatgpt::BrowserLogin::start().await?)
    };
    let message = if let Some(login) = &login {
        login.open_browser();
        format!("Sign in with ChatGPT in your browser  ·  esc cancel\n\nIf the browser didn't open, visit:\n{}", login.manual_url())
    } else {
        "Loading models from your saved ChatGPT session  ·  esc cancel".into()
    };
    let sign_in = async move {
        if let Some(login) = login {
            login.finish().await?;
        }
        providers::activate_chatgpt().await
    };
    tokio::pin!(sign_in);
    guard.prepare_picker()?;
    loop {
        guard.draw(|frame| {
            let text = Paragraph::new(message.as_str()).wrap(Wrap { trim: false });
            frame.render_widget(text, frame.area());
        })?;
        tokio::select! {
            models = &mut sign_in => return models.map(Some),
            event = input.recv() => match event {
                None => return Ok(None),
                Some(Event::Key(key)) if key.kind == KeyEventKind::Press
                    && (key.code == KeyCode::Esc || (key.modifiers.contains(KeyModifiers::CONTROL)
                        && key.code == KeyCode::Char('c'))) => return Ok(None),
                _ => {}
            },
        }
    }
}
