//! Login screens own terminal input. In particular a secret is never a
//! composer draft, a slash argument, a transcript block or a history entry.
use super::super::input::TerminalEvents;
use anyhow::{Context, Result};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::{Paragraph, Wrap};
use sakanacode_core::providers::{self, Provider};

use super::TerminalGuard;

pub(in crate::tui) enum Target {
    ChatGpt,
    Api(Box<Provider>),
}

pub(in crate::tui) async fn choose(
    guard: &mut TerminalGuard,
    input: &mut TerminalEvents,
) -> Result<Target> {
    let mut choices = providers::api_login_choices();
    let sakana = choices
        .iter()
        .position(|p| p.cache_key() == "builtin/sakana-ai");
    let mut methods = vec!["Subscription", "API key"];
    if sakana.is_some() {
        methods.push("Sakana AI");
    }
    let method = menu(guard, input, "Sign in to OMS", &methods).await?;
    if method == 0 {
        menu(guard, input, "Subscription provider", &["ChatGPT"]).await?;
        return Ok(Target::ChatGpt);
    }
    if let Some(index) = sakana {
        let provider = choices.remove(index);
        if method == 2 {
            return Ok(Target::Api(Box::new(provider)));
        }
        // Keep the legacy gateway available when it points elsewhere.
        choices.retain(|p| p != providers::bundled() || !p.uses_sakana_api());
    }
    let labels: Vec<_> = choices
        .iter()
        .map(|p| {
            let name = match p.cache_key().as_ref() {
                "builtin/openai" => "OpenAI API",
                "builtin/deepseek" => "DeepSeek",
                "builtin/opencode-go" => "OpenCode Go",
                "builtin/commandcode-goat" => "Command Code GOAT",
                _ => &p.id,
            };
            format!(
                "{name}  ({})",
                p.login_endpoint()
                    .unwrap_or_else(|_| "unsupported URL".into())
            )
        })
        .collect();
    let index = menu(guard, input, "API key provider", &labels).await?;
    Ok(Target::Api(Box::new(choices[index].clone())))
}

async fn menu(
    guard: &mut TerminalGuard,
    input: &mut TerminalEvents,
    title: &str,
    options: &[impl AsRef<str>],
) -> Result<usize> {
    guard.prepare_picker()?;
    let mut selected: usize = 0;
    loop {
        guard.draw(|frame| {
            let height = usize::from(frame.area().height.saturating_sub(3)).max(1);
            let start = selected.saturating_sub(height - 1);
            let mut text = format!("{title}\n↑/↓ choose · enter continue · esc cancel\n\n");
            for (i, option) in options.iter().enumerate().skip(start).take(height) {
                text.push_str(if i == selected { "› " } else { "  " });
                text.push_str(option.as_ref());
                text.push('\n');
            }
            frame.render_widget(Paragraph::new(text), frame.area());
        })?;
        if let Event::Key(key) = event(input).await? {
            match key.code {
                KeyCode::Up => selected = selected.saturating_sub(1),
                KeyCode::Down => selected = (selected + 1).min(options.len() - 1),
                KeyCode::Enter => return Ok(selected),
                _ => {}
            }
        }
    }
}

async fn event(input: &mut TerminalEvents) -> Result<Event> {
    loop {
        let event = input.recv().await.context("Sign-in cancelled")?;
        if let Event::Key(KeyEvent {
            kind,
            code,
            modifiers,
            ..
        }) = event
        {
            if kind == KeyEventKind::Release {
                continue;
            }
            anyhow::ensure!(
                code != KeyCode::Esc
                    && !(code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL)),
                "Sign-in cancelled"
            );
        }
        return Ok(event);
    }
}

fn prefer_manual() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
        || (cfg!(all(unix, not(target_os = "macos")))
            && std::env::var_os("DISPLAY").is_none()
            && std::env::var_os("WAYLAND_DISPLAY").is_none())
}

