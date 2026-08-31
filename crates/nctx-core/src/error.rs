use nostr::event::Kind;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("event kind {0} is not part of the context protocol")]
    NotAContextKind(Kind),

    #[error("expected kind {expected}, got {got}")]
    WrongKind { expected: Kind, got: Kind },

    #[error("{0} event is missing a required `{1}` tag")]
    MissingTag(&'static str, &'static str),

    #[error("malformed tag: {0}")]
    MalformedTag(String),

    #[error("nostr: {0}")]
    Nostr(#[from] nostr::error::Error),

    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}
