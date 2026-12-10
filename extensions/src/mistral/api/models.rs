use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub(crate) struct ListModelsResponse {
    pub(crate) data: Vec<ModelInfo>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ModelInfo {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) capabilities: Capabilities,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct Capabilities {
    #[serde(default)]
    pub(crate) completion_chat: bool,
}
