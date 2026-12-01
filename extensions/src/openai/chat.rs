use std::sync::Arc;

use async_trait::async_trait;
use markhor_core::chat::{
    ChatError, ChatModel, ChatOptions, ChatResponse, FinishReason, Msg, common::ContentPart,
};
use reqwest::StatusCode;
use serde_json::Value;

use crate::openai::{
    ClientInner,
    api::{
        ChatCompletionRequest, ChatCompletionResponse, ErrorKind, ErrorResponse, Message,
        StopReason, UserPart,
    },
};

#[derive(Debug)]
pub struct ChatClient {
    pub(super) inner: Arc<ClientInner>,
    pub(super) model_name: String,
}

#[async_trait]
impl ChatModel for ChatClient {
    fn model_name(&self) -> &str {
        &self.model_name
    }

    async fn generate(
        &self,
        messages: &[Msg],
        options: &ChatOptions,
    ) -> Result<ChatResponse, ChatError> {
        let mut request = build_request(&self.model_name, messages, options)?;

        match self.send(&request).await {
            // Reasoning models only accept the default temperature, and the API offers no
            // way to ask which models those are. Retry without it rather than failing the
            // request.
            Err(ChatError::InvalidRequest(message))
                if request.temperature.is_some() && mentions_temperature(&message) =>
            {
                tracing::warn!(
                    model = %self.model_name,
                    "model rejected `temperature`; retrying without it"
                );
                request.temperature = None;
                self.send(&request).await
            }
            result => result,
        }
    }
}

impl ChatClient {
    async fn send(&self, request: &ChatCompletionRequest) -> Result<ChatResponse, ChatError> {
        let response = self
            .inner
            .post("chat/completions")
            .json(request)
            .send()
            .await
            .map_err(network_error)?;

        let status = response.status();
        let body = response.bytes().await.map_err(network_error)?;
        if !status.is_success() {
            return Err(map_error_response(status, &body, &self.model_name));
        }

        let parsed: ChatCompletionResponse =
            serde_json::from_slice(&body).map_err(|e| ChatError::Parsing(Box::new(e)))?;
        convert_response(parsed)
    }
}

fn mentions_temperature(message: &str) -> bool {
    message.to_ascii_lowercase().contains("temperature")
}

/// Strips the request URL, which is not secret but is noisy, from network errors.
fn network_error(error: reqwest::Error) -> ChatError {
    ChatError::Network(Box::new(error.without_url()))
}

/// Maps Markhor messages to a Chat Completions request.
///
/// - `Platform` and `Developer` messages become `system` messages, in place. The API accepts
///   them anywhere in the conversation.
/// - First-person `Agent` messages become `assistant` messages; everything else that carries
///   content (including other agents' messages) becomes a `user` message.
/// - Blank text is dropped, and messages left without content are skipped.
/// - `Event` messages with string content become `user` messages. Other events and
///   `ControlSignal` messages are not meant for the model and are skipped.
///
/// Unlike some other APIs, this one accepts consecutive messages with the same role.
fn build_request(
    model: &str,
    messages: &[Msg],
    options: &ChatOptions,
) -> Result<ChatCompletionRequest, ChatError> {
    let mut history = Vec::new();

    for msg in messages {
        match msg {
            Msg::Platform(text) | Msg::Developer(text) => {
                if !text.trim().is_empty() {
                    history.push(Message::System {
                        content: text.clone(),
                    });
                }
            }
            Msg::User { content, .. } | Msg::Direct { content, .. } => {
                history.extend(user_message(content)?);
            }
            Msg::Agent {
                sender,
                content,
                tool_calls,
                ..
            } => {
                // TODO(tool support): map `tool_calls` to assistant `tool_calls` and
                // `Msg::ToolResult` to `tool` messages.
                if !tool_calls.is_empty() {
                    return Err(ChatError::NotSupported(
                        "tool calls are not yet supported for OpenAI models".into(),
                    ));
                }
                if sender.is_first_person() {
                    history.extend(assistant_message(content));
                } else {
                    history.extend(user_message(content)?);
                }
            }
            Msg::ToolResult { .. } => {
                return Err(ChatError::NotSupported(
                    "tool results are not yet supported for OpenAI models".into(),
                ));
            }
            Msg::Event {
                content: Value::String(text),
                ..
            } => {
                history.extend(user_message(&[ContentPart::Text(text.clone())])?);
            }
            Msg::Event { .. } | Msg::ControlSignal { .. } => {
                tracing::debug!("skipping message not intended for the model");
            }
        }
    }

    if history.is_empty() {
        return Err(ChatError::InvalidRequest(
            "at least one non-empty message is required".into(),
        ));
    }

    let mut request = ChatCompletionRequest::new(model, history);
    request.max_completion_tokens = options.max_tokens;
    request.temperature = options.temperature;
    Ok(request)
}

