use crate::error::Result;
use crate::gitignore::GitignoreTree;
use globset::{Glob, GlobSet, GlobSetBuilder};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

pub const LOCK_FILE_NAME: &str = ".git-fs-watcher.lock";

#[derive(Debug, Clone)]
pub struct Filter {
    source_root: Option<PathBuf>,
    globs: GlobSet,
    max_file_size_bytes: u64,
    gitignore: Option<Arc<RwLock<GitignoreTree>>>,
    submodule_paths: Arc<RwLock<HashSet<PathBuf>>>,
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
            source_root: None,
            globs: builder.build()?,
            max_file_size_bytes,
            gitignore: None,
            submodule_paths: Arc::new(RwLock::new(HashSet::new())),
        })
    }

    /// Creates a `Filter` that tracks `source_root` (for submodule / nested Git repository
    /// detection) and optionally loads and respects `.gitignore` and `.git/info/exclude`
    /// files under `source_root`.
    pub fn with_source_root(
        source_root: impl Into<PathBuf>,
        exclude_globs: &[String],
        max_file_size_bytes: u64,
        respect_gitignore: bool,
    ) -> Result<Self> {
        let root: PathBuf = source_root.into();
        let mut filter = Self::new(exclude_globs, max_file_size_bytes)?;
        filter.source_root = Some(root.clone());
        let sub_paths = parse_gitmodules_paths(&root);
        filter.submodule_paths = Arc::new(RwLock::new(sub_paths));
        if respect_gitignore {
            let tree = GitignoreTree::load(root);
            filter.gitignore = Some(Arc::new(RwLock::new(tree)));
        }
        Ok(filter)
    }

    /// Reloads declared submodule paths from `<source_root>/.gitmodules`.
    pub fn reload_submodules(&self) {
        let Some(ref root) = self.source_root else {
            return;
        };
        let updated = parse_gitmodules_paths(root);
        if let Ok(mut guard) = self.submodule_paths.write() {
            *guard = updated;
        }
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
    /// - Any Git submodule or nested Git repository (and paths inside them)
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

        if self.is_submodule_or_nested_repo(rel, is_dir) {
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

    fn is_submodule_or_nested_repo(&self, rel: &Path, is_dir: bool) -> bool {
        let comps: Vec<_> = rel
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .collect();
        if comps.is_empty() {
            return false;
        }

        let sub_paths = self.submodule_paths.read().ok();
        let mut prefix = PathBuf::new();
        for (i, comp) in comps.iter().enumerate() {
            prefix.push(comp);
            let current_is_dir = if i + 1 < comps.len() { true } else { is_dir };
            if current_is_dir {
                if let Some(ref set) = sub_paths {
                    if set.contains(&prefix) {
                        return true;
                    }
                }
            }
            if let Some(ref root) = self.source_root {
                if fs::symlink_metadata(root.join(&prefix).join(".git")).is_ok() {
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

/// Returns `true` if `rel_dir` (non-empty, relative to `source_root`) is itself a
/// submodule checkout or nested Git repository (i.e. contains a `.git` file or directory).
pub(crate) fn is_nested_git_dir(source_root: &Path, rel_dir: &Path) -> bool {
    if rel_dir.as_os_str().is_empty() {
        return false;
    }
    fs::symlink_metadata(source_root.join(rel_dir).join(".git")).is_ok()
}

/// Returns `true` if `rel` (relative to `source_root`) is a nested Git repository /
/// submodule root or resides anywhere inside one.
pub(crate) fn is_inside_nested_git_repo(source_root: &Path, rel: &Path) -> bool {
    let mut prefix = PathBuf::new();
    for comp in rel.components() {
        if let Component::Normal(name) = comp {
            prefix.push(name);
            if fs::symlink_metadata(source_root.join(&prefix).join(".git")).is_ok() {
                return true;
            }
        }
    }
    false
}

/// Parses `<source_root>/.gitmodules` (if present) and returns the set of declared
/// submodule relative paths.
pub(crate) fn parse_gitmodules_paths(source_root: &Path) -> HashSet<PathBuf> {
    let mut paths = HashSet::new();
    let Ok(content) = fs::read_to_string(source_root.join(".gitmodules")) else {
        return paths;
    };

    let mut in_submodule_section = false;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let header = line[1..line.len() - 1].trim();
            in_submodule_section = header
                .split_whitespace()
                .next()
                .map(|kw| kw.eq_ignore_ascii_case("submodule"))
                .unwrap_or(false);
            continue;
        }
        if !in_submodule_section {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            if key.trim().eq_ignore_ascii_case("path") {
                if let Some(norm) = normalize_gitmodules_path(val) {
                    paths.insert(norm);
                }
            }
        }
    }

    paths
}

fn normalize_gitmodules_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    let unquoted = if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        trimmed.to_string()
    };

    let mut pb = PathBuf::new();
    for comp in Path::new(&unquoted).components() {
        if let Component::Normal(seg) = comp {
            pb.push(seg);
        }
    }
    if pb.as_os_str().is_empty() {
        None
    } else {
        Some(pb)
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

    #[test]
    fn ignores_submodules_nested_repos_and_gitmodules_entries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();

        // Root itself can have a `.git` gitfile (e.g. when watching a submodule directly).
        fs::write(root.join(".git"), "gitdir: ../.git/modules/root\n").unwrap();
        fs::write(
            root.join(".gitmodules"),
            "\
[submodule \"libs/sub\"]
\tpath = libs/sub
\turl = https://example.com/sub.git
[submodule \"libs/uninit\"]
\tpath = \"libs/uninit\"
\turl = https://example.com/uninit.git
",
        )
        .unwrap();

        fs::create_dir_all(root.join("libs/sub")).unwrap();
        fs::write(
            root.join("libs/sub/.git"),
            "gitdir: ../../.git/modules/sub\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("libs/uninit")).unwrap();
        fs::create_dir_all(root.join("vendor/nested/.git")).unwrap();

        let f = Filter::with_source_root(root, &[], 5 * 1024 * 1024, false).unwrap();

        // Root files and `.gitmodules` themselves are not ignored.
        assert!(!f.should_ignore(Path::new("src/main.rs"), false));
        assert!(!f.should_ignore(Path::new(".gitmodules"), false));
        assert!(!f.should_ignore(Path::new("libs"), true));

        // Initialized submodule (`.git` file) is ignored.
        assert!(f.should_ignore(Path::new("libs/sub"), true));
        assert!(f.should_ignore(Path::new("libs/sub/file.rs"), false));

        // Uninitialized submodule (listed in `.gitmodules`) is ignored.
        assert!(f.should_ignore(Path::new("libs/uninit"), true));
        assert!(f.should_ignore(Path::new("libs/uninit/anything"), false));

        // Nested standalone git repository (`.git/` dir) is ignored.
        assert!(f.should_ignore(Path::new("vendor/nested"), true));
        assert!(f.should_ignore(Path::new("vendor/nested/lib.rs"), false));
    }
}
