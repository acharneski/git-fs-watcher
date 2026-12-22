use crate::error::{Error, Result};
use crate::filter::LOCK_FILE_NAME;
use crate::git::{ChangeBatch, CommitInfo, GitBackend};
use crate::lock::MirrorLock;
use git2::{IndexAddOption, Repository, Signature};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use tracing::{debug, info, warn};

pub struct Libgit2Backend {
    repo: Repository,
    mirror_root: PathBuf,
    commits_since_gc: u64,
}

impl Libgit2Backend {
    pub fn open_or_init(mirror_root: &Path) -> Result<Self> {
        let repo = match Repository::open(mirror_root) {
            Ok(r) => r,
            Err(_) => {
                info!(mirror = %mirror_root.display(), "initializing new mirror git repository");
                Repository::init(mirror_root)?
            }
        };

        ensure_internal_excludes(&repo)?;

        Ok(Self {
            repo,
            mirror_root: mirror_root.to_path_buf(),
            commits_since_gc: 0,
        })
    }

    pub fn mirror_root(&self) -> &Path {
        &self.mirror_root
    }

    pub fn status(mirror_root: &Path) -> Result<MirrorStatus> {
        let is_locked = MirrorLock::is_locked(mirror_root);
        let repo = Repository::open(mirror_root)?;

        let (head_oid, head_timestamp, head_message) = match repo.head() {
            Ok(head_ref) => match head_ref.peel_to_commit() {
                Ok(c) => (
                    Some(c.id().to_string()),
                    Some(c.time().seconds()),
                    c.summary().map(|s| s.to_string()),
                ),
                Err(_) => (None, None, None),
            },
            Err(_) => (None, None, None),
        };

        let index = repo.index()?;
        let tracked_files = index.len();
        let git_dir_bytes = dir_size_bytes(repo.path()).unwrap_or(0);

        Ok(MirrorStatus {
            mirror_dir: mirror_root.to_path_buf(),
            is_running: is_locked,
            head_oid,
            head_timestamp,
            head_message,
            tracked_files,
            git_dir_bytes,
        })
    }
}

impl GitBackend for Libgit2Backend {
    fn stage_and_commit(
        &mut self,
        batch: &ChangeBatch,
        author_name: &str,
        author_email: &str,
    ) -> Result<Option<CommitInfo>> {
        let mut index = self.repo.index()?;

        if batch.full_reconcile {
            index.add_all(["*"], IndexAddOption::DEFAULT, None)?;
            index.update_all(["*"], None)?;
        } else {
            for rel in batch.added.iter().chain(batch.modified.iter()) {
                let abs = self.mirror_root.join(rel);
                if fs::symlink_metadata(&abs).is_ok() {
                    index.add_path(rel)?;
                } else {
                    let _ = index.remove_path(rel);
                }
            }
            for rel in &batch.deleted {
                let _ = index.remove_path(rel);
            }
        }

        index.write()?;
        let tree_oid = index.write_tree()?;
        let tree = self.repo.find_tree(tree_oid)?;

        let parent_commit = match self.repo.head() {
            Ok(head_ref) => head_ref.peel_to_commit().ok(),
            Err(e)
                if e.code() == git2::ErrorCode::UnbornBranch
                    || e.code() == git2::ErrorCode::NotFound =>
            {
                None
            }
            Err(e) => return Err(e.into()),
        };

        if let Some(ref parent) = parent_commit {
            if parent.tree_id() == tree_oid {
                debug!("index tree unchanged from HEAD; skipping empty commit");
                return Ok(None);
            }
        } else if tree.is_empty() {
            debug!("initial tree is empty; skipping empty commit");
            return Ok(None);
        }

        let files_changed = if let Some(ref parent) = parent_commit {
            let parent_tree = parent.tree()?;
            let diff = self
                .repo
                .diff_tree_to_tree(Some(&parent_tree), Some(&tree), None)?;
            diff.deltas().len()
        } else {
            index.len()
        };

        let sig = Signature::now(author_name, author_email)?;
        let message = batch.format_commit_message();
        let parents: Vec<&git2::Commit<'_>> = parent_commit.iter().collect();

        let oid = self
            .repo
            .commit(Some("HEAD"), &sig, &sig, &message, &tree, &parents)?;

        self.commits_since_gc += 1;

        Ok(Some(CommitInfo {
            oid: oid.to_string(),
            files_changed,
            message,
        }))
    }

