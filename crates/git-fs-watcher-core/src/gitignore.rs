use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use tracing::debug;

#[derive(Debug, Clone, Copy)]
struct RuleMeta {
    negated: bool,
    dir_only: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct GitignoreFile {
    globs: GlobSet,
    rules: Vec<RuleMeta>,
}

impl GitignoreFile {
    pub(crate) fn parse(content: &str, origin: &Path) -> Self {
        let mut builder = GlobSetBuilder::new();
        let mut rules = Vec::new();

        for (line_no, raw_line) in content.lines().enumerate() {
            let line = strip_unescaped_trailing_spaces(raw_line.trim_end_matches('\r'));
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let (negated, rest) = if let Some(stripped) = line.strip_prefix('!') {
                (true, stripped)
            } else {
                (false, line)
            };

            if rest.is_empty() {
                continue;
            }

            let (dir_only, rest) = if let Some(stripped) = rest.strip_suffix('/') {
                (true, stripped)
            } else {
                (false, rest)
            };

            if rest.is_empty() {
                continue;
            }

            let (anchored, pat) = if let Some(stripped) = rest.strip_prefix('/') {
                (true, stripped)
            } else if rest.contains('/') {
                (true, rest)
            } else {
                (false, rest)
            };

            if pat.is_empty() {
                continue;
            }

            let escaped = escape_braces(pat);
            let glob_pat = if anchored {
                escaped
            } else {
                format!("**/{escaped}")
            };

            match GlobBuilder::new(&glob_pat)
                .literal_separator(true)
                .backslash_escape(true)
                .build()
            {
                Ok(glob) => {
                    builder.add(glob);
                    rules.push(RuleMeta { negated, dir_only });
                }
                Err(err) => {
                    debug!(
                        file = %origin.display(),
                        line = line_no + 1,
                        pattern = raw_line,
                        error = %err,
                        "skipping invalid .gitignore pattern"
                    );
                }
            }
        }

        let globs = builder
            .build()
            .unwrap_or_else(|_| GlobSetBuilder::new().build().unwrap());

        Self { globs, rules }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub(crate) fn apply(&self, rel: &Path, is_dir: bool, ignored: &mut bool) {
        if self.rules.is_empty() {
            return;
        }
        let matches = self.globs.matches(rel);
        if matches.is_empty() {
            return;
        }
        // Rules are evaluated in order; the last matching rule whose dir_only constraint
        // is satisfied determines the outcome.
        if let Some(&idx) = matches
            .iter()
            .filter(|&&idx| !self.rules[idx].dir_only || is_dir)
            .max()
        {
            *ignored = !self.rules[idx].negated;
        }
    }
}

#[derive(Debug, Clone)]
struct AncestorScope {
    /// Relative path of `source_root` from this ancestor directory.
    source_prefix: PathBuf,
    file: GitignoreFile,
}

#[derive(Debug, Clone)]
pub(crate) struct GitignoreTree {
    source_root: PathBuf,
    ancestor_scopes: Vec<AncestorScope>,
    root_exclude: Option<GitignoreFile>,
    dir_ignores: HashMap<PathBuf, GitignoreFile>,
}

impl GitignoreTree {
    pub(crate) fn load(source_root: PathBuf) -> Self {
        let mut tree = Self {
            source_root,
            ancestor_scopes: Vec::new(),
            root_exclude: None,
            dir_ignores: HashMap::new(),
        };
        tree.reload();
        tree
    }

    pub(crate) fn reload(&mut self) {
        self.ancestor_scopes.clear();
        self.root_exclude = None;
        self.dir_ignores.clear();

        self.load_ancestor_scopes();
        self.load_root_exclude();
        self.walk_and_load(Path::new(""));
    }

    pub(crate) fn load_dir(&mut self, rel_dir: &Path) {
        let abs_dir = if rel_dir.as_os_str().is_empty() {
            self.source_root.clone()
        } else {
            self.source_root.join(rel_dir)
        };
        let gi_path = abs_dir.join(".gitignore");
        match fs::read_to_string(&gi_path) {
            Ok(content) => {
                let parsed = GitignoreFile::parse(&content, &gi_path);
                if parsed.is_empty() {
                    self.dir_ignores.remove(rel_dir);
                } else {
                    self.dir_ignores.insert(rel_dir.to_path_buf(), parsed);
                }
            }
            Err(_) => {
                self.dir_ignores.remove(rel_dir);
            }
        }
    }

