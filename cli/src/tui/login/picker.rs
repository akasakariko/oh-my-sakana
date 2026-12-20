//! Login screens own terminal input. In particular a secret is never a
//! composer draft, a slash argument, a transcript block or a history entry.
use anyhow::{Context, Result};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::{Paragraph, Wrap};
use sakanacode_core::providers::{self, Provider};
use tokio::sync::mpsc;

use super::FullScreen;

pub(in crate::tui) enum Target {
    ChatGpt,
    Api(Box<Provider>),
}

pub(in crate::tui) async fn choose(
    guard: &mut impl FullScreen,
    input: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<Target> {
    let method = menu(
        guard,
        input,
        "Sign in to OMS",
        &["Subscription", "API key", "Local Ollama (no API key)"],
    )
    .await?;
    if method == 2 {
        anyhow::ensure!(
            !providers::configured()
                .iter()
                .any(|p| p.id == "ollama" && !p.is_ollama()),
            "a custom provider already uses the ollama ID"
        );
        return Ok(Target::Api(Box::new(ollama_host(guard, input).await?)));
    }
    let subscription = method == 0;
    let choices: Vec<_> = providers::api_login_choices()
        .into_iter()
        .filter(|p| p.is_key_subscription() == subscription)
        .collect();
    let mut labels: Vec<_> = choices
        .iter()
        .map(|p| {
            let name = match p.cache_key().as_ref() {
                "builtin/minimax" => "MiniMax International (pay-as-you-go)",
                "builtin/minimax-cn" => "MiniMax China (pay-as-you-go)",
                "builtin/minimax-plan" => "MiniMax International (M Plan)",
                "builtin/minimax-cn-plan" => "MiniMax China (M Plan)",
                "builtin/moonshot" => "Kimi / Moonshot International (pay-as-you-go)",
                "builtin/moonshot-cn" => "Kimi / Moonshot China (pay-as-you-go)",
                "builtin/glm" => "GLM / Z.AI International (standard API)",
                "builtin/glm-cn" => "GLM / Zhipu China (standard API)",
                "builtin/openrouter" => "OpenRouter API",
                "builtin/openai" => "OpenAI API",
                "builtin/deepseek" => "DeepSeek",
                "builtin/vercel-token-pass" => "Vercel Token Pass",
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
    let index = if subscription {
        labels.insert(0, "ChatGPT".to_owned());
        match menu(guard, input, "Subscription provider", &labels).await? {
            0 => return Ok(Target::ChatGpt),
            i => i - 1,
        }
    } else {
        menu(guard, input, "API key provider", &labels).await?
    };
    Ok(Target::Api(Box::new(choices[index].clone())))
}

/// The host is entered only here. Never reuse a generic provider URL or key.
async fn ollama_host(
    guard: &mut impl FullScreen,
    input: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<Provider> {
    let saved = providers::saved_ollama()?;
    let current = saved
        .base_url
        .strip_suffix("/v1")
        .context("invalid saved Ollama endpoint")?;
    let mut value = String::new();
    guard.clear()?;
    loop {
        let origin = if value.is_empty() { current } else { &value };
        let candidate = providers::local_ollama(origin);
        // Keep pasted credentials or other invalid URL text off the screen.
        let shown = if candidate.is_ok() {
            origin
        } else {
            "incomplete or invalid origin"
        };
        guard.draw(|frame| {
            let text = format!("Local Ollama · server host (no API key)\nDefault/saved: {current}\nType or paste an origin, or leave blank to keep it.\nEnter to connect directly · esc cancel\n\n{shown}");
            frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), frame.area());
        })?;
        match event(input).await? {
            Event::Key(k) if k.code == KeyCode::Enter => return candidate,
            Event::Key(k) if k.code == KeyCode::Backspace => {
                value.pop();
            }
            Event::Key(k) if k.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                if let KeyCode::Char(c) = k.code {
                    if c.is_ascii_graphic() && value.len() < 2048 {
                        value.push(c);
                    }
                }
            }
            Event::Paste(text) => {
                anyhow::ensure!(
                    text.len() <= 2048 - value.len() && text.bytes().all(|b| b.is_ascii_graphic()),
                    "invalid Ollama host"
                );
                value.push_str(&text);
            }
            _ => {}
        }
    }
}

async fn menu(
    guard: &mut impl FullScreen,
    input: &mut mpsc::UnboundedReceiver<Event>,
    title: &str,
    options: &[impl AsRef<str>],
) -> Result<usize> {
    guard.clear()?;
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

async fn event(input: &mut mpsc::UnboundedReceiver<Event>) -> Result<Event> {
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

/// Prompt only on an explicit selection; accepting an environment key does
/// not copy it into another store. Pasting malformed text never closes this
/// screen and never spills the rest of the paste into the conversation.
pub(in crate::tui) async fn api_key(
    guard: &mut impl FullScreen,
    input: &mut mpsc::UnboundedReceiver<Event>,
    provider: &Provider,
) -> Result<String> {
    guard.clear()?;
    let endpoint = provider.login_endpoint()?;
    if provider.is_ollama() {
        let origin = endpoint
            .strip_suffix("/v1")
            .context("invalid Ollama endpoint")?;
        let models = super::wait(
            guard,
            input,
            &format!("Checking installed Ollama models at {origin} · esc cancel"),
            async {
                sakanacode_core::model_catalog::refresh_provider(provider)
                    .await
                    .map_err(anyhow::Error::from)
            },
        )
        .await?
        .context("Ollama setup cancelled")?;
        if !providers::register_ollama(provider)? {
            return Ok(format!("Ollama host {origin} saved for the next launch. Current sessions keep their original host"));
        }
        if models.is_empty() {
            return Ok(format!("Ollama connected at {origin}, but no installed local model advertises completion and function tools. OMS does not download models"));
        }
        return Ok(format!("Ollama connected at {origin}"));
    }
    let env = provider.api_key_from_env().is_some();
    let existing = provider.api_key().is_some();
    let notice = if provider.cache_key() == "builtin/vercel-token-pass" {
        "Enable ‘Restrict to Token Pass only’ when creating the key. A standard key can fall back to paid AI Gateway credits.\n"
    } else if matches!(
        provider.cache_key().as_ref(),
        "builtin/moonshot" | "builtin/moonshot-cn"
    ) {
        "Use a Kimi Open Platform key for this region, not a Kimi Code membership key.\n"
    } else if matches!(
        provider.cache_key().as_ref(),
        "builtin/glm" | "builtin/glm-cn"
    ) {
        "Use this region's metered Standard API key, not a GLM Coding Plan key.\n"
    } else if provider.is_key_subscription() {
        "Use this region's M Plan subscription key. Purchased MiniMax credits may be used after the plan allowance. No pay-as-you-go key fallback.\n"
    } else {
        ""
    };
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
                "{} · {endpoint}\n{notice}{prompt} · esc cancel\n\n{feedback}",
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
