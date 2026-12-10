use markhor_core::chat::{FinishReason, UsageInfo};
use serde::Deserialize;

/// Body of a successful `POST /chat/completions` response (non-streaming).
///
/// Fields that OpenAI always sends but compatible servers sometimes omit are optional.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct ChatCompletionResponse {
    #[serde(default)]
    pub id: Option<String>,
    /// The model that handled the request.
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
    /// `None` for chunks of a stream that haven't finished, or if a server omits it.
    #[serde(default)]
    pub finish_reason: Option<StopReason>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct ResponseMessage {
    /// `null` when the model refused or called tools.
    #[serde(default)]
    pub content: Option<String>,
    /// Set instead of `content` when the model declines to answer.
    #[serde(default)]
    pub refusal: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StopReason {
    Stop,
    Length,
    ContentFilter,
    ToolCalls,
    /// Deprecated predecessor of `ToolCalls`.
    FunctionCall,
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
            StopReason::Length => FinishReason::Length,
            StopReason::ContentFilter => FinishReason::ContentFilter,
            StopReason::ToolCalls | StopReason::FunctionCall => FinishReason::ToolCalls,
            StopReason::Unknown(other) => FinishReason::Other(other),
        }
    }
}

impl From<Usage> for UsageInfo {
    /// Fills in the total if a server only reports prompt and completion tokens.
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

    #[test]
    fn openai_response_deserializes() {
        let response: ChatCompletionResponse = serde_json::from_value(json!({
            "id": "chatcmpl-123",
            "object": "chat.completion",
            "created": 1741570283,
            "model": "gpt-4o-2024-08-06",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Paris", "refusal": null, "annotations": []},
                "logprobs": null,
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": 3,
                "total_tokens": 15,
                "prompt_tokens_details": {"cached_tokens": 0},
                "completion_tokens_details": {"reasoning_tokens": 0}
            },
            "service_tier": "default",
            "system_fingerprint": "fp_1"
        }))
        .unwrap();
        assert_eq!(response.id.as_deref(), Some("chatcmpl-123"));
        assert_eq!(response.model.as_deref(), Some("gpt-4o-2024-08-06"));
        assert_eq!(
            response.choices[0].message.content.as_deref(),
            Some("Paris")
        );
        assert_eq!(response.choices[0].message.refusal, None);
        assert_eq!(response.choices[0].finish_reason, Some(StopReason::Stop));
        assert_eq!(
            response.usage,
            Some(Usage {
                prompt_tokens: Some(12),
                completion_tokens: Some(3),
                total_tokens: Some(15),
            })
        );
    }

    #[test]
    fn refusal_has_no_content() {
        let response: ChatCompletionResponse = serde_json::from_value(json!({
            "choices": [{
                "message": {"role": "assistant", "content": null, "refusal": "I can't help with that."},
                "finish_reason": "stop"
            }]
        }))
        .unwrap();
        let message = &response.choices[0].message;
        assert_eq!(message.content, None);
        assert_eq!(message.refusal.as_deref(), Some("I can't help with that."));
    }

    #[test]
    fn minimal_compatible_response_deserializes() {
        let response: ChatCompletionResponse = serde_json::from_value(json!({
            "choices": [{"message": {"role": "assistant", "content": "hi"}}]
        }))
        .unwrap();
        assert_eq!(response.id, None);
        assert_eq!(response.model, None);
        assert_eq!(response.usage, None);
        assert_eq!(response.choices[0].finish_reason, None);
    }

    #[test]
    fn finish_reasons_map_to_core() {
        let cases = [
            ("stop", FinishReason::Stop),
            ("length", FinishReason::Length),
            ("content_filter", FinishReason::ContentFilter),
            ("tool_calls", FinishReason::ToolCalls),
            ("function_call", FinishReason::ToolCalls),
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

        let reported = UsageInfo::from(Usage {
            prompt_tokens: Some(10),
            completion_tokens: Some(5),
            total_tokens: Some(99),
        });
        assert_eq!(reported.total_tokens, Some(99));

        assert_eq!(UsageInfo::from(Usage::default()), UsageInfo::default());
    }
}
