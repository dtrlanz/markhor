use std::sync::Arc;

use async_trait::async_trait;
use markhor_core::chat::{ChatError, ChatModel, ChatOptions, ChatResponse, Msg};

use crate::openai::ClientInner;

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
        _messages: &[Msg],
        _options: &ChatOptions,
    ) -> Result<ChatResponse, ChatError> {
        Err(ChatError::NotSupported(
            "OpenAI chat generation is not implemented yet".into(),
        ))
    }
}
