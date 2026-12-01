use serde::Deserialize;

/// Error body returned with non-2xx statuses: `{"error": {...}}`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ErrorResponse {
    pub error: ApiError,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ApiError {
    pub message: String,

    #[serde(default, rename = "type")]
    pub kind: Option<String>,

    #[serde(default)]
    pub param: Option<String>,

    /// A string for most errors, but compatible servers sometimes send a number.
    #[serde(default)]
    pub code: Option<serde_json::Value>,
}
