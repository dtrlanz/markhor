//! OpenAI extension.
//!
//! Targets the Chat Completions API, which many OpenAI-compatible servers also implement; set
//! [`ClientConfig::api_base_url`] to use one of those.

use std::sync::Arc;

use async_trait::async_trait;
use markhor_core::{
    chat::ChatModel,
    dependencies::{ApiKey, BuildFrom, Provide},
    extension::{Extension, InitExtensionError},
};

// Some `api` items (error details, model metadata) aren't read yet.
#[allow(dead_code, unused_imports)]
mod api;
mod chat;

pub use chat::ChatClient;

use api::{DEFAULT_BASE_URL, ErrorResponse, ListModelsResponse};

const EXTENSION_URI: &str = "https://github.com/dtrlanz/markhor/tree/main/extensions/src/openai";

#[derive(Debug, Provide)]
pub struct Client {
    // unique per client instance but shared across models
    #[provide(each)]
    inner: Arc<ClientInner>,
    #[provide(default)]
    model_list: Vec<String>,
}

/// Lets callers pass a `ClientConfig` to `Session::add_extension`. The session-provided client
/// supplies the API key and HTTP client, and the config replaces the default.
impl BuildFrom<ClientConfig> for Client {
    type Requirements = Client;

    fn build_from(config: ClientConfig, client: Client) -> Self {
        Client {
            inner: Arc::new(ClientInner {
                api_key: client.inner.api_key.clone(),
                config: Arc::new(config),
                http_client: client.inner.http_client.clone(),
            }),
            model_list: client.model_list,
        }
    }
}

#[derive(Debug, Provide)]
pub struct ClientInner {
    // unique per client instance
    #[provide(each, filter = |k| k.provider_is("openai"))]
    api_key: ApiKey,
    // shared across client instances
    #[provide(default)]
    config: Arc<ClientConfig>,
    #[provide(default)]
    http_client: Arc<reqwest::Client>,
}

impl ClientInner {
    fn url(&self, path: &str) -> String {
        let base = self
            .config
            .api_base_url
            .as_deref()
            .unwrap_or(DEFAULT_BASE_URL);
        format!("{}/{}", base.trim_end_matches('/'), path)
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.authorize(self.http_client.get(self.url(path)))
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.authorize(self.http_client.post(self.url(path)))
    }

    fn authorize(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request.bearer_auth(self.api_key.key())
    }

    /// Lists the ids of all models, newest first.
    async fn list_models(&self) -> Result<Vec<String>, ListModelsError> {
        let response = self.get("models").send().await?;
        let status = response.status();
        let body = response.bytes().await?;
        if !status.is_success() {
            let message = match serde_json::from_slice::<ErrorResponse>(&body) {
                Ok(err) => err.error.message,
                Err(_) => String::from_utf8_lossy(&body).into_owned(),
            };
            return Err(ListModelsError::Api { status, message });
        }

        let mut models = serde_json::from_slice::<ListModelsResponse>(&body)?.data;
        // The API doesn't document an order. Stable sort keeps the server's order when
        // `created` is missing.
        models.sort_by_key(|m| std::cmp::Reverse(m.created));
        Ok(models.into_iter().map(|m| m.id).collect())
    }
}

#[derive(Debug, thiserror::Error)]
enum ListModelsError {
    #[error("request failed: {0}")]
    Network(#[from] reqwest::Error),
    #[error("invalid response: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("{status}: {message}")]
    Api {
        status: reqwest::StatusCode,
        message: String,
    },
}

#[async_trait]
impl Extension for Client {
    fn uri(&self) -> &str {
        EXTENSION_URI
    }

    fn name(&self) -> &str {
        "OpenAI Client"
    }

    fn description(&self) -> &str {
        "Client for OpenAI's chat models and OpenAI-compatible servers"
    }

    async fn initialize(&mut self) -> Result<(), InitExtensionError> {
        // `InitExtensionError` has no variant for network/API failures. Until it does, a
        // failed listing is logged and leaves the extension without chat models.
        match self.inner.list_models().await {
            Ok(models) => self.model_list = self.inner.config.select_models(models),
            Err(error) => tracing::warn!(%error, "failed to list OpenAI models"),
        }
        Ok(())
    }

