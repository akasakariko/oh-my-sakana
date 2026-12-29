//! Append host-selected project instructions to the base system prompt.
//! The embedded module receives only text, not filesystem authority.

#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

use bindings::sakanacode::middleware::host;
use bindings::Guest;
use protocol::{MiddlewareEventEnvelope, MiddlewareEventPayload};
use sakanacode_sdk::middleware as protocol;
use serde_json::{json, Value};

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

/// A valid, action-free response.
fn empty_response(invocation_id: &str) -> String {
    response(invocation_id, Vec::new())
}

fn response(invocation_id: &str, actions: Vec<Value>) -> String {
    json!({
        "plugin_api": "sakanacode.middleware.v0",
        "invocation_id": invocation_id,
        "actions": actions,
    })
    .to_string()
}

fn handle_inner(event_json: &str) -> String {
    let event: MiddlewareEventEnvelope = match serde_json::from_str(event_json) {
        Ok(event) => event,
        Err(error) => {
            host::log("warn", &format!("agents_md_loader: invalid event: {error}"));
            return empty_response("");
        }
    };

    // We need the assembled request messages so we can preserve the existing
    // base system prompt while adding AGENTS.md to it.
    let MiddlewareEventPayload::ModelBeforeCallPayload(payload) = &event.payload else {
        return empty_response(&event.invocation_id);
    };

    let existing_system_prompt = payload
        .messages
        .iter()
        .find(|message| message.role == "system")
        .and_then(|message| message.content.as_deref())
        .unwrap_or("");

    let parents = event.state.get("parents").and_then(Value::as_array);
    let local = event.state.get("local").and_then(Value::as_str);
    let rules: Vec<_> = parents
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(local)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect();
    let mut selected = Vec::new();
    let mut remaining = event.limits.max_output_bytes as usize;
    // Fit the serialized result, not only the raw text (newlines and quotes
    // can expand). Take a nearest-first suffix, then render it root first.
    let single =
        "The following project-specific instructions come from the workspace's AGENTS.md file:";
    let nested = "Project-specific AGENTS.md instructions, from checkout root to working directory. More specific instructions come last and take precedence:";
    let header = if parents.is_some_and(|p| !p.is_empty()) {
        nested
    } else {
        single
    };
    let prefix = append_section(existing_system_prompt, header);
    let action = |content: &str| {
        response(
            &event.invocation_id,
            vec![json!({
                "type": "model.system.replace", "content": content
            })],
        )
    };
    remaining = remaining.saturating_sub(action(&prefix).len());
    for rule in rules.into_iter().rev() {
        // A JSON string's surrounding quotes are already in the response;
        // the two newlines between sections occupy four serialized bytes.
        let bytes = serde_json::to_string(rule).unwrap().len() + 2;
        if bytes <= remaining {
            remaining -= bytes;
            selected.push(rule);
        } else {
            host::log(
                "warn",
                "agents_md_loader: instruction exceeds remaining prompt budget",
            );
        }
    }
    if selected.is_empty() {
        return empty_response(&event.invocation_id);
    }
    let mut prompt = prefix;
    for rule in selected.into_iter().rev() {
        prompt.push_str("\n\n");
        prompt.push_str(rule);
    }
    action(&prompt)
}

fn append_section(existing_system_prompt: &str, section: &str) -> String {
    let existing = existing_system_prompt.trim_end();
    if existing.is_empty() {
        section.to_owned()
    } else {
        format!("{existing}\n\n{section}")
    }
}

#[cfg(test)]
mod tests {
    use super::append_section;

    #[test]
    fn append_section_preserves_existing_prompt() {
        assert_eq!(
            append_section("base prompt", "agents"),
            "base prompt\n\nagents"
        );
    }

    #[test]
    fn append_section_becomes_prompt_when_existing_is_empty() {
        assert_eq!(append_section("   ", "agents"), "agents");
    }
}

bindings::export!(Component with_types_in bindings);
