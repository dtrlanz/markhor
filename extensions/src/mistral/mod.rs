//! Mistral API client (OCR and Files so far; chat to follow).
//!
//! The client can be used on its own:
//!
//! ```no_run
//! # async fn demo() -> Result<(), markhor_extensions::mistral::Error> {
//! use markhor_core::dependencies::ApiKey;
//! use markhor_extensions::mistral::{Client, DocumentSource, OcrOptions};
//!
//! let client = Client::new(ApiKey::new("<key>".into(), "mistral".into(), "default".into()));
//! let source = DocumentSource::from_path("report.pdf").await?;
//! let output = client.ocr(&source, &OcrOptions::default()).await?;
//! println!("{}", output.markdown());
//! # Ok(())
//! # }
//! ```
//!
//! Integration with Markhor's extension system lives in the `extension` module. It is the only
//! part that depends on Markhor's component traits (beyond [`ApiKey`] and the `Provide` derive,
//! which all provider clients currently share).

use std::sync::Arc;

use markhor_core::dependencies::{ApiKey, BuildFrom, Provide};
use reqwest::RequestBuilder;

// The wire types model fields that the public API doesn't expose (yet).
#[allow(dead_code)]
mod api;
mod chat;
mod error;
mod extension;
mod files;
mod ocr;

pub use chat::ChatClient;
pub use error::Error;
pub use files::{FileVisibility, Files, UploadOptions, UploadedFile};
pub use ocr::{DocumentSource, OcrImage, OcrOptions, OcrOutput, OcrPage};

use api::{DEFAULT_BASE_URL, ListModelsResponse, send};

const DEFAULT_OCR_MODEL: &str = "mistral-ocr-latest";

#[derive(Debug, Clone, Provide)]
pub struct Client {
    // unique per client instance but shared across components
    #[provide(each)]
    inner: Arc<ClientInner>,
    // chat model ids found by `initialize`
    #[provide(default)]
    model_list: Vec<String>,
}

#[derive(Debug, Provide)]
pub struct ClientInner {
    // unique per client instance
    #[provide(each, filter = |k| k.provider_is("mistral"))]
    api_key: ApiKey,
    // shared across client instances
    #[provide(default)]
    config: Arc<ClientConfig>,
    #[provide(default)]
    http_client: Arc<reqwest::Client>,
}

impl Client {
    pub fn new(api_key: ApiKey) -> Self {
        Self::with_config(api_key, ClientConfig::default())
    }

    pub fn with_config(api_key: ApiKey, config: ClientConfig) -> Self {
        Self {
            inner: Arc::new(ClientInner {
                api_key,
                config: Arc::new(config),
                http_client: Arc::new(reqwest::Client::new()),
            }),
            model_list: vec![],
        }
    }

    /// Operations on files stored with Mistral (uploads, signed URLs, deletion).
    pub fn files(&self) -> Files<'_> {
        Files::new(&self.inner)
    }

    /// Ids of the models that support chat completions, as reported by `GET /models`.
    pub(crate) async fn list_chat_models(&self) -> Result<Vec<String>, Error> {
        let response: ListModelsResponse = send(self.inner.get("models")).await?;
        Ok(response
            .data
            .into_iter()
            .filter(|m| m.capabilities.completion_chat)
            .map(|m| m.id)
            .collect())
    }
}

/// Lets callers pass a [`ClientConfig`] to `Session::add_extension`. The session-provided client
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

impl ClientInner {
    fn url(&self, path: &str) -> String {
        let base = self
            .config
            .api_base_url
            .as_deref()
            .unwrap_or(DEFAULT_BASE_URL);
        format!("{}/{}", base.trim_end_matches('/'), path)
    }

    fn get(&self, path: &str) -> RequestBuilder {
        self.authorize(self.http_client.get(self.url(path)))
    }

    fn post(&self, path: &str) -> RequestBuilder {
        self.authorize(self.http_client.post(self.url(path)))
    }