    pub(crate) fn is_ignored(&self, rel: &Path, is_dir: bool) -> bool {
        if self.ancestor_scopes.is_empty()
            && self.root_exclude.is_none()
            && self.dir_ignores.is_empty()
        {
            return false;
        }

        let comps: Vec<_> = rel
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .collect();
        if comps.is_empty() {
            return false;
        }

        // Check each ancestor directory in order before the target path itself.
        // Per gitignore(5), files inside an ignored directory cannot be re-included.
        let mut prefix = PathBuf::new();
        for (i, comp) in comps.iter().enumerate() {
            prefix.push(comp);
            let current_is_dir = if i + 1 < comps.len() { true } else { is_dir };
            if self.is_entry_ignored(&prefix, current_is_dir) {
                return true;
            }
        }
        false
    }

    fn is_entry_ignored(&self, entry_rel: &Path, entry_is_dir: bool) -> bool {
        let mut ignored = false;

        for scope in &self.ancestor_scopes {
            let rel_to_ancestor = scope.source_prefix.join(entry_rel);
            scope
                .file
                .apply(&rel_to_ancestor, entry_is_dir, &mut ignored);
        }

        if let Some(ref excl) = self.root_exclude {
            excl.apply(entry_rel, entry_is_dir, &mut ignored);
        }

        if let Some(root_gi) = self.dir_ignores.get(Path::new("")) {
            root_gi.apply(entry_rel, entry_is_dir, &mut ignored);
        }

        // Apply nested .gitignore files from shallowest strict ancestor to deepest.
        if !self.dir_ignores.is_empty() {
            let mut dir_prefix = PathBuf::new();
            let mut it = entry_rel.components().peekable();
            while let Some(comp) = it.next() {
                if it.peek().is_none() {
                    break;
                }
                dir_prefix.push(comp);
                if let Some(gi) = self.dir_ignores.get(&dir_prefix) {
                    if let Ok(sub_rel) = entry_rel.strip_prefix(&dir_prefix) {
                        gi.apply(sub_rel, entry_is_dir, &mut ignored);
                    }
                }
            }
        }

        ignored
    }

    fn load_root_exclude(&mut self) {
        let Some(git_dir) = resolve_git_dir(&self.source_root) else {
            return;
        };
        let exclude_path = git_dir.join("info").join("exclude");
        if let Ok(content) = fs::read_to_string(&exclude_path) {
            let parsed = GitignoreFile::parse(&content, &exclude_path);
            if !parsed.is_empty() {
                self.root_exclude = Some(parsed);
            }
        }
    }

    /// If `source_root` is a subdirectory inside an enclosing Git repository,
    /// load the enclosing repo's `.git/info/exclude` and any `.gitignore` files
    /// between the repo root and `source_root`.
    fn load_ancestor_scopes(&mut self) {
        if self.source_root.join(".git").exists() {
            return;
        }

        let mut ancestors = Vec::new();
        let mut cur = self.source_root.parent();
        let mut git_root = None;
        while let Some(dir) = cur {
            ancestors.push(dir.to_path_buf());
            if dir.join(".git").exists() {
                git_root = Some(dir.to_path_buf());
                break;
            }
            cur = dir.parent();
        }

        let Some(repo_root) = git_root else {
            return;
        };

        // Load enclosing repo's .git/info/exclude first (lowest precedence).
        if let Some(git_dir) = resolve_git_dir(&repo_root) {
            let exclude_path = git_dir.join("info").join("exclude");
            if let (Ok(content), Ok(prefix)) = (
                fs::read_to_string(&exclude_path),
                self.source_root.strip_prefix(&repo_root),
            ) {
                let parsed = GitignoreFile::parse(&content, &exclude_path);
                if !parsed.is_empty() {
                    self.ancestor_scopes.push(AncestorScope {
                        source_prefix: prefix.to_path_buf(),
                        file: parsed,
                    });
                }
            }
        }

        // Load ancestor .gitignore files from outermost (repo_root) down to source_root.parent().
        for anc in ancestors.into_iter().rev() {
            let gi_path = anc.join(".gitignore");
            if let (Ok(content), Ok(prefix)) = (
                fs::read_to_string(&gi_path),
                self.source_root.strip_prefix(&anc),
            ) {
                let parsed = GitignoreFile::parse(&content, &gi_path);
                if !parsed.is_empty() {
                    self.ancestor_scopes.push(AncestorScope {
                        source_prefix: prefix.to_path_buf(),
                        file: parsed,
                    });
                }
            }
        }
    }

