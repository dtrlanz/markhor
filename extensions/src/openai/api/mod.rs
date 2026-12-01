//! Serializable types for the OpenAI Chat Completions API (`/v1/chat/completions`) and Models
//! API (`/v1/models`).
//!
//! Requests are modelled as role-tagged messages. Unknown response fields are ignored, and
//! enums received from the API carry an `Unknown` fallback, so that values added by OpenAI (or
//! by compatible servers) don't break deserialization. Fields that compatible servers
//! sometimes omit are optional.
//!
//! Not modelled yet: tools and tool calls, audio, streaming, structured outputs, logprobs,
//! and the other sampling parameters.

mod error;
mod message;
mod models;
mod request;
mod response;

pub(crate) use error::{ApiError, ErrorKind, ErrorResponse};
pub(crate) use message::{ImageUrl, Message, UnsupportedImageType, UserContent, UserPart};
pub(crate) use models::{ListModelsResponse, ModelInfo};
pub(crate) use request::ChatCompletionRequest;
pub(crate) use response::{ChatCompletionResponse, Choice, ResponseMessage, StopReason, Usage};

pub(crate) const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
