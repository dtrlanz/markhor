use base64::{Engine as _, engine::general_purpose::STANDARD};
use markhor_core::chat::{FinishReason, UsageInfo, common::ContentPart};
use serde::{Deserialize, Serialize};

/// Body of a `POST /v1/chat/completions` request (non-streaming).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ChatCompletionRequest {
    pub model: String,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
}

/// A message in a request. Tagged by `"role"`.
///
/// Tool calls and tool messages are not modelled yet.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub(crate) enum Message {
    System { content: String },
    User { content: UserContent },
    Assistant { content: String },
}

/// User content. The API accepts a plain string or an array of chunks.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum UserContent {
    Text(String),
    Parts(Vec<UserPart>),
}

impl From<Vec<UserPart>> for UserContent {
    /// A lone text chunk is sent as a plain string.
    fn from(mut parts: Vec<UserPart>) -> Self {
        match parts.as_mut_slice() {
            [UserPart::Text { text }] => UserContent::Text(std::mem::take(text)),
            _ => UserContent::Parts(parts),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum UserPart {
    Text {
        text: String,
    },
    /// Mistral takes the URL as a plain string, not an object.
    ImageUrl {
        image_url: String,
    },
}

/// An image whose media type the API doesn't accept.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unsupported image type `{0}` (Mistral accepts PNG, JPEG, WebP and GIF)")]
pub(crate) struct UnsupportedImageType(pub String);

impl TryFrom<ContentPart> for UserPart {
    type Error = UnsupportedImageType;

    /// Images are sent inline as base64 data URLs.
    fn try_from(part: ContentPart) -> Result<Self, Self::Error> {
        match part {
            ContentPart::Text(text) => Ok(UserPart::Text { text }),
            ContentPart::Image { mime_type, data } => {
                let media_type = ["image/png", "image/jpeg", "image/webp", "image/gif"]
                    .into_iter()
                    .find(|supported| supported.eq_ignore_ascii_case(&mime_type))
                    .ok_or(UnsupportedImageType(mime_type))?;
                Ok(UserPart::ImageUrl {
                    image_url: format!("data:{media_type};base64,{}", STANDARD.encode(data)),
                })
            }
        }
    }
}

/// Body of a successful `POST /v1/chat/completions` response.
///
/// Only the fields Markhor reads are modelled. `model` and `usage` are optional because they
/// are not needed to produce a reply.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct ChatCompletionResponse {
    #[serde(default)]
    pub model: Option<String>,
    /// One entry per requested completion; Markhor always requests one.
    pub choices: Vec<Choice>,
    #[serde(default)]
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct Choice {
    pub message: ResponseMessage,
    #[serde(default)]
    pub finish_reason: Option<StopReason>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct ResponseMessage {
    /// `null` when the model produced no reply content.
    #[serde(default)]
    pub content: Option<ResponseContent>,
}

impl ResponseMessage {
    /// The reply text: string content as is, or the text chunks concatenated in order. Other
    /// chunks (thinking, references, ...) are skipped. `None` if there is no text at all.
    pub(crate) fn text(&self) -> Option<String> {
        match self.content.as_ref()? {
            ResponseContent::Text(text) => Some(text.clone()),
            ResponseContent::Chunks(chunks) => {
                let texts: Vec<&str> = chunks
                    .iter()
                    .filter(|chunk| chunk.kind == "text")
                    .filter_map(|chunk| chunk.text.as_deref())
                    .collect();
                (!texts.is_empty()).then(|| texts.concat())
            }
        }
    }
}

/// Response content is either a string or a list of typed chunks.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub(crate) enum ResponseContent {
    Text(String),
    Chunks(Vec<ContentChunk>),
}

/// One chunk of a response. Only `type` and `text` are read, so chunks of other types (which
/// have no `text`) deserialize without error.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct ContentChunk {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StopReason {
    Stop,
    Length,
    /// The context window was exhausted.
    ModelLength,
    Error,
    ToolCalls,
    #[serde(untagged)]
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub(crate) struct Usage {
    #[serde(default)]
    pub prompt_tokens: Option<u32>,
    #[serde(default)]
    pub completion_tokens: Option<u32>,
    #[serde(default)]
    pub total_tokens: Option<u32>,
}

impl From<StopReason> for FinishReason {
    fn from(reason: StopReason) -> Self {
        match reason {
            StopReason::Stop => FinishReason::Stop,
            StopReason::Length | StopReason::ModelLength => FinishReason::Length,
            StopReason::ToolCalls => FinishReason::ToolCalls,
            StopReason::Error => FinishReason::Other("error".into()),
            StopReason::Unknown(other) => FinishReason::Other(other),
        }
    }
}

impl From<Usage> for UsageInfo {
    /// Fills in the total if the server only reports prompt and completion tokens.
    fn from(usage: Usage) -> Self {
        let total_tokens = usage.total_tokens.or_else(|| {
            Some(
                usage
                    .prompt_tokens?
                    .saturating_add(usage.completion_tokens?),
            )
        });
        UsageInfo {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn text(s: &str) -> UserPart {
        UserPart::Text { text: s.into() }
    }

    #[test]
    fn request_serializes_roles_parts_and_skips_unset_options() {
        let image = UserPart::try_from(ContentPart::Image {
            mime_type: "image/PNG".into(),
            data: vec![0, 1, 2],
        })
        .unwrap();
        let request = ChatCompletionRequest {
            model: "mistral-small-latest".into(),
            messages: vec![
                Message::System {
                    content: "be kind".into(),
                },
                Message::User {
                    content: vec![text("what is this?"), image].into(),
                },
                Message::Assistant {
                    content: "a picture".into(),
                },
                Message::User {
                    content: vec![text("thanks")].into(),
                },
            ],
            max_tokens: None,
            temperature: Some(0.5),
        };
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({
                "model": "mistral-small-latest",
                "messages": [
                    {"role": "system", "content": "be kind"},
                    {"role": "user", "content": [
                        {"type": "text", "text": "what is this?"},
                        {"type": "image_url", "image_url": "data:image/png;base64,AAEC"},
                    ]},
                    {"role": "assistant", "content": "a picture"},
                    {"role": "user", "content": "thanks"},
                ],
                "temperature": 0.5,
            })
        );
    }

    #[test]
    fn unsupported_image_types_are_rejected() {
        let err = UserPart::try_from(ContentPart::Image {
            mime_type: "image/tiff".into(),
            data: vec![1],
        })
        .unwrap_err();
        assert_eq!(err, UnsupportedImageType("image/tiff".into()));
    }

    #[test]
    fn string_and_chunked_content_both_yield_text() {
        let plain: ChatCompletionResponse = serde_json::from_value(json!({
            "choices": [{"message": {"role": "assistant", "content": "Paris"}, "finish_reason": "stop"}]
        }))
        .unwrap();
        assert_eq!(plain.choices[0].message.text().as_deref(), Some("Paris"));

        // Thinking and reference chunks are skipped; the text chunks are joined in order.
        let chunked: ChatCompletionResponse = serde_json::from_value(json!({
            "choices": [{"message": {"role": "assistant", "content": [
                {"type": "thinking", "thinking": [{"type": "text", "text": "hmm"}]},
                {"type": "text", "text": "Paris"},
                {"type": "reference", "reference_ids": [1]},
                {"type": "text", "text": " is the capital."},
            ]}, "finish_reason": "stop"}]
        }))
        .unwrap();
        assert_eq!(
            chunked.choices[0].message.text().as_deref(),
            Some("Paris is the capital.")
        );
    }

    #[test]
    fn null_or_textless_content_has_no_text() {
        let response: ChatCompletionResponse = serde_json::from_value(json!({
            "choices": [
                {"message": {"role": "assistant", "content": null}},
                {"message": {"role": "assistant", "content": [{"type": "thinking", "thinking": []}]}},
            ]
        }))
        .unwrap();
        assert_eq!(response.choices[0].message.text(), None);
        assert_eq!(response.choices[1].message.text(), None);
    }

    #[test]
    fn finish_reasons_map_to_core() {
        let cases = [
            ("stop", FinishReason::Stop),
            ("length", FinishReason::Length),
            ("model_length", FinishReason::Length),
            ("tool_calls", FinishReason::ToolCalls),
            ("error", FinishReason::Other("error".into())),
            ("something_new", FinishReason::Other("something_new".into())),
        ];
        for (raw, expected) in cases {
            let parsed: StopReason = serde_json::from_value(json!(raw)).unwrap();
            assert_eq!(FinishReason::from(parsed), expected, "{raw}");
        }
    }

    #[test]
    fn usage_total_is_derived_only_when_missing() {
        let derived = UsageInfo::from(Usage {
            prompt_tokens: Some(10),
            completion_tokens: Some(5),
            total_tokens: None,
        });
        assert_eq!(derived.total_tokens, Some(15));
    }
}