fn is_blank(part: &ContentPart) -> bool {
    matches!(part, ContentPart::Text(text) if text.trim().is_empty())
}

fn user_message(content: &[ContentPart]) -> Result<Option<Message>, ChatError> {
    let parts = content
        .iter()
        .filter(|part| !is_blank(part))
        .cloned()
        .map(UserPart::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| ChatError::InvalidRequest(e.to_string()))?;
    Ok((!parts.is_empty()).then(|| Message::User {
        content: parts.into(),
    }))
}

/// Assistant content is plain text. Separate text parts are joined with a blank line.
fn assistant_message(content: &[ContentPart]) -> Option<Message> {
    let mut texts = Vec::new();
    for part in content {
        match part {
            ContentPart::Text(text) if !text.trim().is_empty() => texts.push(text.as_str()),
            ContentPart::Text(_) => {}
            ContentPart::Image { .. } => {
                tracing::warn!("dropping image in assistant message; the API doesn't accept it");
            }
        }
    }
    (!texts.is_empty()).then(|| Message::Assistant {
        content: texts.join("\n\n"),
    })
}

fn convert_response(response: ChatCompletionResponse) -> Result<ChatResponse, ChatError> {
    let ChatCompletionResponse {
        model,
        choices,
        usage,
        ..
    } = response;

    let choice = choices
        .into_iter()
        .next()
        .ok_or_else(|| ChatError::Parsing("the response contained no choices".into()))?;
    let finish_reason = choice.finish_reason;

    let content: Vec<_> = choice
        .message
        .content
        .filter(|text| !text.is_empty())
        .map(ContentPart::Text)
        .into_iter()
        .collect();

    if content.is_empty() {
        if let Some(refusal) = choice.message.refusal {
            return Err(ChatError::ContentModerated(refusal));
        }
        if finish_reason == Some(StopReason::ContentFilter) {
            return Err(ChatError::ContentModerated(
                "the response was blocked by a content filter".into(),
            ));
        }
    }

    Ok(ChatResponse {
        content,
        tool_calls: Vec::new(),
        usage: usage.map(Into::into),
        finish_reason: finish_reason.map(FinishReason::from),
        model_id: model,
    })
}

fn map_error_response(status: StatusCode, body: &[u8], model: &str) -> ChatError {
    let parsed = serde_json::from_slice::<ErrorResponse>(body);
    let (kind, mut message) = match &parsed {
        Ok(response) => (
            ErrorKind::classify(status, Some(&response.error)),
            response.error.message.clone(),
        ),
        Err(_) => (
            ErrorKind::classify(status, None),
            String::from_utf8_lossy(body).into_owned(),
        ),
    };

    // Servers don't always name the offending parameter in the message.
    if let Ok(ErrorResponse { error }) = &parsed
        && let Some(param) = &error.param
        && !message.contains(param.as_str())
    {
        message.push_str(&format!(" (parameter: {param})"));
    }

    match kind {
        ErrorKind::Authentication | ErrorKind::Permission => ChatError::Authentication(message),
        ErrorKind::ModelNotFound => ChatError::ModelNotFound(format!("{model}: {message}")),
        ErrorKind::RateLimit => ChatError::RateLimited,
        ErrorKind::InvalidRequest => ChatError::InvalidRequest(message),
        ErrorKind::ContentFilter => ChatError::ContentModerated(message),
        // Retrying won't help for exhausted quota, so it isn't reported as a rate limit.
        ErrorKind::QuotaExceeded | ErrorKind::Other => ChatError::Api {
            status: Some(status.as_u16()),
            message,
            source: parsed.err().map(|e| Box::new(e) as _),
        },
    }
}

