use async_trait::async_trait;
use markhor_core::chat::{ChatError, ChatModel, ChatOptions, ChatResponse, Msg};

#[derive(Debug)]
pub struct ChatClient {
    pub(super) model_name: String,
}

#[async_trait]
impl ChatModel for ChatClient {
    fn model_name(&self) -> &str {
        &self.model_name
    }

    async fn generate(
        &self,
        _messages: &[Msg],
        _options: &ChatOptions,
    ) -> Result<ChatResponse, ChatError> {
        Err(ChatError::NotSupported(
            "Mistral chat is not implemented yet".into(),
        ))
    }
}