    fn walk_and_load(&mut self, rel_dir: &Path) {
        self.load_dir(rel_dir);

        let abs_dir = if rel_dir.as_os_str().is_empty() {
            self.source_root.clone()
        } else {
            self.source_root.join(rel_dir)
        };

        let Ok(entries) = fs::read_dir(&abs_dir) else {
            return;
        };

        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == OsStr::new(".git") {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if !meta.file_type().is_dir() {
                continue;
            }

            // Do not recurse into submodules or nested Git repositories.
            if fs::symlink_metadata(entry.path().join(".git")).is_ok() {
                continue;
            }

            let child_rel = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                rel_dir.join(&name)
            };

            if self.is_ignored(&child_rel, true) {
                continue;
            }

            self.walk_and_load(&child_rel);
        }
    }
}

/// Resolves the actual Git directory for `repo_root`, supporting both a standard
/// `.git/` directory and a `.git` gitfile (`gitdir: <path>`, used by submodules
/// and linked worktrees).
fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
    let dot_git = repo_root.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    if meta.file_type().is_dir() {
        return Some(dot_git);
    }
    if meta.file_type().is_file() {
        let content = fs::read_to_string(&dot_git).ok()?;
        let first_line = content.lines().next()?.trim();
        let raw = first_line.strip_prefix("gitdir:")?.trim();
        if raw.is_empty() {
            return None;
        }
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            return Some(path);
        }
        return Some(repo_root.join(path));
    }
    None
}

fn strip_unescaped_trailing_spaces(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        let mut backslashes = 0usize;
        let mut i = end - 1;
        while i > 0 && bytes[i - 1] == b'\\' {
            backslashes += 1;
            i -= 1;
        }
        if backslashes % 2 == 1 {
            // The trailing space is escaped (e.g. `\ `).
            break;
        }
        end -= 1;
    }
    &line[..end]
}

