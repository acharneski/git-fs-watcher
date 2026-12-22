use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error(
        "source ({source_dir}) and mirror ({mirror_dir}) are on different filesystems (EXDEV)"
    )]
    CrossDevice {
        source_dir: PathBuf,
        mirror_dir: PathBuf,
    },

    #[error("source ({source_dir}) and mirror ({mirror_dir}) must not be equal or nested")]
    NestedPaths {
        source_dir: PathBuf,
        mirror_dir: PathBuf,
    },

    #[error("I/O error{}: {source}", path.as_ref().map(|p| format!(" at {}", p.display())).unwrap_or_default())]
    Io {
        path: Option<PathBuf>,
        #[source]
        source: std::io::Error,
    },

    #[error("git error: {0}")]
    Git(#[from] git2::Error),

    #[error("inotify watch limit reached: {0}")]
    InotifyLimit(String),

    #[error("another git-fs-watcher instance already holds lock on {0}")]
    AlreadyRunning(PathBuf),

    #[error("invalid exclude glob pattern: {0}")]
    Glob(#[from] globset::Error),

    #[error("{0}")]
    Other(String),
}

impl Error {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: Some(path.into()),
            source,
        }
    }

    pub fn io_plain(source: std::io::Error) -> Self {
        Self::Io { path: None, source }
    }
}
