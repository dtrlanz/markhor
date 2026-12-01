use serde::Serialize;

use super::message::Message;

/// Body of `POST /chat/completions` (non-streaming).
///
/// Optional parameters are omitted when `None` so that the model's defaults apply.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ChatCompletionRequest {
    pub model: String,
    pub messages: Vec<Message>,

    /// Upper bound for generated tokens, including reasoning tokens. Replaces the deprecated
    /// `max_tokens`, which reasoning models reject.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,

    /// Reasoning models only accept their default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
}

impl ChatCompletionRequest {
    pub fn new(model: impl Into<String>, messages: Vec<Message>) -> Self {
        Self {
            model: model.into(),
            messages,
            max_completion_tokens: None,
            temperature: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn unset_options_are_omitted() {
        let request = ChatCompletionRequest::new(
            "gpt-4o",
            vec![Message::Assistant {
                content: "hi".into(),
            }],
        );
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({"model": "gpt-4o", "messages": [{"role": "assistant", "content": "hi"}]})
        );
    }

    #[test]
    fn set_options_use_current_parameter_names() {
        let mut request = ChatCompletionRequest::new("o3", vec![]);
        request.max_completion_tokens = Some(64);
        request.temperature = Some(0.5);
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({"model": "o3", "messages": [], "max_completion_tokens": 64, "temperature": 0.5})
        );
    }
}
