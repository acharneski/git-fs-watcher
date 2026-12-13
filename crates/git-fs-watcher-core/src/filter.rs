use crate::error::Result;
use crate::gitignore::GitignoreTree;
use globset::{Glob, GlobSet, GlobSetBuilder};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

pub const LOCK_FILE_NAME: &str = ".git-fs-watcher.lock";

#[derive(Debug, Clone)]
pub struct Filter {
    globs: GlobSet,
    max_file_size_bytes: u64,
    gitignore: Option<Arc<RwLock<GitignoreTree>>>,
}

impl Filter {
    pub fn new(exclude_globs: &[String], max_file_size_bytes: u64) -> Result<Self> {
        let mut builder = GlobSetBuilder::new();
        for raw in exclude_globs {
            let pat = raw.trim();
            if pat.is_empty() || pat.starts_with('#') {
                continue;
            }
            let pat = pat.trim_end_matches('/');
            let pat = pat.trim_start_matches("./");
            if pat.is_empty() {
                continue;
            }

            if pat.contains('/') {
                builder.add(Glob::new(pat)?);
                builder.add(Glob::new(&format!("{pat}/**"))?);
            } else {
                // Match bare name anywhere in the tree as either a file or directory prefix.
                builder.add(Glob::new(pat)?);
                builder.add(Glob::new(&format!("**/{pat}"))?);
                builder.add(Glob::new(&format!("{pat}/**"))?);
                builder.add(Glob::new(&format!("**/{pat}/**"))?);
            }
        }

        Ok(Self {
            globs: builder.build()?,
            max_file_size_bytes,
            gitignore: None,
        })
    }

    /// Creates a `Filter` that optionally loads and respects `.gitignore` and
    /// `.git/info/exclude` files under `source_root`.
    pub fn with_source_root(
        source_root: impl Into<PathBuf>,
        exclude_globs: &[String],
        max_file_size_bytes: u64,
        respect_gitignore: bool,
    ) -> Result<Self> {
        let mut filter = Self::new(exclude_globs, max_file_size_bytes)?;
        if respect_gitignore {
            let tree = GitignoreTree::load(source_root.into());
            filter.gitignore = Some(Arc::new(RwLock::new(tree)));
        }
        Ok(filter)
    }

    pub fn max_file_size_bytes(&self) -> u64 {
        self.max_file_size_bytes
    }

    pub fn respects_gitignore(&self) -> bool {
        self.gitignore.is_some()
    }

    /// Reloads all `.gitignore` and `.git/info/exclude` rules from disk.
    pub fn reload_gitignore(&self) {
        if let Some(ref lock) = self.gitignore {
            if let Ok(mut tree) = lock.write() {
                tree.reload();
            }
        }
    }

    /// Loads or updates the `.gitignore` file in `rel_dir` (relative to `source_root`).
    pub fn load_dir_gitignore(&self, rel_dir: &Path) {
        if let Some(ref lock) = self.gitignore {
            if let Ok(mut tree) = lock.write() {
                tree.load_dir(rel_dir);
            }
        }
    }

    /// Returns true if the relative path should be excluded from mirroring and watching.
    ///
    /// Always excludes:
    /// - Any `.git` directory or path inside `.git`
    /// - Any `.gitignore` file
    /// - The internal `.git-fs-watcher.lock` file
    /// - Any path matching configured `exclude_globs`
    /// - Any path ignored by `.gitignore` / `.git/info/exclude` (when enabled)
    pub fn should_ignore(&self, rel: &Path, is_dir: bool) -> bool {
        for comp in rel.components() {
            if let Component::Normal(name) = comp {
                if name == OsStr::new(".git") || name == OsStr::new(LOCK_FILE_NAME) {
                    return true;
                }
            }
        }

        if rel.file_name() == Some(OsStr::new(".gitignore")) {
            return true;
        }

        if self.globs.is_match(rel) {
            return true;
        }

        if let Some(ref lock) = self.gitignore {
            if let Ok(tree) = lock.read() {
                if tree.is_ignored(rel, is_dir) {
                    return true;
                }
            }
        }

        false
    }

    /// Convenience wrapper for `should_ignore(rel, false)`.
    pub fn should_ignore_path(&self, rel: &Path) -> bool {
        self.should_ignore(rel, false)
    }

    /// Returns true if a regular file exceeds the configured max file size limit.
    pub fn exceeds_size_limit(&self, len: u64) -> bool {
        self.max_file_size_bytes > 0 && len > self.max_file_size_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ignores_git_and_gitignore() {
        let f = Filter::new(&[], 5 * 1024 * 1024).unwrap();
        assert!(f.should_ignore_path(Path::new(".git")));
        assert!(f.should_ignore_path(Path::new(".git/config")));
        assert!(f.should_ignore_path(Path::new("sub/.git/HEAD")));
        assert!(f.should_ignore_path(Path::new(".gitignore")));
        assert!(f.should_ignore_path(Path::new("nested/dir/.gitignore")));
        assert!(f.should_ignore_path(Path::new(LOCK_FILE_NAME)));
        assert!(!f.should_ignore_path(Path::new("src/main.rs")));
        assert!(!f.should_ignore_path(Path::new(".gitattributes")));
    }

    #[test]
    fn glob_exclusions_work() {
        let patterns = vec![
            "*.swp".to_string(),
            "target/".to_string(),
            "build/out/*.bin".to_string(),
        ];
        let f = Filter::new(&patterns, 1024).unwrap();
        assert!(f.should_ignore_path(Path::new("foo.swp")));
        assert!(f.should_ignore_path(Path::new("a/b/foo.swp")));
        assert!(f.should_ignore_path(Path::new("target")));
        assert!(f.should_ignore_path(Path::new("target/debug/app")));
        assert!(f.should_ignore_path(Path::new("sub/target/debug/app")));
        assert!(f.should_ignore_path(Path::new("build/out/a.bin")));
        assert!(!f.should_ignore_path(Path::new("build/other/a.bin")));
        assert!(!f.should_ignore_path(Path::new("src/lib.rs")));
    }

    #[test]
    fn size_limit_checks() {
        let f = Filter::new(&[], 100).unwrap();
        assert!(!f.exceeds_size_limit(100));
        assert!(f.exceeds_size_limit(101));

        let unlimited = Filter::new(&[], 0).unwrap();
        assert!(!unlimited.exceeds_size_limit(u64::MAX));
    }
}