    fn delete(&self, path: &str) -> RequestBuilder {
        self.authorize(self.http_client.delete(self.url(path)))
    }

    fn authorize(&self, request: RequestBuilder) -> RequestBuilder {
        request.bearer_auth(self.api_key.key())
    }
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub api_base_url: Option<String>,

    /// The model used for OCR unless [`OcrOptions::model`] overrides it.
    pub ocr_model: String,

    /// If non-empty, only chat models matching one of these patterns are offered.
    ///
    /// Patterns are exact ids or ids with a single leading or trailing `*` (e.g., `mistral-*`).
    pub allow_models: Vec<String>,

    /// Chat models matching any of these patterns are never offered, even if allowed.
    pub deny_models: Vec<String>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            api_base_url: Some(DEFAULT_BASE_URL.to_string()),
            ocr_model: DEFAULT_OCR_MODEL.to_string(),
            allow_models: vec![],
            deny_models: vec![],
        }
    }
}

impl ClientConfig {
    /// Applies the allow and deny lists, preserving the given order.
    fn select_models(&self, mut ids: Vec<String>) -> Vec<String> {
        ids.retain(|id| {
            (self.allow_models.is_empty() || self.allow_models.iter().any(|p| model_matches(p, id)))
                && !self.deny_models.iter().any(|p| model_matches(p, id))
        });
        ids
    }
}

/// Matches a model id against a pattern: either an exact id, or an id with a single leading
/// or trailing `*` wildcard (e.g., `mistral-*` or `*-latest`).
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
pub(crate) fn test_client(server: &wiremock::MockServer) -> Client {
    Client::with_config(
        ApiKey::new("test-key".into(), "mistral".into(), "proj".into()),
        ClientConfig {
            api_base_url: Some(format!("{}/v1", server.uri())),
            ..Default::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use markhor_core::extension::Extension;
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path},
    };

    use super::*;

    async fn mount_models(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list",
                "data": [
                    {"id": "mistral-large-latest", "capabilities": {"completion_chat": true}},
                    {"id": "mistral-embed", "capabilities": {"completion_chat": false}},
                    {"id": "mistral-small-latest", "capabilities": {"completion_chat": true}},
                    {"id": "mistral-ocr-latest"},
                ],
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    fn chat_model_names(client: &Client) -> Vec<String> {
        client
            .chat_models()
            .iter()
            .map(|m| m.model_name().to_string())
            .collect()
    }

    #[tokio::test]
    async fn chat_models_are_those_with_chat_capability() {
        let server = MockServer::start().await;
        mount_models(&server).await;

        let mut client = test_client(&server);
        client.initialize().await.unwrap();

        assert_eq!(
            chat_model_names(&client),
            ["mistral-large-latest", "mistral-small-latest"]
        );
    }

    #[tokio::test]
    async fn deny_patterns_override_allow_patterns() {
        let server = MockServer::start().await;
        mount_models(&server).await;

        let mut client = Client::with_config(
            ApiKey::new("test-key".into(), "mistral".into(), "proj".into()),
            ClientConfig {
                api_base_url: Some(format!("{}/v1", server.uri())),
                allow_models: vec!["mistral-*".into()],
                deny_models: vec!["*-small-latest".into()],
                ..Default::default()
            },
        );
        client.initialize().await.unwrap();

        assert_eq!(chat_model_names(&client), ["mistral-large-latest"]);
    }

    #[tokio::test]
    async fn listing_failure_leaves_no_chat_models_and_keeps_message() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "object": "error",
                "message": "Unauthorized",
                "type": "invalid_request_error",
            })))
            .mount(&server)
            .await;

        let mut client = test_client(&server);
        client.initialize().await.unwrap();
        assert!(client.chat_models().is_empty());

        let err = client.list_chat_models().await.unwrap_err();
        assert!(err.to_string().contains("Unauthorized"), "{err}");
    }
}
