//! Root error types for sakanacode-core.
//!
//! To enable m17n of error messages, the error types defined here holds
//! machine-readable error code and the error parameters that can be used
//! when displaying the error.

use std::borrow::Cow;

use serde::Serialize;

/// A tool stopped in response to cancellation, not an execution failure.
#[derive(Debug)]
pub(crate) struct ToolCancelled(pub(crate) &'static str);

impl std::fmt::Display for ToolCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ToolCancelled {}

/// Trait for errors with error codes and display-parameters.
pub trait CodedError: std::error::Error {
    /// Error code.
    ///
    /// The code is dot-separated ids corresponding to the error message.
    fn code(&self) -> Cow<'_, str>;

    /// Parameters for providing better visualization of the error.
    ///
    /// In the client code, this can be used to populate a localized message
    /// template like `"HTTPレスポンスエラー (コード: {http_response_code})"`.
    fn params(&self) -> Cow<'_, serde_json::Map<String, serde_json::Value>> {
        Cow::Owned(serde_json::Map::new())
    }
}

/// Quick-helper type for converting existing error type to [`Coded`].
#[derive(Debug)]
pub struct Coded<E> {
    inner: E,
    error_code: String,
    params: serde_json::Map<String, serde_json::Value>,
}

impl<E> Coded<E>
where
    E: std::fmt::Debug + std::fmt::Display,
{
    /// Construct [`Coded<E>`] from an inner error and the specified error code.
    pub fn new(inner: E, error_code: &str) -> Self {
        Self {
            inner,
            error_code: error_code.to_owned(),
            params: serde_json::Map::new(),
        }
    }

    /// Add a display parameter, replacing any earlier value under `key`.
    ///
    /// # Panics
    /// If `value` cannot be represented as JSON.
    pub fn with_param<V>(mut self, key: &str, value: V) -> Self
    where
        V: Serialize,
    {
        self.params.insert(
            key.to_owned(),
            serde_json::to_value(value).expect("parameter `value` must be JSON serializable"),
        );
        self
    }
}

impl Coded<String> {
    /// Construct a message-only error with an error code.
    pub fn message_only(msg: &str, error_code: &str) -> Self {
        // because `String` implements `Debug + Display`, this function is almost
        // identical with `new`. But, here, to distinguish intentions, this
        // special function is encouraged to use when emitting message-only errors.
        Self {
            inner: msg.to_owned(),
            error_code: error_code.to_owned(),
            params: serde_json::Map::new(),
        }
    }
}

impl<E> std::fmt::Display for Coded<E>
where
    E: std::fmt::Debug + std::fmt::Display,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.inner, f)?;
        write!(f, " (error_code={})", self.error_code)
    }
}

impl<E> std::error::Error for Coded<E> where E: std::fmt::Debug + std::fmt::Display {}

impl<E> CodedError for Coded<E>
where
    E: std::fmt::Debug + std::fmt::Display,
{
    fn code(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.error_code)
    }

    fn params(&self) -> Cow<'_, serde_json::Map<String, serde_json::Value>> {
        Cow::Borrowed(&self.params)
    }
}