/// Returns the storage message and whether the browser login already fetched models.
pub(in crate::tui) async fn api_key(
    guard: &mut TerminalGuard,
    input: &mut TerminalEvents,
    provider: &Provider,
) -> Result<(String, bool)> {
    if provider.cache_key() == "builtin/sakana-ai" && provider.api_key_from_env().is_none() {
        let manual = "Enter API key manually";
        let browser = "Sign in with Sakana AI";
        let options = if prefer_manual() {
            [manual, browser]
        } else {
            ["Sign in with Sakana AI (recommended)", manual]
        };
        let selected = menu(guard, input, "Sakana AI", &options).await?;
        if options[selected] != manual {
            let result = super::wait(
                guard,
                input,
                "Sign in with Sakana AI in your browser · esc cancel",
                provider.sign_in_with_sakana(),
            )
            .await;
            match result {
                Ok(Some(())) => {
                    return Ok((
                        format!("Key stored ({})", Provider::login_storage_label()),
                        true,
                    ))
                }
                Ok(None) => anyhow::bail!("Sign-in cancelled"),
                Err(_) => {
                    menu(guard, input, "Browser sign-in failed", &[manual]).await?;
                }
            }
        }
    }
    Ok((manual_key(guard, input, provider).await?, false))
}

/// Prompt only on an explicit selection; accepting an environment key does
/// not copy it into another store. Pasting malformed text never closes this
/// screen and never spills the rest of the paste into the conversation.
async fn manual_key(
    guard: &mut TerminalGuard,
    input: &mut TerminalEvents,
    provider: &Provider,
) -> Result<String> {
    guard.prepare_picker()?;
    let endpoint = provider.login_endpoint()?;
    let env = provider.api_key_from_env().is_some();
    let existing = provider.api_key().is_some();
    let storage = Provider::login_storage_label();
    let prompt = if env {
        "Use the configured environment key · enter confirm".to_owned()
    } else {
        format!(
            "API key (hidden) · {storage}\nType or paste a key · enter confirm{}",
            if existing {
                " · leave blank to keep saved key"
            } else {
                ""
            }
        )
    };
    let mut secret = String::new();
    let mut invalid = false;
    loop {
        guard.draw(|frame| {
            let feedback = if invalid {
                "Invalid key. Enter one key without whitespace."
            } else if secret.is_empty() {
                ""
            } else {
                "••••••••"
            };
            let text = format!(
                "{} · {endpoint}\n{prompt} · esc cancel\n\n{feedback}",
                provider.id
            );
            frame.render_widget(
                Paragraph::new(text).wrap(Wrap { trim: false }),
                frame.area(),
            );
        })?;
        match event(input).await? {
            Event::Key(k) if k.code == KeyCode::Enter => {
                if invalid || secret.is_empty() && !existing {
                    invalid = true;
                    continue;
                }
                provider.finish_api_login((!secret.is_empty()).then_some(secret.as_str()))?;
                return Ok(if env {
                    "Environment key selected".into()
                } else if secret.is_empty() {
                    "Saved key selected".into()
                } else {
                    format!("Key stored ({storage})")
                });
            }
            Event::Key(k) if !env && k.code == KeyCode::Backspace => {
                invalid = false;
                secret.pop();
            }
            Event::Key(k) if !env && k.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                if let KeyCode::Char(c) = k.code {
                    if invalid {
                        secret.clear();
                    }
                    invalid = !c.is_ascii_graphic() || secret.len() >= 8192;
                    if !invalid {
                        secret.push(c);
                    }
                }
            }
            Event::Paste(text) if !env => {
                if invalid {
                    secret.clear();
                }
                invalid = text.is_empty()
                    || text.len() > 8192 - secret.len()
                    || !text.bytes().all(|c| c.is_ascii_graphic());
                if !invalid {
                    secret.push_str(&text);
                }
            }
            _ => {}
        }
    }
}