fn escape_braces(pat: &str) -> String {
    let mut out = String::with_capacity(pat.len());
    let mut escaped = false;
    for ch in pat.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            out.push(ch);
            escaped = true;
            continue;
        }
        if ch == '{' || ch == '}' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn basic_patterns_comments_and_dir_only() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(
            root.join(".gitignore"),
            "\
# comment line
*.log
node_modules/
/root-only.txt
build/Release
",
        )
        .unwrap();

        let tree = GitignoreTree::load(root.to_path_buf());

        // Unanchored wildcard
        assert!(tree.is_ignored(Path::new("app.log"), false));
        assert!(tree.is_ignored(Path::new("sub/dir/app.log"), false));
        assert!(!tree.is_ignored(Path::new("src/main.rs"), false));

        // Directory-only rule
        assert!(tree.is_ignored(Path::new("node_modules"), true));
        assert!(tree.is_ignored(Path::new("node_modules/pkg/index.js"), false));
        assert!(tree.is_ignored(Path::new("web/node_modules"), true));
        assert!(tree.is_ignored(Path::new("web/node_modules/a.js"), false));
        assert!(!tree.is_ignored(Path::new("node_modules"), false));

        // Leading-slash anchored rule
        assert!(tree.is_ignored(Path::new("root-only.txt"), false));
        assert!(!tree.is_ignored(Path::new("sub/root-only.txt"), false));

        // Middle-slash anchored rule
        assert!(tree.is_ignored(Path::new("build/Release"), true));
        assert!(tree.is_ignored(Path::new("build/Release/app"), false));
        assert!(!tree.is_ignored(Path::new("sub/build/Release/app"), false));
    }

    #[test]
    fn negation_and_parent_directory_precedence() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(
            root.join(".gitignore"),
            "\
*.log
!important.log
out/*
!out/keep.txt
blocked/
!blocked/cannot-unignore.txt
",
        )
        .unwrap();

        let tree = GitignoreTree::load(root.to_path_buf());

        assert!(tree.is_ignored(Path::new("debug.log"), false));
        assert!(!tree.is_ignored(Path::new("important.log"), false));
        assert!(!tree.is_ignored(Path::new("sub/important.log"), false));

        // Directory itself not ignored, contents ignored except keep.txt
        assert!(!tree.is_ignored(Path::new("out"), true));
        assert!(tree.is_ignored(Path::new("out/junk.txt"), false));
        assert!(!tree.is_ignored(Path::new("out/keep.txt"), false));

        // Parent directory ignored -> cannot re-include child
        assert!(tree.is_ignored(Path::new("blocked"), true));
        assert!(tree.is_ignored(Path::new("blocked/cannot-unignore.txt"), false));
    }

    #[test]
    fn nested_gitignore_overrides_and_scoping() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("sub/deep")).unwrap();
        fs::create_dir_all(root.join("other")).unwrap();

        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        fs::write(
            root.join("sub/.gitignore"),
            "!keep.log\nsecret.txt\n/local.dat\n",
        )
        .unwrap();

        let tree = GitignoreTree::load(root.to_path_buf());

        assert!(tree.is_ignored(Path::new("sub/app.log"), false));
        assert!(!tree.is_ignored(Path::new("sub/keep.log"), false));
        assert!(!tree.is_ignored(Path::new("sub/deep/keep.log"), false));
        assert!(tree.is_ignored(Path::new("other/keep.log"), false));

        assert!(tree.is_ignored(Path::new("sub/secret.txt"), false));
        assert!(tree.is_ignored(Path::new("sub/deep/secret.txt"), false));
        assert!(!tree.is_ignored(Path::new("other/secret.txt"), false));

        assert!(tree.is_ignored(Path::new("sub/local.dat"), false));
        assert!(!tree.is_ignored(Path::new("sub/deep/local.dat"), false));
    }

    #[test]
    fn double_star_and_escapes_and_info_exclude() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join(".git/info")).unwrap();
        fs::write(root.join(".git/info/exclude"), "*.local\n").unwrap();
        fs::write(
            root.join(".gitignore"),
            "\
a/**/b
**/foo/bar
\\#hash.txt
\\!bang.txt
trailing\\ 
braces{1,2}.txt
",
        )
        .unwrap();

        let tree = GitignoreTree::load(root.to_path_buf());

        assert!(tree.is_ignored(Path::new("dev.local"), false));
        assert!(tree.is_ignored(Path::new("a/b"), false));
        assert!(tree.is_ignored(Path::new("a/x/b"), false));
        assert!(tree.is_ignored(Path::new("a/x/y/b"), false));
        assert!(tree.is_ignored(Path::new("foo/bar"), false));
        assert!(tree.is_ignored(Path::new("x/y/foo/bar"), false));
        assert!(tree.is_ignored(Path::new("#hash.txt"), false));
        assert!(tree.is_ignored(Path::new("!bang.txt"), false));
        assert!(tree.is_ignored(Path::new("trailing "), false));
        assert!(tree.is_ignored(Path::new("braces{1,2}.txt"), false));
        assert!(!tree.is_ignored(Path::new("braces1.txt"), false));
    }

    #[test]
    fn enclosing_git_repo_gitignore_is_respected() {
        let tmp = TempDir::new().unwrap();
        let repo_root = tmp.path();
        let sub_root = repo_root.join("packages/app");
        fs::create_dir_all(repo_root.join(".git/info")).unwrap();
        fs::create_dir_all(&sub_root).unwrap();

        fs::write(
            repo_root.join(".gitignore"),
            "dist/\npackages/app/generated.rs\n",
        )
        .unwrap();

        let tree = GitignoreTree::load(sub_root);
        assert!(tree.is_ignored(Path::new("dist"), true));
        assert!(tree.is_ignored(Path::new("dist/bundle.js"), false));
        assert!(tree.is_ignored(Path::new("generated.rs"), false));
        assert!(!tree.is_ignored(Path::new("src/main.rs"), false));
    }
}
