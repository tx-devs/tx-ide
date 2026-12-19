//! The dispatcher's error: a message naming what failed. Verbs report it as `tx: <message>`.

use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Core(#[from] tx_core::CoreError),
    #[error("{0}")]
    Failed(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn failed(message: impl Into<String>) -> Self {
        Error::Failed(message.into())
    }

    /// An I/O error on `path`.
    pub fn io(path: &Path, error: std::io::Error) -> Self {
        Error::Failed(format!("{}: {error}", path.display()))
    }

    /// A JSON error in `path`.
    pub fn json(path: &Path, error: serde_json::Error) -> Self {
        Error::Failed(format!("{}: {error}", path.display()))
    }
}

impl From<Error> for tx_core::VerbError {
    fn from(error: Error) -> Self {
        match error {
            Error::Core(error) => tx_core::VerbError::Core(error),
            Error::Failed(message) => tx_core::VerbError::Failed(message),
        }
    }
}
