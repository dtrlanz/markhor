use serde::Deserialize;

/// Response of `GET /models`. The endpoint isn't paginated.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ListModelsResponse {
    pub data: Vec<ModelInfo>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ModelInfo {
    pub id: String,

    /// Unix timestamp. Compatible servers may omit it.
    #[serde(default)]
    pub created: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openai_and_minimal_compatible_responses() {
        let openai = r#"{"object":"list","data":[
            {"id":"gpt-4o","object":"model","created":1715367049,"owned_by":"system"}]}"#;
        let parsed: ListModelsResponse = serde_json::from_str(openai).unwrap();
        assert_eq!(parsed.data[0].id, "gpt-4o");
        assert_eq!(parsed.data[0].created, Some(1715367049));

        let minimal: ListModelsResponse =
            serde_json::from_str(r#"{"data":[{"id":"llama3"}]}"#).unwrap();
        assert_eq!(minimal.data[0].created, None);
    }
}
