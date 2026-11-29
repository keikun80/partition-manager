#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("not an exFAT volume: {0}")]
    NotExfat(String),
    #[error("corrupt file system: {0}")]
    Corrupt(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// The volume is valid but the operation's preconditions are not met.
    #[error("cannot proceed: {0}")]
    Precondition(String),
    /// Deliberately aborted (e.g. by a write hook).
    #[error("aborted: {0}")]
    Aborted(String),
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn corrupt<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Corrupt(msg.into()))
}
