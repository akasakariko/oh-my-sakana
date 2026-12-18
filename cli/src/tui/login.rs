//! Keep the browser fallback URL on a temporary screen, out of chat history.

mod picker;
pub(super) use picker::{api_key, choose, Target};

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
    renew: bool,
) -> Result<Vec<String>> {
    guard.prepare_picker()?;
    if !renew && chatgpt::check().is_ok() {
        let result = wait(
            guard,
            input,
            "Loading models from your saved ChatGPT session  ·  esc cancel",
            providers::activate_chatgpt(),
        )
        .await;
        if let Some(models) = saved_models(result, crate::needs_chatgpt_login)? {
            return Ok(models);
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

/// Only a rejected saved grant should send a normal retry to the browser.
fn saved_models(
    result: Result<Option<Vec<String>>>,
    needs_login: impl FnOnce(&anyhow::Error) -> bool,
) -> Result<Option<Vec<String>>> {
    match result {
        Err(error) if needs_login(&error) => Ok(None),
        result => result?.context("Sign-in cancelled").map(Some),
    }
}

pub(super) async fn wait<T>(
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

#[cfg(test)]
mod tests {
    use super::saved_models;
    use sakanacode_core::client::LlmError;

    #[test]
    fn only_a_rejected_saved_grant_falls_back_to_browser_approval() {
        let load = |status| LlmError::from_http_status(status, String::new(), None).into();
        assert_eq!(
            saved_models(
                Ok(Some(vec!["available".into()])),
                crate::needs_chatgpt_login
            )
            .unwrap(),
            Some(vec!["available".into()])
        );
        assert_eq!(
            saved_models(Err(load(401)), crate::needs_chatgpt_login).unwrap(),
            None
        );
        assert!(saved_models(Err(load(503)), crate::needs_chatgpt_login).is_err());
        assert!(saved_models(Ok(None), crate::needs_chatgpt_login).is_err());
    }
}
