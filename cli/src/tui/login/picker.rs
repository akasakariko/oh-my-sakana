//! Login screens own terminal input. In particular a secret is never a
//! composer draft, a slash argument, a transcript block or a history entry.
use anyhow::{Context, Result};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::{Paragraph, Wrap};
use sakanacode_core::providers::{self, Provider};
use tokio::sync::mpsc;

use super::super::terminal::AltScreen;
use super::FullScreen;

pub(in crate::tui) enum Target {
    ChatGpt,
    Api(Box<Provider>),
}

pub(in crate::tui) async fn choose(
    guard: &mut impl FullScreen,
    input: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<Target> {
    let method = menu(guard, input, "Sign in to OMS", &["Subscription", "API key"]).await?;
    let subscription = method == 0;
    let choices: Vec<_> = providers::api_login_choices()
        .into_iter()
        .filter(|p| p.is_key_subscription() == subscription)
        .collect();
    let (mut regional, choices): (Vec<_>, Vec<_>) = choices
        .into_iter()
        .partition(|provider| provider.bedrock_region().is_some());
    regional.sort_by(|a, b| a.bedrock_region().cmp(&b.bedrock_region()));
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
                "builtin/xai" => "xAI / Grok API",
                "builtin/mistral" => "Mistral API",
                "builtin/groq" => "Groq API",
                "builtin/nvidia-nim" => "NVIDIA NIM",
                "builtin/azure-openai" => "Azure OpenAI",
                "builtin/anthropic" => "Anthropic API",
                "builtin/anthropic-gateway" => "Anthropic-compatible gateway",
                "builtin/gemini" => "Google Gemini (AI Studio API key)",
                "builtin/vertex-express" => "Google Vertex AI (Express mode)",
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
        if !regional.is_empty() {
            labels.push("Amazon Bedrock (choose source region)".into());
        }
        let i = menu(guard, input, "API key provider", &labels).await?;
        if i == choices.len() {
            let regions: Vec<_> = regional
                .iter()
                .map(|p| p.bedrock_region().unwrap_or_default())
                .collect();
            let selected = menu(guard, input, "Amazon Bedrock source region", &regions).await?;
            return Ok(Target::Api(Box::new(regional[selected].clone())));
        }
        i
    };
    let mut selected = choices[index].clone();
    if let Some((base, models)) = providers::direct_login_route(&selected) {
        let endpoint =
            route_field(guard, input, "HTTPS resource / inference endpoint", &base).await?;
        let defaults = if endpoint.trim_end_matches('/') == base.trim_end_matches('/') {
            models.as_str()
        } else {
            ""
        };
        let ids = route_field(
            guard,
            input,
            "Tool-capable deployment or model IDs (comma-separated)",
            defaults,
        )
        .await?;
        selected = providers::configure_direct_login(&selected, &endpoint, &ids)?;
    }
    Ok(Target::Api(Box::new(selected)))
}