    fn maybe_gc(&mut self, gc_every_n_commits: u64) {
        if gc_every_n_commits == 0 || self.commits_since_gc < gc_every_n_commits {
            return;
        }
        self.commits_since_gc = 0;

        match Command::new("git")
            .arg("-C")
            .arg(&self.mirror_root)
            .args(["gc", "--auto", "--quiet"])
            .status()
        {
            Ok(status) if status.success() => {
                debug!(mirror = %self.mirror_root.display(), "completed periodic git gc");
            }
            Ok(status) => {
                warn!(code = ?status.code(), "git gc --auto exited with non-zero status");
            }
            Err(e) => {
                debug!(error = %e, "git binary unavailable for periodic gc; skipping");
            }
        }
    }

    fn push(&self, remote: &str, branch: &str, force: bool) {
        // Skip pushing if HEAD is unborn (no commits yet).
        let has_head = self
            .repo
            .head()
            .ok()
            .and_then(|h| h.peel_to_commit().ok())
            .is_some();
        if !has_head {
            debug!("mirror has no commits yet; skipping push");
            return;
        }

        let refspec = if force {
            format!("+HEAD:refs/heads/{branch}")
        } else {
            format!("HEAD:refs/heads/{branch}")
        };

        match Command::new("git")
            .arg("-C")
            .arg(&self.mirror_root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["push", "--no-verify", remote, &refspec])
            .output()
        {
            Ok(output) if output.status.success() => {
                info!(remote = remote, branch = branch, "pushed mirror commits");
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                warn!(
                    remote = remote,
                    branch = branch,
                    code = ?output.status.code(),
                    stderr = %stderr.trim(),
                    "git push failed"
                );
            }
            Err(e) => {
                warn!(
                    remote = remote,
                    branch = branch,
                    error = %e,
                    "failed to invoke git push"
                );
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct MirrorStatus {
    pub mirror_dir: PathBuf,
    pub is_running: bool,
    pub head_oid: Option<String>,
    pub head_timestamp: Option<i64>,
    pub head_message: Option<String>,
    pub tracked_files: usize,
    pub git_dir_bytes: u64,
}

fn ensure_internal_excludes(repo: &Repository) -> Result<()> {
    let info_dir = repo.path().join("info");
    fs::create_dir_all(&info_dir).map_err(|e| Error::io(&info_dir, e))?;
    let exclude_path = info_dir.join("exclude");

    let existing = fs::read_to_string(&exclude_path).unwrap_or_default();
    if !existing.lines().any(|l| l.trim() == LOCK_FILE_NAME) {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&exclude_path)
            .map_err(|e| Error::io(&exclude_path, e))?;
        if !existing.is_empty() && !existing.ends_with('\n') {
            writeln!(f).map_err(|e| Error::io(&exclude_path, e))?;
        }
        writeln!(f, "{LOCK_FILE_NAME}").map_err(|e| Error::io(&exclude_path, e))?;
    }
    Ok(())
}

fn dir_size_bytes(dir: &Path) -> std::io::Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_dir() {
            total += dir_size_bytes(&entry.path())?;
        } else {
            total += meta.len();
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    #[test]
    fn commits_changes_suppresses_noop_and_tracks_exec_bit() {
        let tmp = TempDir::new().unwrap();
        let mirror = tmp.path().join("mirror");
        fs::create_dir_all(&mirror).unwrap();

        let mut git = Libgit2Backend::open_or_init(&mirror).unwrap();

        // Empty repo produces no commit.
        let mut empty = ChangeBatch::default();
        empty.full_reconcile = true;
        assert!(git
            .stage_and_commit(&empty, "test", "t@local")
            .unwrap()
            .is_none());

        // Add file -> commit created.
        fs::write(mirror.join("script.sh"), "#!/bin/sh\necho hi\n").unwrap();
        let mut b1 = ChangeBatch::default();
        b1.added.insert(PathBuf::from("script.sh"));
        let c1 = git
            .stage_and_commit(&b1, "test", "t@local")
            .unwrap()
            .unwrap();
        assert_eq!(c1.files_changed, 1);

        // Identical re-stage -> suppressed.
        let mut b2 = ChangeBatch::default();
        b2.modified.insert(PathBuf::from("script.sh"));
        assert!(git
            .stage_and_commit(&b2, "test", "t@local")
            .unwrap()
            .is_none());

        // chmod +x -> new commit.
        let mut perms = fs::metadata(mirror.join("script.sh"))
            .unwrap()
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(mirror.join("script.sh"), perms).unwrap();
        let c2 = git
            .stage_and_commit(&b2, "test", "t@local")
            .unwrap()
            .unwrap();
        assert_ne!(c1.oid, c2.oid);
        assert_eq!(c2.files_changed, 1);
    }
}
