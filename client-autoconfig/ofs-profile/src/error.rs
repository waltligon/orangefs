use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProfileError {
    #[error("{0}")]
    Message(String),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("url: {0}")]
    Url(#[from] url::ParseError),
}

impl ProfileError {
    pub fn msg(s: impl Into<String>) -> Self {
        Self::Message(s.into())
    }
}

pub type Result<T> = std::result::Result<T, ProfileError>;
