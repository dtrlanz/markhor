//! Chat completions via Mistral's native `/v1/chat/completions` endpoint.

use std::sync::Arc;

use async_trait::async_trait;
use markhor_core::chat::{
    ChatError, ChatModel, ChatOptions, ChatResponse, FinishReason, Msg, common::ContentPart,
};
use reqwest::StatusCode;
use serde_json::Value;

use crate::mistral::{
    ClientInner, Error,
    api::{
        ChatCompletionRequest, ChatCompletionResponse, ErrorResponse, Message, StopReason, UserPart,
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
        let request = build_request(&self.model_name, messages, options)?;
        self.send(&request).await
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

/// Strips the request URL, which is not secret but is noisy, from network errors.
fn network_error(error: reqwest::Error) -> ChatError {
    ChatError::Network(Box::new(error.without_url()))
}

/// Maps Markhor messages to a Chat Completions request.
///
/// - `Platform` and `Developer` messages become `system` messages, in place.
/// - First-person `Agent` messages become `assistant` messages; everything else that carries
///   content (including other agents' messages) becomes a `user` message.
/// - Blank text is dropped, and messages left without content are skipped.
/// - `Event` messages with string content become `user` messages. Other events and
///   `ControlSignal` messages are not meant for the model and are skipped.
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
                        "tool calls are not yet supported for Mistral models".into(),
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
                    "tool results are not yet supported for Mistral models".into(),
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

    Ok(ChatCompletionRequest {
        model: model.to_string(),
        messages: history,
        max_tokens: options.max_tokens,
        temperature: options.temperature,
    })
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
    } = response;

    let choice = choices
        .into_iter()
        .next()
        .ok_or_else(|| ChatError::Parsing("the response contained no choices".into()))?;
    let finish_reason = choice.finish_reason;
    let text = choice.message.text().filter(|text| !text.is_empty());

    if text.is_none() && finish_reason == Some(StopReason::Error) {
        return Err(ChatError::Api {
            status: None,
            message: "the model stopped with an error and produced no reply".into(),
            source: None,
        });
    }

    Ok(ChatResponse {
        content: text.map(ContentPart::Text).into_iter().collect(),
        tool_calls: Vec::new(),
        usage: usage.map(Into::into),
        finish_reason: finish_reason.map(FinishReason::from),
        model_id: model,
    })
}

