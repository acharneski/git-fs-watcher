use crate::error::{Error, Result};
use crate::filter::{is_inside_nested_git_repo, is_nested_git_dir, Filter, LOCK_FILE_NAME};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Component, Path, PathBuf};
use tracing::{debug, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Default, Clone)]
pub struct SyncReport {
    pub added: Vec<PathBuf>,
    pub modified: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
    pub skipped_large: usize,
}

impl SyncReport {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct MirrorEngine {
    source_root: PathBuf,
    mirror_root: PathBuf,
    filter: Filter,
}

impl MirrorEngine {
    pub fn new(source_root: PathBuf, mirror_root: PathBuf, filter: Filter) -> Self {
        Self {
            source_root,
            mirror_root,
            filter,
        }
    }

    pub fn source_root(&self) -> &Path {
        &self.source_root
    }

    pub fn mirror_root(&self) -> &Path {
        &self.mirror_root
    }

    pub fn filter(&self) -> &Filter {
        &self.filter
    }

    /// Synchronizes a single relative path from `source_root` to `mirror_root`.
    /// Returns the list of `(relative_path, ChangeKind)` effects for Git staging.
    pub fn sync_path(&self, rel: &Path) -> Result<Vec<(PathBuf, ChangeKind)>> {
        if rel.as_os_str().is_empty() || is_protected_mirror_path(rel) {
            return Ok(Vec::new());
        }

        let src = self.source_root.join(rel);
        let dst = self.mirror_root.join(rel);

        let src_meta = match fs::symlink_metadata(&src) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let removed = self.remove_path(rel)?;
                return Ok(removed
                    .into_iter()
                    .map(|p| (p, ChangeKind::Deleted))
                    .collect());
            }
            Err(e) => return Err(Error::io(&src, e)),
        };

        let ft = src_meta.file_type();
        if is_inside_nested_git_repo(&self.source_root, rel)
            || self.filter.should_ignore(rel, ft.is_dir())
        {
            // If it previously existed in mirror (e.g., before a rule change), prune it.
            let removed = self.remove_path(rel)?;
            return Ok(removed
                .into_iter()
                .map(|p| (p, ChangeKind::Deleted))
                .collect());
        }
        if ft.is_dir() {
            self.ensure_mirror_dir(&dst)?;
            return Ok(Vec::new());
        }

        if ft.is_symlink() {
            let target = fs::read_link(&src).map_err(|e| Error::io(&src, e))?;
            if let Ok(dst_meta) = fs::symlink_metadata(&dst) {
                if dst_meta.file_type().is_symlink() {
                    if let Ok(existing) = fs::read_link(&dst) {
                        if existing == target {
                            return Ok(Vec::new());
                        }
                    }
                }
                remove_entry(&dst)?;
                ensure_parent_dir(&dst)?;
                symlink(&target, &dst).map_err(|e| Error::io(&dst, e))?;
                return Ok(vec![(rel.to_path_buf(), ChangeKind::Modified)]);
            }
            ensure_parent_dir(&dst)?;
            symlink(&target, &dst).map_err(|e| Error::io(&dst, e))?;
            return Ok(vec![(rel.to_path_buf(), ChangeKind::Added)]);
        }

        if ft.is_file() {
            if self.filter.exceeds_size_limit(src_meta.len()) {
                warn!(
                    path = %rel.display(),
                    size_bytes = src_meta.len(),
                    limit_bytes = self.filter.max_file_size_bytes(),
                    "skipping file exceeding max_file_size_bytes"
                );
                let removed = self.remove_path(rel)?;
                return Ok(removed
                    .into_iter()
                    .map(|p| (p, ChangeKind::Deleted))
                    .collect());
            }

            match fs::symlink_metadata(&dst) {
                Ok(dst_meta) => {
                    if dst_meta.is_file()
                        && dst_meta.dev() == src_meta.dev()
                        && dst_meta.ino() == src_meta.ino()
                    {
                        // Shared inode: in-place write or chmod is already reflected in mirror.
                        return Ok(vec![(rel.to_path_buf(), ChangeKind::Modified)]);
                    }
                    // Stale inode (e.g. atomic save-by-rename) or type changed.
                    remove_entry(&dst)?;
                    ensure_parent_dir(&dst)?;
                    self.hard_link_file(&src, &dst)?;
                    return Ok(vec![(rel.to_path_buf(), ChangeKind::Modified)]);
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    ensure_parent_dir(&dst)?;
                    self.hard_link_file(&src, &dst)?;
                    return Ok(vec![(rel.to_path_buf(), ChangeKind::Added)]);
                }
                Err(e) => return Err(Error::io(&dst, e)),
            }
        }