async fn route_field(
    guard: &mut impl FullScreen,
    input: &mut mpsc::UnboundedReceiver<Event>,
    label: &str,
    default: &str,
) -> Result<String> {
    guard.clear()?;
    let mut text = String::new();
    loop {
        guard.draw(|frame| {
            frame.render_widget(
                Paragraph::new(format!(
                    "{label}\nEnter to confirm · Esc to cancel\nDefault: {default}\n\n{text}"
                ))
                .wrap(Wrap { trim: false }),
                frame.area(),
            )
        })?;
        match event(input).await? {
            Event::Key(k) if k.code == KeyCode::Enter => {
                return Ok(if text.is_empty() {
                    default.to_owned()
                } else {
                    text
                })
            }
            Event::Key(k) if k.code == KeyCode::Backspace => {
                text.pop();
            }
            Event::Key(k) if k.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                if let KeyCode::Char(c) = k.code {
                    if c.is_ascii_graphic() && text.len() < 4096 {
                        text.push(c);
                    }
                }
            }
            Event::Paste(s)
                if text.len() + s.len() <= 4096 && s.bytes().all(|c| c.is_ascii_graphic()) =>
            {
                text.push_str(&s)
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

// Use the same strictly flushed surface as other explicit user decisions.
trait KeyChoiceScreen {
    fn present<F: FnOnce(&mut ratatui::Frame)>(&mut self, render: F) -> Result<()>;
    fn live_size(&self) -> Option<(u16, u16)>;
}

impl KeyChoiceScreen for AltScreen {
    fn present<F: FnOnce(&mut ratatui::Frame)>(&mut self, render: F) -> Result<()> {
        self.draw_approval(render)
    }

    fn live_size(&self) -> Option<(u16, u16)> {
        crossterm::terminal::size().ok()
    }
}

// This decision changes key custody, not just menu navigation. The consequence
// and both choices must fit on the same frame; a tiny or resized panel cannot
// authorize temporary use against an unseen warning.
async fn confirm_temporary_key(
    guard: &mut impl KeyChoiceScreen,
    input: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<bool> {
    let mut temporary = false;
    loop {
        let mut shown = None;
        guard.present(|frame| {
            let area = frame.area();
            let text = if area.width >= 30 && area.height >= 8 {
                shown = Some((area.width, area.height));
                format!(
                    "The key wasn't saved.\nNext launch uses the previous\nsaved key, if any.\n\n↑/↓ choose · Enter · Esc\n{} Cancel\n{} Use until OMS exits",
                    if temporary { " " } else { "›" },
                    if temporary { "›" } else { " " },
                )
            } else {
                temporary = false;
                "Key not saved.\nResize or Esc.".to_owned()
            };
            frame.render_widget(Paragraph::new(text), area);
        })?;
        match event(input).await? {
            Event::Resize(..) | Event::FocusLost => temporary = false,
            Event::Key(key) if key.kind == KeyEventKind::Press && key.modifiers.is_empty() => {
                match key.code {
                    KeyCode::Up => temporary = false,
                    KeyCode::Down if shown.is_some() => temporary = true,
                    // The terminal can shrink before its Resize event arrives.
                    KeyCode::Enter => {
                        return Ok(temporary && shown.is_some() && guard.live_size() == shown)
                    }
                    _ => {}
                }
            }
            _ => {}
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
    guard: &mut AltScreen,
    input: &mut mpsc::UnboundedReceiver<Event>,
    provider: &Provider,
) -> Result<String> {
    guard.clear()?;
    let endpoint = provider.login_endpoint()?;
    let env = provider.api_key_from_env().is_some();
    let existing = provider.api_key().is_some();
    let notice = if provider.bedrock_region().is_some() {
        "Use a Bedrock API key for this region. US/global inference profiles can process requests outside the source region. No AWS credential chain.\n"
    } else if provider.cache_key() == "builtin/vercel-token-pass" {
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
    } else if provider.is_vertex_express() {
        "Use a Google Cloud Express mode API key, not an AI Studio key or Application Default Credentials.\n"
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
    // A locator is not a credential. It is shown only for the selected
    // destination, below the normal controls, and is never added to history.
    let locator = provider
        .windows_credential_target()
        .map_or_else(String::new, |target| {
            format!("\n\nWindows Credential Manager target (if saved):\n{target}")
        });
    let mut secret = String::new();
    let mut invalid = false;
    let mut missing = false;
    loop {
        guard.draw(|frame| {
            let feedback = if invalid {
                "Invalid key. Enter one key without whitespace."
            } else if secret.is_empty() && missing {
                "No saved key available. Retry Enter or enter a key."
            } else if secret.is_empty() {
                ""
            } else {
                "••••••••"
            };
            let text = format!(
                "{} · {endpoint}\n{notice}{prompt} · esc cancel\n\n{feedback}{locator}",
                provider.id
            );
            frame.render_widget(
                Paragraph::new(text).wrap(Wrap { trim: false }),
                frame.area(),
            );
        })?;
        match event(input).await? {
            Event::Key(k) if k.code == KeyCode::Enter => {
                if invalid {
                    continue;
                }
                // Recheck an unknown vault on an explicit blank-key retry. A
                // confirmed missing account remains pinned by the provider.
                if secret.is_empty() && provider.api_key().is_none() {
                    missing = true;
                    continue;
                }
                if let Err(error) =
                    provider.finish_api_login((!secret.is_empty()).then_some(secret.as_str()))
                {
                    let Some(retry) = error.downcast_ref::<providers::WindowsKeyNotStored>() else {
                        return Err(error);
                    };
                    guard.clear()?;
                    anyhow::ensure!(
                        confirm_temporary_key(guard, input).await?,
                        "Sign-in cancelled"
                    );
                    retry.use_for_this_process(provider, &secret)?;
                    return Ok(
                        "Temporary key selected; previously stored credentials unchanged".into(),
                    );
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Frame, Terminal};

    struct Screen(Terminal<TestBackend>, Option<(u16, u16)>);

    impl KeyChoiceScreen for Screen {
        fn present<F: FnOnce(&mut Frame)>(&mut self, render: F) -> Result<()> {
            self.0.draw(render)?;
            Ok(())
        }

        fn live_size(&self) -> Option<(u16, u16)> {
            self.1
        }
    }

    async fn choice(width: u16, events: &[Event]) -> (Result<bool>, String) {
        choice_at(width, Some((width, 10)), events).await
    }

    async fn choice_at(
        width: u16,
        actual: Option<(u16, u16)>,
        events: &[Event],
    ) -> (Result<bool>, String) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        for event in events {
            tx.send(event.clone()).unwrap();
        }
        drop(tx);
        let mut screen = Screen(Terminal::new(TestBackend::new(width, 10)).unwrap(), actual);
        let result = confirm_temporary_key(&mut screen, &mut rx).await;
        let rendered = screen
            .0
            .backend()
            .buffer()
            .content()
            .chunks(usize::from(width))
            .map(|row| {
                row.iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n");
        (result, rendered)
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[tokio::test]
    async fn temporary_key_requires_a_visible_deliberate_choice() {
        let enter = key(KeyCode::Enter);
        let down = key(KeyCode::Down);
        let (default, text) = choice(80, std::slice::from_ref(&enter)).await;
        assert!(!default.unwrap());
        assert!(text.contains("Next launch uses the previous\nsaved key, if any."));
        assert!(text.contains("› Cancel") && text.contains("Use until OMS exits"));
        assert!(choice(80, &[down.clone(), enter.clone()]).await.0.unwrap());
        assert!(choice(80, &[down.clone(), key(KeyCode::Esc)])
            .await
            .0
            .is_err());
        assert!(
            !choice(80, &[down.clone(), Event::Resize(80, 10), enter.clone()])
                .await
                .0
                .unwrap()
        );
        for live in [None, Some((20, 8)), Some((79, 10))] {
            assert!(!choice_at(80, live, &[down.clone(), enter.clone()])
                .await
                .0
                .unwrap());
        }
        assert!(!choice(20, &[down, enter]).await.0.unwrap());
    }
}
