//! The one error type `harness-core` returns.

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("session is closed")]
    SessionClosed,

    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// The facade's preflight refused the setup (harness RFC M11).
    #[error("{0}")]
    Setup(String),
}