        debug!(path = %rel.display(), "skipping special non-regular filesystem entry");
        Ok(Vec::new())
    }

    /// Recursively syncs a directory subtree from `source_root` to `mirror_root`.
    pub fn sync_subtree(&self, rel_dir: &Path) -> Result<Vec<(PathBuf, ChangeKind)>> {
        if !rel_dir.as_os_str().is_empty()
            && (is_inside_nested_git_repo(&self.source_root, rel_dir)
                || self.filter.should_ignore(rel_dir, true))
        {
            return Ok(Vec::new());
        }
        self.filter.load_dir_gitignore(rel_dir);
        let mut changes = Vec::new();
        let src_dir = if rel_dir.as_os_str().is_empty() {
            self.source_root.clone()
        } else {
            self.source_root.join(rel_dir)
        };
        let dst_dir = if rel_dir.as_os_str().is_empty() {
            self.mirror_root.clone()
        } else {
            self.mirror_root.join(rel_dir)
        };

        let entries = match fs::read_dir(&src_dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(changes),
            Err(e) => return Err(Error::io(&src_dir, e)),
        };

        self.ensure_mirror_dir(&dst_dir)?;

        for entry in entries {
            let entry = entry.map_err(|e| Error::io(&src_dir, e))?;
            let name = entry.file_name();
            let child_rel = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                rel_dir.join(&name)
            };

            let meta = match fs::symlink_metadata(entry.path()) {
                Ok(m) => m,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::io(entry.path(), e)),
            };

            let is_dir = meta.file_type().is_dir();
            if (is_dir && is_nested_git_dir(&self.source_root, &child_rel))
                || self.filter.should_ignore(&child_rel, is_dir)
            {
                continue;
            }

            if is_dir {
                changes.extend(self.sync_subtree(&child_rel)?);
            } else {
                changes.extend(self.sync_path(&child_rel)?);
            }
        }

        Ok(changes)
    }

    /// Removes a file, symlink, or directory subtree from `mirror_root`.
    /// Returns the relative paths of all removed files/symlinks (for Git index removal).
    pub fn remove_path(&self, rel: &Path) -> Result<Vec<PathBuf>> {
        if rel.as_os_str().is_empty() || is_protected_mirror_path(rel) {
            return Ok(Vec::new());
        }
        let dst = self.mirror_root.join(rel);
        let meta = match fs::symlink_metadata(&dst) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::io(&dst, e)),
        };

        if meta.file_type().is_dir() {
            let mut removed_files = Vec::new();
            collect_mirror_files(&dst, rel, &mut removed_files)?;
            fs::remove_dir_all(&dst).map_err(|e| Error::io(&dst, e))?;
            Ok(removed_files)
        } else {
            fs::remove_file(&dst).map_err(|e| Error::io(&dst, e))?;
            Ok(vec![rel.to_path_buf()])
        }
    }

    /// Full reconciliation between `source_root` and `mirror_root`.
    /// Adds/re-links all live files from source and prunes stale files/dirs in mirror.
    pub fn full_sync(&self) -> Result<SyncReport> {
        let mut report = SyncReport::default();
        let mut live_paths: HashSet<PathBuf> = HashSet::new();

        self.walk_source_sync(Path::new(""), &mut live_paths, &mut report)?;
        self.prune_mirror(Path::new(""), &live_paths, &mut report)?;

        Ok(report)
    }

    fn walk_source_sync(
        &self,
        rel_dir: &Path,
        live_paths: &mut HashSet<PathBuf>,
        report: &mut SyncReport,
    ) -> Result<()> {
        let src_dir = if rel_dir.as_os_str().is_empty() {
            self.source_root.clone()
        } else {
            self.source_root.join(rel_dir)
        };

        let entries = match fs::read_dir(&src_dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::io(&src_dir, e)),
        };

        for entry in entries {
            let entry = entry.map_err(|e| Error::io(&src_dir, e))?;
            let child_rel = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(entry.file_name())
            } else {
                rel_dir.join(entry.file_name())
            };

            let meta = match fs::symlink_metadata(entry.path()) {
                Ok(m) => m,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::io(entry.path(), e)),
            };

            let ft = meta.file_type();
            if (ft.is_dir() && is_nested_git_dir(&self.source_root, &child_rel))
                || self.filter.should_ignore(&child_rel, ft.is_dir())
            {
                continue;
            }
            if ft.is_dir() {
                live_paths.insert(child_rel.clone());
                self.ensure_mirror_dir(&self.mirror_root.join(&child_rel))?;
                self.walk_source_sync(&child_rel, live_paths, report)?;
            } else if ft.is_file() {
                if self.filter.exceeds_size_limit(meta.len()) {
                    warn!(
                        path = %child_rel.display(),
                        size_bytes = meta.len(),
                        limit_bytes = self.filter.max_file_size_bytes(),
                        "skipping file exceeding max_file_size_bytes"
                    );
                    report.skipped_large += 1;
                    continue;
                }
                live_paths.insert(child_rel.clone());
                for (p, kind) in self.sync_path(&child_rel)? {
                    match kind {
                        ChangeKind::Added => report.added.push(p),
                        ChangeKind::Modified => report.modified.push(p),
                        ChangeKind::Deleted => report.deleted.push(p),
                    }
                }
            } else if ft.is_symlink() {
                live_paths.insert(child_rel.clone());
                for (p, kind) in self.sync_path(&child_rel)? {
                    match kind {
                        ChangeKind::Added => report.added.push(p),
                        ChangeKind::Modified => report.modified.push(p),
                        ChangeKind::Deleted => report.deleted.push(p),
                    }
                }
            } else {
                debug!(path = %child_rel.display(), "skipping special file during full_sync");
            }
        }

        Ok(())
    }

    fn prune_mirror(
        &self,
        rel_dir: &Path,
        live_paths: &HashSet<PathBuf>,
        report: &mut SyncReport,
    ) -> Result<()> {
        let dst_dir = if rel_dir.as_os_str().is_empty() {
            self.mirror_root.clone()
        } else {
            self.mirror_root.join(rel_dir)
        };

        let entries = match fs::read_dir(&dst_dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::io(&dst_dir, e)),
        };

        for entry in entries {
            let entry = entry.map_err(|e| Error::io(&dst_dir, e))?;
            let child_rel = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(entry.file_name())
            } else {
                rel_dir.join(entry.file_name())
            };

            if is_protected_mirror_path(&child_rel) {
                continue;
            }

            if !live_paths.contains(&child_rel) {
                let removed = self.remove_path(&child_rel)?;
                report.deleted.extend(removed);
                continue;
            }

            let meta = match fs::symlink_metadata(entry.path()) {
                Ok(m) => m,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::io(entry.path(), e)),
            };

            if meta.file_type().is_dir() {
                self.prune_mirror(&child_rel, live_paths, report)?;
            }
        }

        Ok(())
    }

    fn ensure_mirror_dir(&self, dst: &Path) -> Result<()> {
        match fs::symlink_metadata(dst) {
            Ok(meta) if meta.file_type().is_dir() => Ok(()),
            Ok(_) => {
                remove_entry(dst)?;
                fs::create_dir_all(dst).map_err(|e| Error::io(dst, e))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                fs::create_dir_all(dst).map_err(|e| Error::io(dst, e))
            }
            Err(e) => Err(Error::io(dst, e)),
        }
    }

    fn hard_link_file(&self, src: &Path, dst: &Path) -> Result<()> {
        match fs::hard_link(src, dst) {
            Ok(()) => Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => Err(Error::CrossDevice {
                source_dir: self.source_root.clone(),
                mirror_dir: self.mirror_root.clone(),
            }),
            Err(e) => Err(Error::io(dst, e)),
        }
    }
}

