//! Session-title middleware.
//!
//! A Sakana Code WASM middleware component (`sakanacode:middleware` world) that gives each
//! session a name taken from what the conversation turned out to be about.
//!
//! It is also the worked example for the hidden-comment channel, so it walks
//! the whole path a module of this shape takes:
//!
//! 1. `model.before_call` — append to the end of the system prompt how to
//!    rename the session. It carries no current title, so the prefix stays static.
//! 2. The model answers normally and, when the name no longer fits, ends its
//!    reply with a pragma comment. Markdown hides HTML comments, so the user
//!    sees only the answer.
//! 3. `turn.end` — read the final reply's pragma and propose a `session.title.set`
//!    action. The host validates and persists the title and emits `TitleUpdated`.
//! 4. Frontends rename the
//!    session in their list.
//!
//! Nested agent sessions are left alone.

#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

mod pragma;

use bindings::sakanacode::middleware::host;
use bindings::Guest;
use minijinja::{context, Environment, UndefinedBehavior};
use protocol::{MiddlewareEventEnvelope as Envelope, MiddlewareEventPayload as EventPayload};
use sakanacode_sdk::middleware as protocol;
use serde::Deserialize;
use serde_json::{json, Value};

const PLUGIN_API: &str = "sakanacode.middleware.v0";

/// Manifest `[parameters]` for this module.
#[derive(Deserialize, Default)]
struct Parameters {
    /// MiniJinja template with `ui_kind`. Empty disables suggestions.
    #[serde(default)]
    prompt: String,
}

struct Component;

impl Guest for Component {
    /// Handle one serialized `MiddlewareEventEnvelope`, returning a serialized
    /// `MiddlewareModuleResponse`.
    fn handle(event_json: String) -> String {
        handle_inner(&event_json)
    }

    /// Offer no slash commands.
    fn slash_commands(_context_json: String) -> String {
        protocol::no_slash_commands()
    }
}

fn handle_inner(event_json: &str) -> String {
    let event: Envelope = match serde_json::from_str(event_json) {
        Ok(event) => event,
        Err(error) => {
            host::log("warn", &format!("session_title: invalid event: {error}"));
            return response("", Vec::new());
        }
    };

    if event.runtime.is_subagent {
        return response(&event.invocation_id, Vec::new());
    }

    let actions = match &event.payload {
        EventPayload::ModelBeforeCallPayload(payload) => {
            match configured_prompt(&event.runtime.ui_kind) {
                Some(prompt) => {
                    let existing = payload
                        .messages
                        .iter()
                        .find(|message| message.role == "system")
                        .and_then(|message| message.content.as_deref())
                        .unwrap_or("")
                        .trim_end();
                    let content = if existing.is_empty() {
                        prompt
                    } else {
                        format!("{existing}\n\n{prompt}")
                    };
                    vec![json!({ "type": "model.system.replace", "content": content })]
                }
                None => Vec::new(),
            }
        }
        EventPayload::TurnEndPayload(payload) => payload
            .final_reply
            .as_ref()
            .and_then(|reply| pragma::read(reply.content.as_deref().unwrap_or_default()))
            .map(|title| vec![json!({ "type": "session.title.set", "title": title })])
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    response(&event.invocation_id, actions)
}

/// Get the configured prompt, or `None` when no title should be suggested.
///
/// An unreadable parameter table leaves the module out of the way rather than
/// guessing at a prompt, the same choice `base_system_prompt` makes.
fn configured_prompt(ui_kind: &str) -> Option<String> {
    let parameters = match serde_json::from_str::<Parameters>(&host::parameters()) {
        Ok(parameters) => parameters,
        Err(error) => {
            host::log(
                "warn",
                &format!("session_title: invalid parameters; not suggesting titles: {error}"),
            );
            return None;
        }
    };
    let prompt = parameters.prompt.trim();
    if prompt.is_empty() {
        return None;
    }
    match render_prompt(prompt, ui_kind) {
        Ok(rendered) if !rendered.trim().is_empty() => Some(rendered),
        Ok(_) => None,
        Err(error) => {
            host::log(
                "warn",
                &format!("session_title: template render failed: {error}"),
            );
            None
        }
    }
}

/// Render the configured MiniJinja prompt with the UI kind.
fn render_prompt(prompt: &str, ui_kind: &str) -> Result<String, minijinja::Error> {
    let mut environment = Environment::new();
    environment.set_undefined_behavior(UndefinedBehavior::Strict);
    environment
        .template_from_str(prompt)?
        .render(context! { ui_kind => ui_kind })
}

/// A well-formed response carrying `actions`.
fn response(invocation_id: &str, actions: Vec<Value>) -> String {
    json!({
        "plugin_api": PLUGIN_API,
        "invocation_id": invocation_id,
        "actions": actions,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read the default prompt from the shipped manifest.
    fn default_prompt() -> String {
        let manifest: toml::Value = toml::from_str(include_str!("../manifest.toml")).unwrap();
        manifest["parameters"]["prompt"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn rejects_invalid_templates_and_undefined_variables() {
        assert!(render_prompt("{% if ui_kind %}", "gui").is_err());
        assert!(render_prompt("{{ current_title }}", "gui").is_err());
    }

    #[test]
    fn renders_the_current_ui_kind() {
        assert_eq!(
            render_prompt("Client: {{ ui_kind }}", "cli").unwrap(),
            "Client: cli"
        );
        assert_eq!(
            render_prompt("Client: {{ ui_kind }}", "gui").unwrap(),
            "Client: gui"
        );
    }

    #[test]
    fn the_default_prompt_is_shared_across_clients() {
        let prompt = default_prompt();
        let rendered = render_prompt(&prompt, "cli").unwrap();
        for ui_kind in ["gui", "unknown", ""] {
            assert_eq!(render_prompt(&prompt, ui_kind).unwrap(), rendered);
        }
        assert!(
            rendered.contains(r#"<!--pragma[@std/session-title] {"title":"a better title"}-->"#)
        );
        assert!(rendered.contains("no title yet"));
    }

    #[test]
    fn proposes_a_title_only_for_a_main_session_final_reply() {
        let event = json!({
            "plugin_api": PLUGIN_API,
            "invocation_id": "inv-1",
            "session_id": "session-1",
            "point": "turn.end",
            "module_id": "@std/session-title",
            "timestamp_ms": 0,
            "payload": {
                "point": "turn_end",
                "final_reply": {"role": "assistant", "content": "Done. <!--pragma[@std/session-title] {\"title\":\"Rust errors\"}-->"},
                "history_message_count": 2,
                "context_tokens": 0
            },
            "runtime": {"cwd": "/work", "is_subagent": false},
            "limits": {"timeout_ms": 1000, "max_output_bytes": 65536},
            "state": null
        });
        let result: Value = serde_json::from_str(&handle_inner(&event.to_string())).unwrap();
        assert_eq!(
            result["actions"],
            json!([{"type": "session.title.set", "title": "Rust errors"}])
        );

        let mut subagent = event.clone();
        subagent["runtime"]["is_subagent"] = json!(true);
        let ignored: Value = serde_json::from_str(&handle_inner(&subagent.to_string())).unwrap();
        assert_eq!(ignored["actions"], json!([]));
    }
}

bindings::export!(Component with_types_in bindings);
