//! Error types related to session and communication.
use std::borrow::Cow;

use crate::client::LlmError;
use crate::CodedError;

/// Error from an LLM call.
#[derive(Debug)]
pub enum SessionError {
    /// An LLM call failed.
    LlmCall(LlmError),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LlmCall(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SessionError {}

impl CodedError for SessionError {
    fn code(&self) -> Cow<'_, str> {
        match self {
            Self::LlmCall(e) => format!("session.{}", e.code()).into(),
        }
    }
}

/// Error when opening a session.
#[derive(Clone, Debug)]
pub enum OpenSessionError {
    /// The session is already open elsewhere: in another process, or in a
    /// conversation here that has not finished shutting down.
    SessionInUse { session_id: String },
    /// Could not open or exclusively own the transcript for replay.
    TranscriptUnavailable { session_id: String, reason: String },
    TrustRequired {
        session_id: String,
        /// Signature required.
        ///
        /// Pass it to [`trust_signature`] after the user approves the prompts.
        ///
        /// Signature is a string with `"CASE_SENSITIVE_PATH\tSHA-256_OF_ALL_PROMPTS"`
        signature: String,
    },
}

impl std::fmt::Display for OpenSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SessionInUse { session_id } => write!(
                f,
                "session {} is open in another sakanacode process",
                session_id
            ),
            Self::TranscriptUnavailable { session_id, reason } => {
                write!(
                    f,
                    "cannot open transcript for session {session_id}: {reason}"
                )
            }
            Self::TrustRequired { session_id, .. } => write!(
                f,
                "session {session_id} requires the project's prompts to be trusted first"
            ),
        }
    }
}

impl std::error::Error for OpenSessionError {}

impl CodedError for OpenSessionError {
    fn code(&self) -> Cow<'_, str> {
        match self {
            Self::SessionInUse { .. } => Cow::from("session.locked"),
            Self::TranscriptUnavailable { .. } => Cow::from("session.transcript_unavailable"),
            Self::TrustRequired { .. } => Cow::from("session.not_trusted"),
        }
    }
    fn params(&self) -> Cow<'_, serde_json::Map<String, serde_json::Value>> {
        match self {
            Self::SessionInUse { session_id } | Self::TranscriptUnavailable { session_id, .. } => {
                Cow::Owned(serde_json::Map::from_iter([(
                    "session_id".to_owned(),
                    serde_json::json!(session_id),
                )]))
            }
            Self::TrustRequired {
                session_id,
                signature,
            } => Cow::Owned(serde_json::Map::from_iter([
                ("session_id".to_owned(), serde_json::json!(session_id)),
                ("signature".to_owned(), serde_json::json!(signature)),
            ])),
        }
    }
}
