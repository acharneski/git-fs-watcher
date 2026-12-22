use crate::config::Config;
use crate::error::{Error, Result};
use crate::filter::Filter;
use crate::git::{ChangeBatch, CommitInfo, GitBackend, Libgit2Backend};
use crate::lock::MirrorLock;
use crate::mirror::{ChangeKind, MirrorEngine};
use crate::scheduler::BatchScheduler;
use crate::watcher::{ControlHandle, FsEvent, RecursiveWatcher};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, error, info};

#[derive(Default, Clone)]
pub struct Callbacks {
    pub on_commit: Option<Arc<dyn Fn(&CommitInfo) + Send + Sync>>,
    pub on_error: Option<Arc<dyn Fn(&Error) + Send + Sync>>,
}

pub struct Watcher {
    config: Config,
    control: ControlHandle,
    callbacks: Callbacks,
}

impl Watcher {
    pub fn new(mut config: Config) -> Result<Self> {
        config.validate_and_prepare()?;
        let _ = Filter::new(&config.exclude_globs, config.max_file_size_bytes)?;
        let control = ControlHandle::new()?;
        Ok(Self {
            config,
            control,
            callbacks: Callbacks::default(),
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn control(&self) -> ControlHandle {
        self.control.clone()
    }

    pub fn set_callbacks(&mut self, callbacks: Callbacks) {
        self.callbacks = callbacks;
    }

    /// Performs a single one-shot full reconciliation and commits if anything changed.
    pub fn sync_once(mut config: Config) -> Result<Option<CommitInfo>> {
        config.validate_and_prepare()?;
        let filter = Filter::with_source_root(
            &config.source_dir,
            &config.exclude_globs,
            config.max_file_size_bytes,
            config.respect_gitignore,
        )?;
        let _lock = MirrorLock::acquire(&config.mirror_dir)?;
        let mirror =
            MirrorEngine::new(config.source_dir.clone(), config.mirror_dir.clone(), filter);
        let mut git = Libgit2Backend::open_or_init(&config.mirror_dir)?;

        let report = mirror.full_sync()?;
        let mut batch = ChangeBatch {
            full_reconcile: true,
            ..Default::default()
        };
        batch.added.extend(report.added);
        batch.modified.extend(report.modified);
        batch.deleted.extend(report.deleted);

        let info = git.stage_and_commit(&batch, &config.author_name, &config.author_email)?;
        if info.is_some() {
            if let (Some(remote), Some(branch)) = (&config.push_remote, &config.push_branch) {
                git.push(remote, branch, config.push_force);
            }
            git.maybe_gc(config.gc_every_n_commits);
        }
        Ok(info)
    }

    /// Runs the synchronous monitoring loop on the current thread until
    /// `control().request_stop()` is invoked.
    pub fn run_blocking(&mut self) -> Result<()> {
        self.control.reset();

        let filter = Filter::with_source_root(
            &self.config.source_dir,
            &self.config.exclude_globs,
            self.config.max_file_size_bytes,
            self.config.respect_gitignore,
        )?;
        let _lock = MirrorLock::acquire(&self.config.mirror_dir)?;
        let mirror = MirrorEngine::new(
            self.config.source_dir.clone(),
            self.config.mirror_dir.clone(),
            filter.clone(),
        );
        let mut git = Libgit2Backend::open_or_init(&self.config.mirror_dir)?;

        // Attach recursive inotify watches BEFORE initial full_sync so no edits slip through.
        let mut fs_watcher = RecursiveWatcher::new(self.config.source_dir.clone(), filter)?;
        info!(
            source = %self.config.source_dir.display(),
            mirror = %self.config.mirror_dir.display(),
            watched_dirs = fs_watcher.watched_dir_count(),
            debounce_ms = self.config.debounce_ms,
            max_wait_ms = self.config.max_wait_ms,
            "started git-fs-watcher monitor"
        );

        // Initial full reconciliation + commit.
        let init_report = mirror.full_sync()?;
        let mut init_batch = ChangeBatch {
            full_reconcile: true,
            ..Default::default()
        };
        init_batch.added.extend(init_report.added);
        init_batch.modified.extend(init_report.modified);
        init_batch.deleted.extend(init_report.deleted);
        let init_committed = self.commit_batch(&mut git, &init_batch)?;
        if !init_committed {
            self.push_if_configured(&git);
        }

        let mut scheduler = BatchScheduler::new(
            Duration::from_millis(self.config.debounce_ms),
            Duration::from_millis(self.config.max_wait_ms),
            Duration::from_millis(self.config.min_interval_ms),
        );

        while !self.control.is_stop_requested() {
            let now = Instant::now();
            let timeout = scheduler.time_until_deadline(now);

            let events = match fs_watcher.poll_events(&self.control, timeout) {
                Ok(ev) => ev,
                Err(err) => {
                    self.emit_error(&err);
                    return Err(err);
                }
            };

            let now = Instant::now();
            for event in events {
                match self.apply_fs_event(&mirror, &mut fs_watcher, &mut scheduler, event, now) {
                    Ok(()) => {}
                    Err(err) => {
                        error!(error = %err, "error applying filesystem event");
                        self.emit_error(&err);
                    }
                }
            }

            let flush_now = self.control.take_flush_requested();
            if (flush_now && scheduler.has_pending()) || scheduler.is_due(now) {
                if let Some(batch) = scheduler.take_batch(now) {
                    if let Err(err) = self.commit_batch(&mut git, &batch) {
                        error!(error = %err, "error committing batch");
                        self.emit_error(&err);
                    }
                }
            }
        }

        if self.config.flush_on_stop && scheduler.has_pending() {
            info!("flushing pending changes before shutdown");
            if let Some(batch) = scheduler.take_batch(Instant::now()) {
                if let Err(err) = self.commit_batch(&mut git, &batch) {
                    error!(error = %err, "error during shutdown flush commit");
                    self.emit_error(&err);
                }
            }
        }

        info!("git-fs-watcher stopped cleanly");
        Ok(())
    }

    fn apply_fs_event(
        &self,
        mirror: &MirrorEngine,
        fs_watcher: &mut RecursiveWatcher,
        scheduler: &mut BatchScheduler,
        event: FsEvent,
        now: Instant,
    ) -> Result<()> {
        match event {
            FsEvent::SyncPath(rel) => {
                debug!(path = %rel.display(), "syncing changed path");
                for (p, kind) in mirror.sync_path(&rel)? {
                    scheduler.record_change(p, kind, now);
                }
            }
            FsEvent::SyncSubtree(rel_dir) => {
                debug!(path = %rel_dir.display(), "syncing directory subtree");
                for (p, kind) in mirror.sync_subtree(&rel_dir)? {
                    scheduler.record_change(p, kind, now);
                }
            }
            FsEvent::RemovePath(rel) => {
                debug!(path = %rel.display(), "removing deleted path from mirror");
                for p in mirror.remove_path(&rel)? {
                    scheduler.record_change(p, ChangeKind::Deleted, now);
                }
            }
            FsEvent::ResyncAll => {
                info!("running full resync");
                mirror.filter().reload_submodules();
                mirror.filter().reload_gitignore();
                fs_watcher.prune_ignored_watches();
                fs_watcher.watch_recursive(std::path::Path::new(""))?;
                let report = mirror.full_sync()?;
                for p in report.added {
                    scheduler.record_change(p, ChangeKind::Added, now);
                }
                for p in report.modified {
                    scheduler.record_change(p, ChangeKind::Modified, now);
                }
                for p in report.deleted {
                    scheduler.record_change(p, ChangeKind::Deleted, now);
                }
                scheduler.mark_full_reconcile(now);
            }
        }
        Ok(())
    }

    fn commit_batch(&self, git: &mut Libgit2Backend, batch: &ChangeBatch) -> Result<bool> {
        if batch.is_empty() {
            return Ok(false);
        }
        if let Some(info) =
            git.stage_and_commit(batch, &self.config.author_name, &self.config.author_email)?
        {
            info!(
                oid = %info.oid,
                files = info.files_changed,
                message = %info.message,
                "committed mirror snapshot"
            );
            if let Some(cb) = &self.callbacks.on_commit {
                cb(&info);
            }
            self.push_if_configured(git);
            git.maybe_gc(self.config.gc_every_n_commits);
            return Ok(true);
        }
        Ok(false)
    }

    fn push_if_configured(&self, git: &Libgit2Backend) {
        if let (Some(remote), Some(branch)) = (&self.config.push_remote, &self.config.push_branch) {
            git.push(remote, branch, self.config.push_force);
        }
    }

    fn emit_error(&self, err: &Error) {
        if let Some(cb) = &self.callbacks.on_error {
            cb(err);
        }
    }
}