#[cfg(test)]
mod tests {
    use markhor_core::{
        chat::{MemberId, common::ToolCallRequest},
        dependencies::ApiKey,
        extension::ModelId,
    };
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_json, body_partial_json, header, method, path},
    };

    use super::*;
    use crate::openai::ClientConfig;

    fn user(text: &str) -> Msg {
        Msg::User {
            sender: MemberId::new("alice", true),
            timestamp: None,
            content: vec![ContentPart::Text(text.into())],
        }
    }

    fn agent(text: &str, tool_calls: Vec<ToolCallRequest>) -> Msg {
        Msg::Agent {
            sender: MemberId::new("gpt", false),
            timestamp: None,
            content: vec![ContentPart::Text(text.into())],
            tool_calls,
            model: ModelId::new("m", "p"),
            reasoning_content: None,
            metadata: json!(null),
        }
    }

    fn event(content: Value) -> Msg {
        Msg::Event {
            recipients: Default::default(),
            timestamp: None,
            source: "test".into(),
            content,
        }
    }

    fn build(messages: &[Msg], options: &ChatOptions) -> Result<Value, ChatError> {
        build_request("gpt-test", messages, options).map(|r| serde_json::to_value(r).unwrap())
    }

    fn client_for(server: &MockServer) -> ChatClient {
        ChatClient {
            inner: Arc::new(ClientInner {
                api_key: ApiKey::new("test-key".into(), "openai".into(), "proj".into()),
                config: Arc::new(ClientConfig {
                    api_base_url: Some(format!("{}/v1/", server.uri())),
                    ..Default::default()
                }),
                http_client: Arc::new(reqwest::Client::new()),
            }),
            model_name: "gpt-test".into(),
        }
    }

    mod request {
        use super::*;

        #[test]
        fn system_messages_stay_in_place_and_options_are_passed() {
            let request = build(
                &[
                    Msg::Platform("be nice".into()),
                    Msg::Developer("be brief".into()),
                    user("hi"),
                ],
                &ChatOptions {
                    temperature: Some(0.5),
                    max_tokens: Some(10),
                },
            )
            .unwrap();
            assert_eq!(
                request,
                json!({
                    "model": "gpt-test",
                    "max_completion_tokens": 10,
                    "temperature": 0.5,
                    "messages": [
                        {"role": "system", "content": "be nice"},
                        {"role": "system", "content": "be brief"},
                        {"role": "user", "content": "hi"},
                    ],
                })
            );
        }

        #[test]
        fn unset_options_are_omitted() {
            let request = build(&[user("hi")], &ChatOptions::default()).unwrap();
            assert!(request.get("max_completion_tokens").is_none());
            assert!(request.get("temperature").is_none());
        }

        #[test]
        fn string_events_are_user_messages_and_other_events_are_skipped() {
            let request = build(
                &[
                    user("a"),
                    event(json!("b")),
                    event(json!({"not": "text"})),
                    Msg::ControlSignal {
                        recipients: Default::default(),
                        compaction_start: 0,
                        content: "x".into(),
                    },
                ],
                &ChatOptions::default(),
            )
            .unwrap();
            assert_eq!(
                request["messages"],
                json!([
                    {"role": "user", "content": "a"},
                    {"role": "user", "content": "b"},
                ])
            );
        }

        #[test]
        fn blank_text_is_dropped_and_empty_messages_are_skipped() {
            let request = build(
                &[
                    Msg::Developer("  ".into()),
                    user("  "),
                    event(json!(null)),
                    user("a"),
                    // Not first-person, so it speaks as a user too.
                    agent("b", vec![]),
                ],
                &ChatOptions::default(),
            )
            .unwrap();
            assert_eq!(
                request["messages"],
                json!([
                    {"role": "user", "content": "a"},
                    {"role": "user", "content": "b"},
                ])
            );
        }

        // `MemberId`s can't be flagged as first-person outside of `markhor_core` yet,
        // so the assistant path is exercised through the helper directly.
        #[test]
        fn assistant_messages_join_text_and_drop_images() {
            let message = assistant_message(&[
                ContentPart::Text("a".into()),
                ContentPart::Text(" ".into()),
                ContentPart::Image {
                    mime_type: "image/png".into(),
                    data: vec![1],
                },
                ContentPart::Text("b".into()),
            ]);
            assert_eq!(
                message,
                Some(Message::Assistant {
                    content: "a\n\nb".into()
                })
            );
            assert_eq!(assistant_message(&[ContentPart::Text("".into())]), None);
        }

        #[test]
        fn images_are_sent_as_data_urls() {
            let request = build(
                &[Msg::User {
                    sender: MemberId::new("alice", true),
                    timestamp: None,
                    content: vec![
                        ContentPart::Text("what is this?".into()),
                        ContentPart::Image {
                            mime_type: "image/png".into(),
                            data: vec![0, 1, 2],
                        },
                    ],
                }],
                &ChatOptions::default(),
            )
            .unwrap();
            assert_eq!(
                request["messages"],
                json!([{"role": "user", "content": [
                    {"type": "text", "text": "what is this?"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAEC"}},
                ]}])
            );
        }

        #[test]
        fn unsupported_image_type_is_an_invalid_request() {
            let result = build(
                &[Msg::User {
                    sender: MemberId::new("alice", true),
                    timestamp: None,
                    content: vec![ContentPart::Image {
                        mime_type: "image/tiff".into(),
                        data: vec![1],
                    }],
                }],
                &ChatOptions::default(),
            );
            assert!(
                matches!(result, Err(ChatError::InvalidRequest(m)) if m.contains("image/tiff"))
            );
        }

        #[test]
        fn tools_are_not_supported_yet() {
            let call = ToolCallRequest {
                id: "1".into(),
                name: "f".into(),
                arguments: json!({}),
            };
            let result = build(
                &[user("hi"), agent("", vec![call])],
                &ChatOptions::default(),
            );
            assert!(matches!(result, Err(ChatError::NotSupported(_))));

            let result = build(
                &[
                    user("hi"),
                    Msg::ToolResult {
                        recipients: Default::default(),
                        timestamp: None,
                        tool_call_id: "1".into(),
                        content: vec![],
                    },
                ],
                &ChatOptions::default(),
            );
            assert!(matches!(result, Err(ChatError::NotSupported(_))));
        }

        #[test]
        fn empty_conversation_is_rejected() {
            let result = build(&[user(" "), event(json!(1))], &ChatOptions::default());
            assert!(matches!(result, Err(ChatError::InvalidRequest(_))));
        }
    }

    mod response {
        use super::*;

        fn convert(body: Value) -> Result<ChatResponse, ChatError> {
            convert_response(serde_json::from_value(body).unwrap())
        }

        #[test]
        fn text_usage_and_finish_reason_are_mapped() {
            let response = convert(json!({
                "model": "gpt-4o-2024-08-06",
                "choices": [{
                    "message": {"role": "assistant", "content": "Paris"},
                    "finish_reason": "length",
                }],
                "usage": {"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15},
            }))
            .unwrap();
            assert_eq!(response.content, [ContentPart::Text("Paris".into())]);
            assert!(response.tool_calls.is_empty());
            assert_eq!(response.finish_reason, Some(FinishReason::Length));
            assert_eq!(response.model_id.as_deref(), Some("gpt-4o-2024-08-06"));
            let usage = response.usage.unwrap();
            assert_eq!(
                (
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    usage.total_tokens
                ),
                (Some(12), Some(3), Some(15))
            );
        }

        #[test]
        fn refusal_is_content_moderation() {
            let result = convert(json!({"choices": [{
                "message": {"content": null, "refusal": "I can't help with that."},
                "finish_reason": "stop",
            }]}));
            assert!(
                matches!(result, Err(ChatError::ContentModerated(m)) if m == "I can't help with that.")
            );
        }

        #[test]
        fn empty_content_filtered_is_content_moderation_but_partial_content_is_kept() {
            let blocked = convert(json!({"choices": [{
                "message": {"content": ""}, "finish_reason": "content_filter",
            }]}));
            assert!(matches!(blocked, Err(ChatError::ContentModerated(_))));

            let partial = convert(json!({"choices": [{
                "message": {"content": "Once upon"}, "finish_reason": "content_filter",
            }]}))
            .unwrap();
            assert_eq!(partial.content, [ContentPart::Text("Once upon".into())]);
            assert_eq!(partial.finish_reason, Some(FinishReason::ContentFilter));
        }

        #[test]
        fn truncated_reasoning_response_is_empty_but_not_an_error() {
            let response = convert(json!({"choices": [{
                "message": {"content": ""}, "finish_reason": "length",
            }]}))
            .unwrap();
            assert!(response.content.is_empty());
            assert_eq!(response.finish_reason, Some(FinishReason::Length));
        }

        #[test]
        fn no_choices_is_a_parsing_error() {
            let result = convert(json!({"choices": []}));
            assert!(matches!(result, Err(ChatError::Parsing(_))));
        }
    }

    mod errors {
        use super::*;

        fn map(status: u16, body: Value) -> ChatError {
            map_error_response(
                StatusCode::from_u16(status).unwrap(),
                body.to_string().as_bytes(),
                "gpt-test",
            )
        }

        fn error_body(message: &str, code: Option<&str>, param: Option<&str>) -> Value {
            json!({"error": {
                "message": message, "type": "t", "param": param, "code": code,
            }})
        }

        #[test]
        fn auth_rate_limit_and_model_errors() {
            let body = error_body("Incorrect API key", Some("invalid_api_key"), None);
            assert!(
                matches!(map(401, body), ChatError::Authentication(m) if m.contains("Incorrect"))
            );

            let body = error_body("Slow down", Some("rate_limit_exceeded"), None);
            assert!(matches!(map(429, body), ChatError::RateLimited));

            let body = error_body("No such model", Some("model_not_found"), None);
            assert!(
                matches!(map(404, body), ChatError::ModelNotFound(m) if m.starts_with("gpt-test:"))
            );
        }

        #[test]
        fn exhausted_quota_is_not_reported_as_a_rate_limit() {
            let body = error_body(
                "You exceeded your current quota",
                Some("insufficient_quota"),
                None,
            );
            assert!(matches!(
                map(429, body),
                ChatError::Api { status: Some(429), message, .. } if message.contains("quota")
            ));
        }

        #[test]
        fn policy_violations_are_content_moderation() {
            let body = error_body(
                "Your request was rejected",
                Some("content_policy_violation"),
                None,
            );
            assert!(matches!(map(400, body), ChatError::ContentModerated(_)));
        }

        #[test]
        fn offending_parameter_is_named_in_invalid_requests() {
            let body = error_body(
                "Unsupported value for this model.",
                Some("unsupported_value"),
                Some("temperature"),
            );
            assert!(matches!(
                map(400, body),
                ChatError::InvalidRequest(m) if m.ends_with("(parameter: temperature)")
            ));

            let body = error_body("'temperature' is not supported.", None, Some("temperature"));
            assert!(matches!(
                map(400, body),
                ChatError::InvalidRequest(m) if !m.contains("parameter:")
            ));
        }

        #[test]
        fn non_json_bodies_fall_back_to_the_status() {
            let error =
                map_error_response(StatusCode::BAD_GATEWAY, b"<html>bad gateway</html>", "m");
            assert!(matches!(
                error,
                ChatError::Api { status: Some(502), message, source: Some(_) }
                    if message.contains("bad gateway")
            ));
        }
    }

    fn completion(text: &str) -> Value {
        json!({
            "id": "chatcmpl-1",
            "model": "gpt-test-2025",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 1, "total_tokens": 6},
        })
    }

    #[tokio::test]
    async fn generate_posts_to_chat_completions_with_bearer_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer test-key"))
            .and(body_json(json!({
                "model": "gpt-test",
                "max_completion_tokens": 32,
                "messages": [{"role": "user", "content": "hi"}],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(completion("hello")))
            .expect(1)
            .mount(&server)
            .await;

        let response = client_for(&server)
            .generate(
                &[user("hi")],
                &ChatOptions {
                    max_tokens: Some(32),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(response.content, [ContentPart::Text("hello".into())]);
        assert_eq!(response.model_id.as_deref(), Some("gpt-test-2025"));
        assert_eq!(response.finish_reason, Some(FinishReason::Stop));
    }

    #[tokio::test]
    async fn temperature_is_dropped_and_retried_once_when_rejected() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"temperature": 0.5})))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": {
                "message": "Unsupported value: 'temperature' does not support 0.5 with this model. Only the default (1) value is supported.",
                "type": "invalid_request_error",
                "param": "temperature",
                "code": "unsupported_value",
            }})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_json(json!({
                "model": "gpt-test",
                "messages": [{"role": "user", "content": "hi"}],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(completion("ok")))
            .expect(1)
            .mount(&server)
            .await;

        let response = client_for(&server)
            .generate(
                &[user("hi")],
                &ChatOptions {
                    temperature: Some(0.5),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(response.content, [ContentPart::Text("ok".into())]);
    }

    #[tokio::test]
    async fn other_invalid_requests_are_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": {
                "message": "max_completion_tokens is too large",
                "type": "invalid_request_error",
                "param": "max_completion_tokens",
                "code": null,
            }})))
            .expect(1)
            .mount(&server)
            .await;

        let error = client_for(&server)
            .generate(
                &[user("hi")],
                &ChatOptions {
                    temperature: Some(0.5),
                    max_tokens: Some(u32::MAX),
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ChatError::InvalidRequest(m) if m.contains("too large")));
    }
}