fn is_protected_mirror_path(rel: &Path) -> bool {
    match rel.components().next() {
        Some(Component::Normal(name)) => {
            name == OsStr::new(".git") || name == OsStr::new(LOCK_FILE_NAME)
        }
        _ => false,
    }
}

fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
    }
    Ok(())
}

fn remove_entry(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io(path, e)),
    };
    if meta.file_type().is_dir() {
        fs::remove_dir_all(path).map_err(|e| Error::io(path, e))
    } else {
        fs::remove_file(path).map_err(|e| Error::io(path, e))
    }
}

fn collect_mirror_files(abs_dir: &Path, rel_dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(abs_dir).map_err(|e| Error::io(abs_dir, e))? {
        let entry = entry.map_err(|e| Error::io(abs_dir, e))?;
        let child_rel = rel_dir.join(entry.file_name());
        let meta = fs::symlink_metadata(entry.path()).map_err(|e| Error::io(entry.path(), e))?;
        if meta.file_type().is_dir() {
            collect_mirror_files(&entry.path(), &child_rel, out)?;
        } else {
            out.push(child_rel);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn hardlink_sync_and_atomic_rename() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();

        fs::write(src.join("a.txt"), "hello").unwrap();
        fs::create_dir_all(src.join(".git")).unwrap();
        fs::write(src.join(".git/HEAD"), "ref: refs/heads/main").unwrap();
        fs::write(src.join(".gitignore"), "*.log\n").unwrap();

        let filter = Filter::new(&[], 5 * 1024 * 1024).unwrap();
        let engine = MirrorEngine::new(src.clone(), dst.clone(), filter);

        let report = engine.full_sync().unwrap();
        assert_eq!(report.added, vec![PathBuf::from("a.txt")]);
        assert!(!dst.join(".git").exists());
        assert!(!dst.join(".gitignore").exists());

        let src_ino = fs::metadata(src.join("a.txt")).unwrap().ino();
        let dst_ino = fs::metadata(dst.join("a.txt")).unwrap().ino();
        assert_eq!(src_ino, dst_ino, "mirrored file should share inode");

        // Atomic save-by-rename creates a new inode in source.
        fs::write(src.join("a.txt.tmp"), "updated").unwrap();
        fs::rename(src.join("a.txt.tmp"), src.join("a.txt")).unwrap();

        let new_src_ino = fs::metadata(src.join("a.txt")).unwrap().ino();
        assert_ne!(new_src_ino, dst_ino);

        let changes = engine.sync_path(Path::new("a.txt")).unwrap();
        assert_eq!(
            changes,
            vec![(PathBuf::from("a.txt"), ChangeKind::Modified)]
        );
        assert_eq!(fs::metadata(dst.join("a.txt")).unwrap().ino(), new_src_ino);
        assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "updated");
    }

    #[test]
    fn skips_large_files_and_prunes_if_grown() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();

        fs::write(src.join("small.bin"), vec![0u8; 50]).unwrap();
        fs::write(src.join("big.bin"), vec![0u8; 200]).unwrap();

        let filter = Filter::new(&[], 100).unwrap();
        let engine = MirrorEngine::new(src.clone(), dst.clone(), filter);

        let report = engine.full_sync().unwrap();
        assert_eq!(report.skipped_large, 1);
        assert!(dst.join("small.bin").exists());
        assert!(!dst.join("big.bin").exists());

        // Grow small.bin past the limit; sync_path should remove it from mirror.
        fs::write(src.join("small.bin"), vec![1u8; 150]).unwrap();
        let changes = engine.sync_path(Path::new("small.bin")).unwrap();
        assert_eq!(
            changes,
            vec![(PathBuf::from("small.bin"), ChangeKind::Deleted)]
        );
        assert!(!dst.join("small.bin").exists());
    }
}