/// Maps a failed response to a [`ChatError`]. Mistral's error `type` and `code` are not relied
/// on yet, so the HTTP status decides the category.
fn map_error_response(status: StatusCode, body: &[u8], model: &str) -> ChatError {
    let Error::Api { message, .. } = ErrorResponse::into_error(status, body) else {
        unreachable!("ErrorResponse::into_error always returns Error::Api");
    };

    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ChatError::Authentication(message),
        StatusCode::NOT_FOUND => ChatError::ModelNotFound(format!("{model}: {message}")),
        StatusCode::TOO_MANY_REQUESTS => ChatError::RateLimited,
        StatusCode::BAD_REQUEST
        | StatusCode::UNPROCESSABLE_ENTITY
        | StatusCode::PAYLOAD_TOO_LARGE => ChatError::InvalidRequest(message),
        _ => ChatError::Api {
            status: Some(status.as_u16()),
            message,
            source: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use markhor_core::{chat::MemberId, extension::ModelId};
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_partial_json, header, method, path},
    };

    use super::*;
    use crate::mistral::test_client;

    fn user(text: &str) -> Msg {
        Msg::User {
            sender: MemberId::new("alice", true),
            timestamp: None,
            content: vec![ContentPart::Text(text.into())],
        }
    }

    fn other_agent(text: &str) -> Msg {
        Msg::Agent {
            sender: MemberId::new("mistral-bot", false),
            timestamp: None,
            content: vec![ContentPart::Text(text.into())],
            tool_calls: vec![],
            model: ModelId::new("m", "p"),
            reasoning_content: None,
            metadata: json!(null),
        }
    }

    fn build(messages: &[Msg], options: &ChatOptions) -> Result<Value, ChatError> {
        build_request("mistral-test", messages, options).map(|r| serde_json::to_value(r).unwrap())
    }

    #[test]
    fn roles_and_options_are_sent() {
        let request = build(
            &[
                Msg::Platform("be nice".into()),
                Msg::Developer("be brief".into()),
                user("hi"),
                other_agent("hello"),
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
                "model": "mistral-test",
                "max_tokens": 10,
                "temperature": 0.5,
                "messages": [
                    {"role": "system", "content": "be nice"},
                    {"role": "system", "content": "be brief"},
                    {"role": "user", "content": "hi"},
                    {"role": "user", "content": "hello"},
                ],
            })
        );
    }

    #[test]
    fn unset_options_and_blank_messages_are_omitted() {
        let request = build(
            &[Msg::Platform("   ".into()), user("hi")],
            &ChatOptions::default(),
        )
        .unwrap();
        assert_eq!(
            request,
            json!({
                "model": "mistral-test",
                "messages": [{"role": "user", "content": "hi"}],
            })
        );
    }

    #[test]
    fn string_events_are_user_messages_and_other_events_are_skipped() {
        let request = build(
            &[
                user("hi"),
                Msg::Event {
                    recipients: Default::default(),
                    timestamp: None,
                    source: "test".into(),
                    content: json!({"not": "text"}),
                },
                Msg::Event {
                    recipients: Default::default(),
                    timestamp: None,
                    source: "test".into(),
                    content: json!("tick"),
                },
            ],
            &ChatOptions::default(),
        )
        .unwrap();
        assert_eq!(
            request["messages"],
            json!([
                {"role": "user", "content": "hi"},
                {"role": "user", "content": "tick"},
            ])
        );
    }

    #[test]
    fn conversation_without_content_is_rejected() {
        let err = build(&[Msg::Platform("".into())], &ChatOptions::default()).unwrap_err();
        assert!(matches!(err, ChatError::InvalidRequest(_)), "{err}");
    }

    #[test]
    fn first_person_text_becomes_assistant_message() {
        let message = assistant_message(&[
            ContentPart::Text("one".into()),
            ContentPart::Text("  ".into()),
            ContentPart::Text("two".into()),
        ]);
        assert_eq!(
            serde_json::to_value(message).unwrap(),
            json!({"role": "assistant", "content": "one\n\ntwo"})
        );
    }

    #[tokio::test]
    async fn generate_sends_request_and_converts_chunked_reply() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer test-key"))
            .and(body_partial_json(json!({
                "model": "mistral-test",
                "messages": [{"role": "user", "content": "hi"}],
                "max_tokens": 20,
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "abc",
                "model": "mistral-test-2025",
                "choices": [{
                    "index": 0,
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": [
                        {"type": "thinking", "thinking": [{"type": "text", "text": "hmm"}]},
                        {"type": "text", "text": "Hello!"},
                    ]},
                }],
                "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6},
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = ChatClient {
            inner: test_client(&server).inner,
            model_name: "mistral-test".into(),
        };
        let response = client
            .generate(
                &[user("hi")],
                &ChatOptions {
                    max_tokens: Some(20),
                    temperature: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(response.content, vec![ContentPart::Text("Hello!".into())]);
        assert_eq!(response.finish_reason, Some(FinishReason::Stop));
        assert_eq!(response.model_id.as_deref(), Some("mistral-test-2025"));
        assert_eq!(response.usage.unwrap().total_tokens, Some(6));
    }

    #[tokio::test]
    async fn empty_reply_after_error_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"index": 0, "finish_reason": "error",
                             "message": {"role": "assistant", "content": null}}],
            })))
            .mount(&server)
            .await;

        let client = ChatClient {
            inner: test_client(&server).inner,
            model_name: "mistral-test".into(),
        };
        let err = client
            .generate(&[user("hi")], &ChatOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(err, ChatError::Api { status: None, .. }), "{err}");
    }

    #[test]
    fn error_statuses_map_to_chat_errors() {
        let body = br#"{"object":"error","message":"nope","type":"invalid_request_error"}"#;
        let cases = [
            (401, "Authentication"),
            (404, "ModelNotFound"),
            (429, "RateLimited"),
            (422, "InvalidRequest"),
            (503, "Api"),
        ];
        for (code, expected) in cases {
            let err = map_error_response(StatusCode::from_u16(code).unwrap(), body, "m");
            let variant = match err {
                ChatError::Authentication(_) => "Authentication",
                ChatError::ModelNotFound(_) => "ModelNotFound",
                ChatError::RateLimited => "RateLimited",
                ChatError::InvalidRequest(_) => "InvalidRequest",
                ChatError::Api { .. } => "Api",
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!(variant, expected, "status {code}");
        }
    }

    #[test]
    fn error_message_is_kept() {
        let err = map_error_response(
            StatusCode::UNAUTHORIZED,
            br#"{"object":"error","message":"Unauthorized"}"#,
            "m",
        );
        assert!(err.to_string().contains("Unauthorized"), "{err}");
    }
}
