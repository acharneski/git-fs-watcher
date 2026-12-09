pub mod libgit2;

use crate::error::Result;
use std::collections::BTreeSet;
use std::path::PathBuf;

pub use libgit2::{Libgit2Backend, MirrorStatus};

#[derive(Debug, Default, Clone)]
pub struct ChangeBatch {
    pub added: BTreeSet<PathBuf>,
    pub modified: BTreeSet<PathBuf>,
    pub deleted: BTreeSet<PathBuf>,
    pub full_reconcile: bool,
}

impl ChangeBatch {
    pub fn is_empty(&self) -> bool {
        !self.full_reconcile
            && self.added.is_empty()
            && self.modified.is_empty()
            && self.deleted.is_empty()
    }

    pub fn total_paths(&self) -> usize {
        self.added.len() + self.modified.len() + self.deleted.len()
    }

    pub fn format_commit_message(&self) -> String {
        let mut parts = Vec::new();
        if !self.added.is_empty() {
            parts.push(format!("+{}", self.added.len()));
        }
        if !self.modified.is_empty() {
            parts.push(format!("~{}", self.modified.len()));
        }
        if !self.deleted.is_empty() {
            parts.push(format!("-{}", self.deleted.len()));
        }

        let summary = if parts.is_empty() {
            "sync".to_string()
        } else {
            parts.join(" ")
        };

        let sample: Vec<String> = self
            .added
            .iter()
            .chain(self.modified.iter())
            .chain(self.deleted.iter())
            .take(5)
            .map(|p| p.display().to_string())
            .collect();

        if sample.is_empty() {
            format!("auto: {summary}")
        } else {
            let total = self.total_paths();
            let suffix = if total > sample.len() {
                format!(", +{} more", total - sample.len())
            } else {
                String::new()
            };
            format!("auto: {summary} ({}{suffix})", sample.join(", "))
        }
    }
}

#[derive(Debug, Clone)]
pub struct CommitInfo {
    pub oid: String,
    pub files_changed: usize,
    pub message: String,
}

pub trait GitBackend: Send {
    fn stage_and_commit(
        &mut self,
        batch: &ChangeBatch,
        author_name: &str,
        author_email: &str,
    ) -> Result<Option<CommitInfo>>;

    fn maybe_gc(&mut self, gc_every_n_commits: u64);

    fn push(&self, remote: &str, branch: &str, force: bool);
}
