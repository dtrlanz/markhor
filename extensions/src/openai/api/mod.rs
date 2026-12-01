//! Serializable types for the OpenAI Chat Completions API (`/v1/chat/completions`) and Models
//! API (`/v1/models`).
//!
//! Unknown response fields are ignored so that fields added by OpenAI (or by compatible
//! servers) don't break deserialization.

mod error;
mod models;

pub(crate) use error::{ApiError, ErrorResponse};
pub(crate) use models::{ListModelsResponse, ModelInfo};

pub(crate) const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
