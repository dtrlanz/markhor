use reqwest::StatusCode;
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

    /// The request parameter that caused the error, e.g. `temperature`.
    #[serde(default)]
    pub param: Option<String>,

    /// A string for most errors, but compatible servers sometimes send a number.
    #[serde(default)]
    pub code: Option<serde_json::Value>,
}

impl ApiError {
    /// The machine-readable error code, if it is a string (e.g., `invalid_api_key`).
    pub fn code(&self) -> Option<&str> {
        self.code.as_ref()?.as_str()
    }
}

/// What went wrong, for the distinctions callers can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorKind {
    Authentication,
    Permission,
    ModelNotFound,
    /// Too many requests; retrying later may help.
    RateLimit,
    /// The account is out of credit. OpenAI reports this as a 429, but retrying won't help.
    QuotaExceeded,
    InvalidRequest,
    /// The prompt was rejected by content moderation.
    ContentFilter,
    Other,
}

impl ErrorKind {
    /// Classifies an error response. The `code` wins over the status, because OpenAI reuses
    /// statuses (429 for both rate limits and exhausted quota). The status is the fallback for
    /// servers that send no error body or no code.
    pub fn classify(status: StatusCode, error: Option<&ApiError>) -> Self {
        match error.and_then(ApiError::code) {
            Some("invalid_api_key") => return Self::Authentication,
            Some("model_not_found") => return Self::ModelNotFound,
            Some("insufficient_quota") => return Self::QuotaExceeded,
            Some("rate_limit_exceeded") => return Self::RateLimit,
            Some("content_policy_violation" | "invalid_prompt") => return Self::ContentFilter,
            _ => {}
        }
        match status {
            StatusCode::UNAUTHORIZED => Self::Authentication,
            StatusCode::FORBIDDEN => Self::Permission,
            StatusCode::NOT_FOUND => Self::ModelNotFound,
            StatusCode::TOO_MANY_REQUESTS => Self::RateLimit,
            StatusCode::BAD_REQUEST
            | StatusCode::PAYLOAD_TOO_LARGE
            | StatusCode::UNPROCESSABLE_ENTITY => Self::InvalidRequest,
            _ => Self::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn error(body: serde_json::Value) -> ApiError {
        serde_json::from_value::<ErrorResponse>(body).unwrap().error
    }

    #[test]
    fn parses_openai_error_body() {
        let parsed = error(json!({"error": {
            "message": "Unsupported value: 'temperature' does not support 0.2 with this model.",
            "type": "invalid_request_error",
            "param": "temperature",
            "code": "unsupported_value",
        }}));
        assert_eq!(parsed.kind.as_deref(), Some("invalid_request_error"));
        assert_eq!(parsed.param.as_deref(), Some("temperature"));
        assert_eq!(parsed.code(), Some("unsupported_value"));
    }

    #[test]
    fn tolerates_numeric_and_missing_codes() {
        let numeric = error(json!({"error": {"message": "boom", "code": 500}}));
        assert_eq!(numeric.code(), None);
        let bare = error(json!({"error": {"message": "boom"}}));
        assert_eq!((bare.kind, bare.param, bare.code), (None, None, None));
    }

    #[test]
    fn code_wins_over_status() {
        let quota = error(json!({"error": {"message": "x", "code": "insufficient_quota"}}));
        assert_eq!(
            ErrorKind::classify(StatusCode::TOO_MANY_REQUESTS, Some(&quota)),
            ErrorKind::QuotaExceeded
        );
        let key = error(json!({"error": {"message": "x", "code": "invalid_api_key"}}));
        assert_eq!(
            ErrorKind::classify(StatusCode::UNAUTHORIZED, Some(&key)),
            ErrorKind::Authentication
        );
        let model = error(json!({"error": {"message": "x", "code": "model_not_found"}}));
        assert_eq!(
            ErrorKind::classify(StatusCode::BAD_REQUEST, Some(&model)),
            ErrorKind::ModelNotFound
        );
        let policy = error(json!({"error": {"message": "x", "code": "content_policy_violation"}}));
        assert_eq!(
            ErrorKind::classify(StatusCode::BAD_REQUEST, Some(&policy)),
            ErrorKind::ContentFilter
        );
    }

    #[test]
    fn status_is_the_fallback() {
        let cases = [
            (StatusCode::UNAUTHORIZED, ErrorKind::Authentication),
            (StatusCode::FORBIDDEN, ErrorKind::Permission),
            (StatusCode::NOT_FOUND, ErrorKind::ModelNotFound),
            (StatusCode::TOO_MANY_REQUESTS, ErrorKind::RateLimit),
            (StatusCode::BAD_REQUEST, ErrorKind::InvalidRequest),
            (StatusCode::UNPROCESSABLE_ENTITY, ErrorKind::InvalidRequest),
            (StatusCode::INTERNAL_SERVER_ERROR, ErrorKind::Other),
        ];
        for (status, expected) in cases {
            assert_eq!(ErrorKind::classify(status, None), expected, "{status}");
        }
    }
}
