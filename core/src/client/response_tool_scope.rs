//! A guarded Responses destination is authorized by this request, not by
//! the spelling of a provider response or by a previous conversation item.
use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::Value;

pub(super) const CHATGPT_TOOL_NAMESPACE: &str = "sakana";
const MAX_DECLARED_FUNCTIONS: usize = 4096;
const MAX_FUNCTION_NAME_BYTES: usize = 512;

/// Local destinations offered on one Responses request.
///
/// The default is flat. Only the authenticated subscription transport builds
/// the scoped variant from its outgoing model and declarations. It retains
/// function names, not prompts or schemas.
#[derive(Clone, Default)]
pub struct ResponseToolScope {
    subscription: Option<Arc<BTreeSet<String>>>,
}

impl ResponseToolScope {
    pub(super) fn chatgpt_request(body: &Value, expected_model: &str) -> Self {
        let names = (!expected_model.trim().is_empty()
            && body["model"].as_str() == Some(expected_model))
        .then(|| declared_functions(body))
        .flatten()
        .unwrap_or_default();
        Self {
            subscription: Some(Arc::new(names)),
        }
    }

    /// Sparse added/argument frames can establish fields in either order.
    /// They cannot authorize an action or override an explicit disagreement.
    pub fn allows_partial(&self, namespace: Option<&str>, name: Option<&str>) -> bool {
        self.subscription.as_ref().map_or_else(
            || namespace.is_none(),
            |names| {
                namespace.is_none_or(|s| s == CHATGPT_TOOL_NAMESPACE)
                    && name.is_none_or(|n| names.contains(n))
            },
        )
    }

    /// The real completed subscription item must identify the exact declared
    /// namespace AND function. A flat name or envelope-only call is not proof.
    pub fn allows_completed(&self, item: &Value) -> bool {
        if item["type"] != "function_call" {
            return true;
        }
        if let Some(names) = &self.subscription {
            return item["namespace"].as_str() == Some(CHATGPT_TOOL_NAMESPACE)
                && item["name"].as_str().is_some_and(|n| names.contains(n));
        }
        flat_namespace(item)
    }

    /// Other terminal representations can omit optional metadata but cannot
    /// change the positively completed destination. Never rewrite native replay.
    pub fn allows_terminal(&self, completed: &Value, other: &Value) -> bool {
        if !self.allows_completed(completed) {
            return false;
        }
        if completed["type"] != "function_call" {
            return true;
        }
        if self.subscription.is_none() {
            return flat_namespace(other);
        }
        other
            .get("namespace")
            .is_none_or(|n| n.is_null() || n.as_str() == Some(CHATGPT_TOOL_NAMESPACE))
            && other
                .get("name")
                .is_none_or(|n| n.is_null() || n.as_str() == Some("") || n == &completed["name"])
    }

    /// Compare the destination of two completed call representations.
    ///
    /// A repeated subscription envelope may omit the function name: the
    /// actual item.done already proved the advertised namespace and name.
    /// A positive mismatch never inherits that proof. Keep the flat contract.
    pub fn agrees_on_completed_destination(&self, completed: &Value, other: &Value) -> bool {
        self.allows_terminal(completed, other)
            && (completed["name"] == other["name"]
                || (self.subscription.is_some() && other.get("name").is_none()))
    }

    /// Shape validation may see a sparse final envelope. This check supplies
    /// no authority by itself; the actual item.done is checked separately.
    pub fn allows_public_item_shape(&self, item: &Value) -> bool {
        if item["type"] != "function_call" {
            return true;
        }
        let Ok(namespace) = optional_string(item, "namespace") else {
            return false;
        };
        let Ok(name) = optional_string(item, "name") else {
            return false;
        };
        self.allows_partial(namespace, name)
    }
}

fn optional_string<'a>(item: &'a Value, key: &str) -> Result<Option<&'a str>, ()> {
    match item.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok((!value.is_empty()).then_some(value.as_str())),
        Some(_) => Err(()),
    }
}

fn flat_namespace(item: &Value) -> bool {
    item.get("namespace")
        .is_none_or(|v| v.is_null() || v.as_str() == Some(""))
}

fn declared_functions(body: &Value) -> Option<BTreeSet<String>> {
    let tools = body.get("tools")?.as_array()?;
    let mut group = None;
    for tool in tools {
        match tool["type"].as_str() {
            Some("web_search") => (),
            Some("namespace") if group.is_none() && tool["name"] == CHATGPT_TOOL_NAMESPACE => {
                group = Some(tool["tools"].as_array()?);
            }
            _ => return None, // do not collapse ambiguous flat and scoped declarations
        }
    }
    let functions = group?;
    if functions.len() > MAX_DECLARED_FUNCTIONS {
        return None;
    }
    let mut names = BTreeSet::new();
    for function in functions {
        let name = function["name"].as_str()?;
        if function["type"] != "function"
            || name.is_empty()
            || name.len() > MAX_FUNCTION_NAME_BYTES
            || !names.insert(name.to_owned())
        {
            return None;
        }
    }
    Some(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn subscription_only_trusts_unambiguous_declarations_in_this_request() {
        let function = json!({"type":"function","name":"read_file"});
        let group =
            |functions: Vec<Value>| json!({"type":"namespace","name":"sakana","tools":functions});
        let call = json!({"type":"function_call","namespace":"sakana","name":"read_file"});
        let known = group(vec![function.clone()]);
        let scope = ResponseToolScope::chatgpt_request(
            &json!({"model":"fixture","tools":[known, {"type":"web_search"}]}),
            "fixture",
        );
        assert!(scope.allows_partial(None, None));
        assert!(scope.allows_partial(Some("sakana"), None));
        assert!(scope.allows_partial(None, Some("read_file")));
        assert!(scope.allows_completed(&call));
        assert!(
            !ResponseToolScope::chatgpt_request(&json!({"model":"","tools":[known]}), "")
                .allows_completed(&call)
        );
        assert!(!scope.allows_partial(Some("other"), Some("read_file")));
        assert!(!scope.allows_partial(Some("sakana"), Some("other")));
        for tools in [
            json!([]),
            json!([function]),
            json!([known, function]),
            json!([known, known]),
            json!([group(vec![function.clone(), function])]),
            json!([{"type":"namespace","name":"elsewhere","tools":[{"type":"function","name":"read_file"}]}]),
        ] {
            let denied = ResponseToolScope::chatgpt_request(
                &json!({"model":"fixture","tools":tools}),
                "fixture",
            );
            assert!(!denied.allows_completed(&call));
            assert!(!denied.allows_completed(&json!({"type":"function_call","name":"read_file"})));
        }
    }
}
