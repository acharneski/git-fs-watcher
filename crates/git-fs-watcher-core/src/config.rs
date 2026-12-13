use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

pub const DEFAULT_DEBOUNCE_MS: u64 = 5_000;
pub const DEFAULT_MAX_WAIT_MS: u64 = 60_000;
pub const DEFAULT_MIN_INTERVAL_MS: u64 = 1_000;
pub const DEFAULT_MAX_FILE_SIZE_BYTES: u64 = 5 * 1024 * 1024; // 5 MiB
pub const DEFAULT_GC_EVERY_N_COMMITS: u64 = 200;
pub const DEFAULT_AUTHOR_NAME: &str = "git-fs-watcher";
pub const DEFAULT_AUTHOR_EMAIL: &str = "git-fs-watcher@localhost";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub source_dir: PathBuf,
    pub mirror_dir: PathBuf,
    pub debounce_ms: u64,
    pub max_wait_ms: u64,
    pub min_interval_ms: u64,
    /// Maximum file size in bytes to mirror and commit. `0` means unlimited.
    pub max_file_size_bytes: u64,
    pub exclude_globs: Vec<String>,
    /// Whether to respect `.gitignore` and `.git/info/exclude` files in `source_dir` (default: `true`).
    pub respect_gitignore: bool,
    pub author_name: String,
    pub author_email: String,
    pub flush_on_stop: bool,
    /// Run periodic git housekeeping every N commits (`0` disables).
    pub gc_every_n_commits: u64,
    /// Optional Git remote URL or local repository path to push commits to.
    pub push_remote: Option<String>,
    /// Target branch name on `push_remote` (pushes `HEAD:refs/heads/<push_branch>`).
    pub push_branch: Option<String>,
    /// Whether to force-push (`+HEAD:refs/heads/<push_branch>`).
    pub push_force: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            source_dir: PathBuf::new(),
            mirror_dir: PathBuf::new(),
            debounce_ms: DEFAULT_DEBOUNCE_MS,
            max_wait_ms: DEFAULT_MAX_WAIT_MS,
            min_interval_ms: DEFAULT_MIN_INTERVAL_MS,
            max_file_size_bytes: DEFAULT_MAX_FILE_SIZE_BYTES,
            exclude_globs: Vec::new(),
            respect_gitignore: true,
            author_name: DEFAULT_AUTHOR_NAME.to_string(),
            author_email: DEFAULT_AUTHOR_EMAIL.to_string(),
            flush_on_stop: true,
            gc_every_n_commits: DEFAULT_GC_EVERY_N_COMMITS,
            push_remote: None,
            push_branch: None,
            push_force: false,
        }
    }
}

impl Config {
    pub fn new(source_dir: impl Into<PathBuf>, mirror_dir: impl Into<PathBuf>) -> Self {
        Self {
            source_dir: source_dir.into(),
            mirror_dir: mirror_dir.into(),
            ..Self::default()
        }
    }

    /// Validates paths, creates `mirror_dir` if missing, canonicalizes both roots,
    /// rejects nested/identical roots, and verifies both reside on the same filesystem.
    pub fn validate_and_prepare(&mut self) -> Result<()> {
        if self.source_dir.as_os_str().is_empty() {
            return Err(Error::InvalidConfig("source_dir must not be empty".into()));
        }
        if self.mirror_dir.as_os_str().is_empty() {
            return Err(Error::InvalidConfig("mirror_dir must not be empty".into()));
        }
        if self.author_name.trim().is_empty() {
            return Err(Error::InvalidConfig("author_name must not be empty".into()));
        }
        if self.author_email.trim().is_empty() {
            return Err(Error::InvalidConfig(
                "author_email must not be empty".into(),
            ));
        }

        match (&self.push_remote, &self.push_branch) {
            (Some(remote), Some(branch)) => {
                if remote.trim().is_empty() {
                    return Err(Error::InvalidConfig(
                        "push_remote must not be empty".into(),
                    ));
                }
                if branch.trim().is_empty() {
                    return Err(Error::InvalidConfig(
                        "push_branch must not be empty".into(),
                    ));
                }
            }
            (Some(_), None) => {
                return Err(Error::InvalidConfig(
                    "push_branch is required when push_remote is set".into(),
                ));
            }
            (None, Some(_)) => {
                return Err(Error::InvalidConfig(
                    "push_remote is required when push_branch is set".into(),
                ));
            }
            (None, None) => {}
        }

        let src_meta = fs::metadata(&self.source_dir)
            .map_err(|e| Error::io(&self.source_dir, e))?;
        if !src_meta.is_dir() {
            return Err(Error::InvalidConfig(format!(
                "source_dir is not a directory: {}",
                self.source_dir.display()
            )));
        }

        if !self.mirror_dir.exists() {
            fs::create_dir_all(&self.mirror_dir)
                .map_err(|e| Error::io(&self.mirror_dir, e))?;
        }
        let dst_meta = fs::metadata(&self.mirror_dir)
            .map_err(|e| Error::io(&self.mirror_dir, e))?;
        if !dst_meta.is_dir() {
            return Err(Error::InvalidConfig(format!(
                "mirror_dir is not a directory: {}",
                self.mirror_dir.display()
            )));
        }

        let canon_src = fs::canonicalize(&self.source_dir)
            .map_err(|e| Error::io(&self.source_dir, e))?;
        let canon_dst = fs::canonicalize(&self.mirror_dir)
            .map_err(|e| Error::io(&self.mirror_dir, e))?;

        if canon_src == canon_dst
            || canon_dst.starts_with(&canon_src)
            || canon_src.starts_with(&canon_dst)
        {
            return Err(Error::NestedPaths {
                source_dir: canon_src,
                mirror_dir: canon_dst,
            });
        }

        let src_dev = fs::metadata(&canon_src)
            .map_err(|e| Error::io(&canon_src, e))?
            .dev();
        let dst_dev = fs::metadata(&canon_dst)
            .map_err(|e| Error::io(&canon_dst, e))?
            .dev();

        if src_dev != dst_dev {
            return Err(Error::CrossDevice {
                source_dir: canon_src,
                mirror_dir: canon_dst,
            });
        }

        self.source_dir = canon_src;
        self.mirror_dir = canon_dst;
        Ok(())
    }
}
