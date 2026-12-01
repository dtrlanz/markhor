use base64::{Engine as _, engine::general_purpose::STANDARD};
use markhor_core::chat::common::ContentPart;
use serde::Serialize;

/// A message in a request. Tagged by `"role"`.
///
/// Tool calls and tool messages are not modelled yet.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub(crate) enum Message {
    /// Instructions for models that support the `developer` role (o1 and later, GPT-4.1 and
    /// later). Older models and many compatible servers only know `system`.
    Developer {
        content: String,
    },
    System {
        content: String,
    },
    User {
        content: UserContent,
    },
    Assistant {
        content: String,
    },
}

/// User content. The API accepts a plain string or an array of parts.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum UserContent {
    Text(String),
    Parts(Vec<UserPart>),
}

impl From<Vec<UserPart>> for UserContent {
    /// A lone text part is sent as a plain string, which every compatible server understands;
    /// not all of them accept the array form.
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
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ImageUrl {
    /// An `https://` URL or a `data:` URL with base64 content.
    pub url: String,
}

/// An image whose media type the API doesn't accept.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unsupported image type `{0}` (OpenAI accepts PNG, JPEG, WebP and GIF)")]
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
                    image_url: ImageUrl {
                        url: format!("data:{media_type};base64,{}", STANDARD.encode(data)),
                    },
                })
            }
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
    fn roles_serialize_as_tagged_messages() {
        let messages = vec![
            Message::Developer {
                content: "be brief".into(),
            },
            Message::System {
                content: "be kind".into(),
            },
            Message::User {
                content: vec![text("hi")].into(),
            },
            Message::Assistant {
                content: "hello".into(),
            },
        ];
        assert_eq!(
            serde_json::to_value(messages).unwrap(),
            json!([
                {"role": "developer", "content": "be brief"},
                {"role": "system", "content": "be kind"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello"},
            ])
        );
    }

    #[test]
    fn mixed_user_content_serializes_as_parts() {
        let image = UserPart::try_from(ContentPart::Image {
            mime_type: "image/PNG".into(),
            data: vec![0, 1, 2],
        })
        .unwrap();
        let message = Message::User {
            content: vec![text("what is this?"), image].into(),
        };
        assert_eq!(
            serde_json::to_value(message).unwrap(),
            json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "what is this?"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAEC"}},
                ],
            })
        );
    }

    #[test]
    fn lone_image_stays_an_array() {
        let image = UserPart::try_from(ContentPart::Image {
            mime_type: "image/jpeg".into(),
            data: vec![],
        })
        .unwrap();
        assert!(matches!(
            UserContent::from(vec![image]),
            UserContent::Parts(_)
        ));
    }

    #[test]
    fn unsupported_image_types_are_rejected() {
        let err = UserPart::try_from(ContentPart::Image {
            mime_type: "image/tiff".into(),
            data: vec![1],
        })
        .unwrap_err();
        assert_eq!(err, UnsupportedImageType("image/tiff".into()));
        assert!(err.to_string().contains("image/tiff"));
    }
}
