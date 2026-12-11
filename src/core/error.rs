use std::io;
use std::path::PathBuf;

/// Recoverable failure from image or filesystem work.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Cancelled,
    AlreadyExists(PathBuf),
    Invalid(String),
    Unsupported(String),
    NeedsElevation(String),
}

impl Error {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::Unsupported(message.into())
    }

    pub fn is_elevation(&self) -> bool {
        matches!(self, Self::NeedsElevation(_))
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{err}"),
            Self::Cancelled => write!(f, "Cancelled. The unfinished file was removed."),
            Self::AlreadyExists(path) => {
                write!(f, "{} already exists.", path.display())
            }
            Self::Invalid(message) | Self::Unsupported(message) | Self::NeedsElevation(message) => {
                write!(f, "{message}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