    fn chat_models(&self) -> Vec<Box<dyn ChatModel>> {
        self.model_list
            .iter()
            .map(|model_name| {
                Box::new(ChatClient {
                    inner: self.inner.clone(),
                    model_name: model_name.clone(),
                }) as Box<dyn ChatModel>
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub api_base_url: Option<String>,

    /// Drops models that clearly aren't Chat Completions models (embeddings, TTS, image
    /// generation, ...), based on OpenAI's naming scheme. The models endpoint doesn't say what
    /// a model can do. Turn this off for OpenAI-compatible servers, whose model ids follow
    /// no such scheme.
    pub filter_non_chat_models: bool,

    /// If non-empty, only models matching one of these patterns are offered.
    ///
    /// Patterns are exact ids or ids with a single leading or trailing `*`
    /// (e.g., `gpt-4o*`).
    pub allow_models: Vec<String>,

    /// Models matching any of these patterns are never offered, even if allowed.
    pub deny_models: Vec<String>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            api_base_url: Some(DEFAULT_BASE_URL.to_string()),
            filter_non_chat_models: true,
            allow_models: vec![],
            deny_models: vec![],
        }
    }
}

impl ClientConfig {
    /// Applies the chat heuristic and the allow/deny lists, preserving the given order.
    fn select_models(&self, mut ids: Vec<String>) -> Vec<String> {
        ids.retain(|id| {
            (!self.filter_non_chat_models || looks_like_chat_model(id))
                && (self.allow_models.is_empty()
                    || self.allow_models.iter().any(|p| model_matches(p, id)))
                && !self.deny_models.iter().any(|p| model_matches(p, id))
        });
        ids
    }
}

/// Substrings of OpenAI model ids that are served by other endpoints than Chat Completions.
const NON_CHAT_MARKERS: &[&str] = &[
    "embedding",
    "instruct",
    "audio",
    "realtime",
    "transcribe",
    "tts",
    "whisper",
    "image",
    "moderation",
    "search",
    "codex",
    "deep-research",
    "dall-e",
];

/// Guesses from the id whether a model supports Chat Completions: `gpt-*`, `chatgpt-*` and
/// reasoning models (`o1`, `o3-mini`, ...), minus known non-chat variants.
fn looks_like_chat_model(id: &str) -> bool {
    let is_chat_family = id.starts_with("gpt-")
        || id.starts_with("chatgpt-")
        || id
            .strip_prefix('o')
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    is_chat_family && !NON_CHAT_MARKERS.iter().any(|m| id.contains(m))
}

/// Matches a model id against a pattern: either an exact id, or an id with a single leading
/// or trailing `*` wildcard (e.g., `gpt-4o*` or `*-mini`).
fn model_matches(pattern: &str, id: &str) -> bool {
    if let Some(suffix) = pattern.strip_prefix('*') {
        id.ends_with(suffix)
    } else if let Some(prefix) = pattern.strip_suffix('*') {
        id.starts_with(prefix)
    } else {
        pattern == id
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path},
    };

    use super::*;

    fn ids(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn inner_with(server: &MockServer, config: ClientConfig) -> Arc<ClientInner> {
        Arc::new(ClientInner {
            api_key: ApiKey::new("test-key".into(), "openai".into(), "proj".into()),
            config: Arc::new(ClientConfig {
                api_base_url: Some(format!("{}/v1/", server.uri())),
                ..config
            }),
            http_client: Arc::new(reqwest::Client::new()),
        })
    }

    fn model(id: &str, created: i64) -> serde_json::Value {
        json!({"id": id, "object": "model", "created": created, "owned_by": "system"})
    }

    #[test]
    fn patterns() {
        assert!(model_matches("gpt-4o", "gpt-4o"));
        assert!(!model_matches("gpt-4", "gpt-4o"));
        assert!(model_matches("gpt-4o*", "gpt-4o-mini"));
        assert!(model_matches("*-mini", "gpt-4o-mini"));
        assert!(!model_matches("*-mini", "gpt-4o"));
    }

    #[test]
    fn heuristic_keeps_chat_models_and_drops_others() {
        for id in [
            "gpt-4o",
            "gpt-4.1-mini",
            "chatgpt-4o-latest",
            "o1",
            "o3-mini",
            "o4-mini",
        ] {
            assert!(looks_like_chat_model(id), "{id} should be kept");
        }
        for id in [
            "text-embedding-3-small",
            "gpt-3.5-turbo-instruct",
            "gpt-4o-audio-preview",
            "gpt-4o-realtime-preview",
            "gpt-4o-mini-tts",
            "gpt-4o-transcribe",
            "gpt-4o-search-preview",
            "gpt-image-1",
            "whisper-1",
            "dall-e-3",
            "omni-moderation-latest",
            "davinci-002",
            "ollama-llama3",
        ] {
            assert!(!looks_like_chat_model(id), "{id} should be dropped");
        }
    }

    #[test]
    fn heuristic_can_be_disabled_for_compatible_servers() {
        let all = ids(&["llama3", "mistral-7b"]);
        assert!(
            ClientConfig::default()
                .select_models(all.clone())
                .is_empty()
        );
        let config = ClientConfig {
            filter_non_chat_models: false,
            ..Default::default()
        };
        assert_eq!(config.select_models(all.clone()), all);
    }

    #[test]
    fn deny_list_wins_over_allow_list() {
        let config = ClientConfig {
            allow_models: vec!["gpt-4*".into()],
            deny_models: vec!["*-mini".into()],
            ..Default::default()
        };
        let selected = config.select_models(ids(&["gpt-4o-mini", "gpt-4o", "o3"]));
        assert_eq!(selected, ["gpt-4o"]);
    }

    #[tokio::test]
    async fn initialize_lists_newest_first_filters_and_sends_bearer_token() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list",
                "data": [
                    model("gpt-3.5-turbo", 100),
                    model("text-embedding-3-small", 400),
                    model("gpt-4o", 300),
                    model("o3", 200),
                ],
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut client = Client {
            inner: inner_with(&server, ClientConfig::default()),
            model_list: vec![],
        };
        client.initialize().await.unwrap();

        let names: Vec<_> = client
            .chat_models()
            .iter()
            .map(|m| m.model_name().to_string())
            .collect();
        assert_eq!(names, ["gpt-4o", "o3", "gpt-3.5-turbo"]);
    }

    #[tokio::test]
    async fn listing_failure_leaves_no_models() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": {
                    "message": "Incorrect API key provided",
                    "type": "invalid_request_error",
                    "param": null,
                    "code": "invalid_api_key",
                },
            })))
            .mount(&server)
            .await;

        let mut client = Client {
            inner: inner_with(&server, ClientConfig::default()),
            model_list: vec![],
        };
        client.initialize().await.unwrap();
        assert!(client.chat_models().is_empty());

        let error = client.inner.list_models().await.unwrap_err();
        assert!(error.to_string().contains("Incorrect API key"), "{error}");
    }
}
