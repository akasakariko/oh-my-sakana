//! Serializable audit shapes for one hook-point invocation, persisted as a
//! [`crate::transcript::Record::Middleware`] line in the session jsonl.
//!
//! Each applied entry stores the side the message log lacks, so the
//! trajectory stays reconstructable from the transcript alone:
//! - request-shaping actions (`model.system.append`, `model.system.replace`,
//!   `model.request.rewrite`) store `after` — the injected/replacement
//!   content; the pre-mutation history is already on disk as messages.
//! - `model.response.rewrite` and `tool.result.rewrite` store `before` — the
//!   value the rewrite replaced; the rewritten value is what gets recorded as
//!   the adjacent message. Chained rewrites each store their own `before`;
//!   a replaced tool result is stored up to `AUDIT_RESULT_MAX_BYTES`.
//! - `tool.input.rewrite` stores both sides: the assistant message carries
//!   the ORIGINAL arguments, and no message ever records what actually
//!   executed.
//! - `tool.short_circuit` and `model.short_circuit` store neither (no
//!   original ever existed; a short-circuited model reply is recorded as the
//!   assistant message); the winning deny/ask decision stores the denial text
//!   as `after`.

use serde::{Deserialize, Serialize};

/// One middleware mutation the host actually applied, in application order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedMiddlewareAction {
    pub module_id: String,
    /// Action name, e.g. `tool.result.rewrite`.
    pub action: String,
    /// The value this mutation replaced, when the replaced value appears in
    /// no transcript message; absent when nothing pre-existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    /// The injected/replacement content, when no transcript message records
    /// it (e.g. injected system content, the executed tool arguments).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// A proposal that did not become the final value.
///
/// A weaker or duplicate tool decision, a superseded short-circuit, an
/// over-budget rewrite, a proposal from the wrong hook, or an
/// action the module lacks permission for. Its content never influenced the
/// trajectory; only the shape is kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedMiddlewareAction {
    pub module_id: String,
    pub action: String,
    /// Serialized byte size of the losing proposal.
    pub bytes: usize,
}

/// Everything middleware did at one hook-point invocation, in order.
///
/// One transcript record is appended per invocation that applied or proposed
/// anything; silent invocations leave no record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MiddlewarePointAudit {
    /// Hook point, e.g. `tool.after_execute`.
    pub point: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub applied: Vec<AppliedMiddlewareAction>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<RejectedMiddlewareAction>,
}

impl MiddlewarePointAudit {
    pub fn new(point: &str) -> Self {
        Self {
            point: point.to_owned(),
            ..Self::default()
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.applied.is_empty() && self.rejected.is_empty()
    }

    /// `Some(self)` when anything was recorded, for callers that persist
    /// only non-empty audits.
    pub fn into_nonempty(self) -> Option<Self> {
        (!self.is_empty()).then_some(self)
    }

    /// For provisional session data, preserve what changed and who changed
    /// it without persisting either side of a private value.
    pub(crate) fn omit_content(&mut self) {
        for applied in &mut self.applied {
            applied.before = None;
            applied.after = None;
        }
    }

    /// Stamp an applied mutation.
    pub(crate) fn record_applied(
        &mut self,
        module_id: &str,
        action: &str,
        before: Option<&str>,
        after: Option<&str>,
    ) {
        self.applied.push(AppliedMiddlewareAction {
            module_id: module_id.to_owned(),
            action: action.to_owned(),
            before: before.map(str::to_owned),
            after: after.map(str::to_owned),
        });
    }

    /// Stamp a proposal that did not become the final value.
    pub(crate) fn record_rejected(&mut self, module_id: &str, action: &str, bytes: usize) {
        self.rejected.push(RejectedMiddlewareAction {
            module_id: module_id.to_owned(),
            action: action.to_owned(),
            bytes,
        });
    }
}

/// Serialize an audit payload; log on failure so an incomplete audit is
/// visible. Failure never aborts the turn.
pub(crate) fn audit_json<T: serde::Serialize>(value: &T, what: &str) -> Option<String> {
    serde_json::to_string(value)
        .inspect_err(|error| log::warn!("middleware audit: failed to serialize {what}: {error}"))
        .ok()
}
