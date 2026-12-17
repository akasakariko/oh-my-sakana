//! Keep the browser fallback URL on a temporary screen, out of chat history.

use std::future::Future;

use anyhow::{Context, Result};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::widgets::{Paragraph, Wrap};
use sakanacode_core::{chatgpt, providers};
use tokio::sync::mpsc;

use super::terminal::TerminalGuard;

/// An explicit /login may reuse a previous CLI sign-in. A rejected session
/// falls through to browser approval without deleting saved credentials.
pub(super) async fn run(
    guard: &mut TerminalGuard,
    input: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<Vec<String>> {
    guard.prepare_picker()?;
    if !providers::active().is_chatgpt() && chatgpt::check().is_ok() {
        match wait(
            guard,
            input,
            "Loading models from your saved ChatGPT session  ·  esc cancel",
            providers::activate_chatgpt(),
        )
        .await
        {
            Err(error) if crate::needs_chatgpt_login(&error) => {}
            result => return result?.context("Sign-in cancelled"),
        }
    }

    let login = wait(
        guard,
        input,
        "Starting ChatGPT sign-in  ·  esc cancel",
        chatgpt::BrowserLogin::start(),
    )
    .await?
    .context("Sign-in cancelled")?;
    let message = format!("Sign in with ChatGPT in your browser  ·  esc cancel\n\nIf the browser didn't open, visit:\n{}", login.manual_url());
    login.open_browser();
    wait(guard, input, &message, login.finish())
        .await?
        .context("Sign-in cancelled")?;

    // The grant is already saved. Cancellation here only stops activation.
    wait(
        guard,
        input,
        "ChatGPT login saved, loading models  ·  esc cancel",
        providers::activate_chatgpt(),
    )
    .await
    .context("ChatGPT login saved, but loading models failed")?
    .context("ChatGPT login saved, session activation cancelled")
}

async fn wait<T>(
    guard: &mut TerminalGuard,
    input: &mut mpsc::UnboundedReceiver<Event>,
    message: &str,
    task: impl Future<Output = Result<T>>,
) -> Result<Option<T>> {
    tokio::pin!(task);
    loop {
        guard.draw(|frame| {
            let text = Paragraph::new(message).wrap(Wrap { trim: false });
            frame.render_widget(text, frame.area());
        })?;
        tokio::select! {
            result = &mut task => return result.map(Some),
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
