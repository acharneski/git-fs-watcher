use crate::error::{Error, Result};
use crate::filter::{is_inside_nested_git_repo, is_nested_git_dir, Filter};
use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

const MOVE_COOKIE_TIMEOUT: Duration = Duration::from_millis(50);

/// Thread-safe handle used to wake, flush, or stop a running watcher loop.
#[derive(Clone, Debug)]
pub struct ControlHandle {
    inner: Arc<ControlInner>,
}

#[derive(Debug)]
struct ControlInner {
    event_fd: OwnedFd,
    stop_requested: AtomicBool,
    flush_requested: AtomicBool,
}

impl ControlHandle {
    pub fn new() -> Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(Error::io_plain(std::io::Error::last_os_error()));
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self {
            inner: Arc::new(ControlInner {
                event_fd: owned,
                stop_requested: AtomicBool::new(false),
                flush_requested: AtomicBool::new(false),
            }),
        })
    }

    pub fn request_stop(&self) {
        self.inner.stop_requested.store(true, Ordering::SeqCst);
        self.wake();
    }

    pub fn request_flush(&self) {
        self.inner.flush_requested.store(true, Ordering::SeqCst);
        self.wake();
    }

    pub fn is_stop_requested(&self) -> bool {
        self.inner.stop_requested.load(Ordering::SeqCst)
    }

    pub fn take_flush_requested(&self) -> bool {
        self.inner.flush_requested.swap(false, Ordering::SeqCst)
    }

    pub fn reset(&self) {
        self.inner.stop_requested.store(false, Ordering::SeqCst);
        self.inner.flush_requested.store(false, Ordering::SeqCst);
        self.drain();
    }

    fn raw_fd(&self) -> RawFd {
        self.inner.event_fd.as_raw_fd()
    }

    fn wake(&self) {
        let val: u64 = 1;
        let _ = unsafe {
            libc::write(
                self.inner.event_fd.as_raw_fd(),
                (&val as *const u64).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            )
        };
    }

    fn drain(&self) {
        let mut buf: u64 = 0;
        loop {
            let rc = unsafe {
                libc::read(
                    self.inner.event_fd.as_raw_fd(),
                    (&mut buf as *mut u64).cast::<libc::c_void>(),
                    std::mem::size_of::<u64>(),
                )
            };
            if rc <= 0 {
                break;
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsEvent {
    SyncPath(PathBuf),
    SyncSubtree(PathBuf),
    RemovePath(PathBuf),
    ResyncAll,
}

#[derive(Debug)]
struct PendingMove {
    rel_path: PathBuf,
    is_dir: bool,
    seen_at: Instant,
}

pub struct RecursiveWatcher {
    inotify: Inotify,
    source_root: PathBuf,
    filter: Filter,
    wd_to_path: HashMap<WatchDescriptor, PathBuf>,
    path_to_wd: HashMap<PathBuf, WatchDescriptor>,
    pending_moves: HashMap<u32, PendingMove>,
    event_buf: Vec<u8>,
}

impl RecursiveWatcher {
    pub fn new(source_root: PathBuf, filter: Filter) -> Result<Self> {
        let inotify = Inotify::init().map_err(Error::io_plain)?;
        set_nonblocking(inotify.as_raw_fd())?;

        let mut watcher = Self {
            inotify,
            source_root,
            filter,
            wd_to_path: HashMap::new(),
            path_to_wd: HashMap::new(),
            pending_moves: HashMap::new(),
            event_buf: vec![0u8; 64 * 1024],
        };
        watcher.watch_recursive(Path::new(""))?;
        Ok(watcher)
    }

    pub fn watched_dir_count(&self) -> usize {
        self.wd_to_path.len()
    }

    fn watch_mask() -> WatchMask {
        WatchMask::CLOSE_WRITE
            | WatchMask::CREATE
            | WatchMask::DELETE
            | WatchMask::MOVED_FROM
            | WatchMask::MOVED_TO
            | WatchMask::ATTRIB
            | WatchMask::DELETE_SELF
            | WatchMask::MOVE_SELF
            | WatchMask::ONLYDIR
    }

    pub fn watch_recursive(&mut self, rel_dir: &Path) -> Result<()> {
        if !rel_dir.as_os_str().is_empty()
            && (is_inside_nested_git_repo(&self.source_root, rel_dir)
                || self.filter.should_ignore(rel_dir, true))
        {
            return Ok(());
        }

        let abs_dir = if rel_dir.as_os_str().is_empty() {
            self.source_root.clone()
        } else {
            self.source_root.join(rel_dir)
        };

        self.filter.load_dir_gitignore(rel_dir);

        if !self.path_to_wd.contains_key(rel_dir) {
            match self.inotify.watches().add(&abs_dir, Self::watch_mask()) {
                Ok(wd) => {
                    self.wd_to_path.insert(wd.clone(), rel_dir.to_path_buf());
                    self.path_to_wd.insert(rel_dir.to_path_buf(), wd);
                }
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => return Ok(()),
                Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => {
                    return Err(Error::InotifyLimit(format!(
                        "failed to watch {} (increase /proc/sys/fs/inotify/max_user_watches)",
                        abs_dir.display()
                    )));
                }
                Err(e) => return Err(Error::io(&abs_dir, e)),
            }
        }

        let entries = match fs::read_dir(&abs_dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::io(&abs_dir, e)),
        };

        for entry in entries {
            let entry = entry.map_err(|e| Error::io(&abs_dir, e))?;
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

            if meta.file_type().is_dir() {
                if is_nested_git_dir(&self.source_root, &child_rel)
                    || self.filter.should_ignore(&child_rel, true)
                {
                    continue;
                }
                self.watch_recursive(&child_rel)?;
            }
        }

        Ok(())
    }

    pub fn prune_ignored_watches(&mut self) {
        let to_remove: Vec<(PathBuf, WatchDescriptor)> = self
            .path_to_wd
            .iter()
            .filter(|(p, _)| {
                !p.as_os_str().is_empty()
                    && (is_inside_nested_git_repo(&self.source_root, p)
                        || self.filter.should_ignore(p, true))
            })
            .map(|(p, wd)| (p.clone(), wd.clone()))
            .collect();

        for (p, wd) in to_remove {
            self.path_to_wd.remove(&p);
            self.wd_to_path.remove(&wd);
            let _ = self.inotify.watches().remove(wd);
        }
    }

    fn remove_watches_under(&mut self, rel_prefix: &Path) {
        let to_remove: Vec<(PathBuf, WatchDescriptor)> = self
            .path_to_wd
            .iter()
            .filter(|(p, _)| p.as_path() == rel_prefix || p.starts_with(rel_prefix))
            .map(|(p, wd)| (p.clone(), wd.clone()))
            .collect();

        for (p, wd) in to_remove {
            self.path_to_wd.remove(&p);
            self.wd_to_path.remove(&wd);
            let _ = self.inotify.watches().remove(wd);
        }
    }

    fn rename_watches_under(&mut self, old_prefix: &Path, new_prefix: &Path) {
        let affected: Vec<(PathBuf, WatchDescriptor)> = self
            .path_to_wd
            .iter()
            .filter(|(p, _)| p.as_path() == old_prefix || p.starts_with(old_prefix))
            .map(|(p, wd)| (p.clone(), wd.clone()))
            .collect();

        for (old_path, wd) in affected {
            self.path_to_wd.remove(&old_path);
            let suffix = old_path.strip_prefix(old_prefix).unwrap_or(Path::new(""));
            let new_path = if suffix.as_os_str().is_empty() {
                new_prefix.to_path_buf()
            } else {
                new_prefix.join(suffix)
            };
            self.wd_to_path.insert(wd.clone(), new_path.clone());
            self.path_to_wd.insert(new_path, wd);
        }
    }

    /// Blocks up to `timeout` waiting for either inotify events or a control wakeup.
    pub fn poll_events(
        &mut self,
        control: &ControlHandle,
        timeout: Option<Duration>,
    ) -> Result<Vec<FsEvent>> {
        let effective_timeout = if !self.pending_moves.is_empty() {
            Some(match timeout {
                Some(t) => t.min(MOVE_COOKIE_TIMEOUT),
                None => MOVE_COOKIE_TIMEOUT,
            })
        } else {
            timeout
        };

        let timeout_ms: libc::c_int = match effective_timeout {
            None => -1,
            Some(d) => d.as_millis().min(i32::MAX as u128) as libc::c_int,
        };

        let mut fds = [
            libc::pollfd {
                fd: self.inotify.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: control.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                return Ok(Vec::new());
            }
            return Err(Error::io_plain(err));
        }

        if (fds[1].revents & libc::POLLIN) != 0 {
            control.drain();
        }

        let mut out = Vec::new();
        if (fds[0].revents & libc::POLLIN) != 0 {
            self.drain_inotify(&mut out)?;
        }

        self.expire_pending_moves(&mut out);
        Ok(out)
    }

    fn drain_inotify(&mut self, out: &mut Vec<FsEvent>) -> Result<()> {
        loop {
            let raw_events: Vec<(WatchDescriptor, EventMask, u32, Option<std::ffi::OsString>)> = {
                match self.inotify.read_events(&mut self.event_buf) {
                    Ok(iter) => iter
                        .map(|ev| {
                            (
                                ev.wd,
                                ev.mask,
                                ev.cookie,
                                ev.name.map(|n| n.to_os_string()),
                            )
                        })
                        .collect(),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => return Err(Error::io_plain(e)),
                }
            };

            if raw_events.is_empty() {
                break;
            }

            for (wd, mask, cookie, name) in raw_events {
                if mask.contains(EventMask::Q_OVERFLOW) {
                    warn!("inotify event queue overflowed; scheduling full resync");
                    out.push(FsEvent::ResyncAll);
                    continue;
                }

                if mask.contains(EventMask::IGNORED) {
                    if let Some(p) = self.wd_to_path.remove(&wd) {
                        self.path_to_wd.remove(&p);
                    }
                    continue;
                }

                let Some(parent_rel) = self.wd_to_path.get(&wd).cloned() else {
                    continue;
                };

                let child_rel = match name {
                    Some(n) => {
                        if parent_rel.as_os_str().is_empty() {
                            PathBuf::from(n)
                        } else {
                            parent_rel.join(n)
                        }
                    }
                    None => parent_rel.clone(),
                };

                let is_dir = mask.contains(EventMask::ISDIR);

                // If a `.git` file or directory is created/moved into a non-root watched
                // directory, that directory has become a submodule or nested Git repository:
                // stop watching it and prune it from the mirror.
                if !parent_rel.as_os_str().is_empty()
                    && child_rel.file_name() == Some(OsStr::new(".git"))
                    && mask.intersects(EventMask::CREATE | EventMask::MOVED_TO)
                {
                    debug!(
                        path = %parent_rel.display(),
                        "detected nested .git; detaching watches and pruning from mirror"
                    );
                    self.remove_watches_under(&parent_rel);
                    out.push(FsEvent::RemovePath(parent_rel));
                    continue;
                }

                // Detect changes to `.gitmodules` at the root so submodule exclusions stay
                // in sync dynamically while monitoring.
                if !is_dir
                    && parent_rel.as_os_str().is_empty()
                    && child_rel == Path::new(".gitmodules")
                    && mask.intersects(
                        EventMask::CREATE
                            | EventMask::CLOSE_WRITE
                            | EventMask::DELETE
                            | EventMask::MOVED_FROM
                            | EventMask::MOVED_TO,
                    )
                {
                    if mask.contains(EventMask::MOVED_TO) {
                        if let Some(pm) = self.pending_moves.remove(&cookie) {
                            out.push(FsEvent::RemovePath(pm.rel_path));
                        }
                    }
                    debug!("detected .gitmodules change; reloading submodule paths");
                    self.filter.reload_submodules();
                    self.prune_ignored_watches();
                    if !out.contains(&FsEvent::ResyncAll) {
                        out.push(FsEvent::ResyncAll);
                    }
                    continue;
                }

                // Detect changes to `.gitignore` files so ignore rules, watches, and mirror
                // stay in sync dynamically while monitoring.
                if !is_dir
                    && self.filter.respects_gitignore()
                    && child_rel.file_name() == Some(OsStr::new(".gitignore"))
                {
                    if mask.contains(EventMask::MOVED_TO) {
                        if let Some(pm) = self.pending_moves.remove(&cookie) {
                            out.push(FsEvent::RemovePath(pm.rel_path));
                        }
                    }
                    let parent_ignored = !parent_rel.as_os_str().is_empty()
                        && self.filter.should_ignore(&parent_rel, true);
                    if !parent_ignored
                        && mask.intersects(
                            EventMask::CREATE
                                | EventMask::CLOSE_WRITE
                                | EventMask::DELETE
                                | EventMask::MOVED_FROM
                                | EventMask::MOVED_TO,
                        )
                    {
                        debug!(path = %child_rel.display(), "detected .gitignore change; reloading rules");
                        self.filter.reload_gitignore();
                        self.prune_ignored_watches();
                        if !out.contains(&FsEvent::ResyncAll) {
                            out.push(FsEvent::ResyncAll);
                        }
                    }
                    continue;
                }

                if mask.contains(EventMask::MOVED_FROM) {
                    if !self.filter.should_ignore(&child_rel, is_dir) {
                        self.pending_moves.insert(
                            cookie,
                            PendingMove {
                                rel_path: child_rel,
                                is_dir,
                                seen_at: Instant::now(),
                            },
                        );
                    }
                    continue;
                }

                if mask.contains(EventMask::MOVED_TO) {
                    let prev = self.pending_moves.remove(&cookie);
                    if let Some(pm) = prev {
                        // Internal rename/move within source tree.
                        out.push(FsEvent::RemovePath(pm.rel_path.clone()));
                        if self.filter.should_ignore(&child_rel, is_dir) {
                            if pm.is_dir {
                                self.remove_watches_under(&pm.rel_path);
                            }
                            continue;
                        }
                        if is_dir {
                            self.rename_watches_under(&pm.rel_path, &child_rel);
                            self.watch_recursive(&child_rel)?;
                            out.push(FsEvent::SyncSubtree(child_rel));
                        } else {
                            out.push(FsEvent::SyncPath(child_rel));
                        }
                    } else {
                        // Moved into watched tree from outside.
                        if self.filter.should_ignore(&child_rel, is_dir) {
                            continue;
                        }
                        if is_dir {
                            self.watch_recursive(&child_rel)?;
                            out.push(FsEvent::SyncSubtree(child_rel));
                        } else {
                            out.push(FsEvent::SyncPath(child_rel));
                        }
                    }
                    continue;
                }

                if self.filter.should_ignore(&child_rel, is_dir) {
                    continue;
                }

                if mask.contains(EventMask::CREATE) {
                    if is_dir {
                        // Attach watch FIRST, then sync subtree to avoid missing races.
                        self.watch_recursive(&child_rel)?;
                        out.push(FsEvent::SyncSubtree(child_rel));
                    } else {
                        out.push(FsEvent::SyncPath(child_rel));
                    }
                } else if mask.contains(EventMask::DELETE) {
                    if is_dir {
                        self.remove_watches_under(&child_rel);
                    }
                    out.push(FsEvent::RemovePath(child_rel));
                } else if mask.contains(EventMask::CLOSE_WRITE)
                    || mask.contains(EventMask::ATTRIB)
                {
                    if !is_dir {
                        out.push(FsEvent::SyncPath(child_rel));
                    }
                } else if mask.contains(EventMask::DELETE_SELF)
                    || mask.contains(EventMask::MOVE_SELF)
                {
                    debug!(path = %parent_rel.display(), "watched directory moved or deleted");
                }
            }
        }
        Ok(())
    }

    fn expire_pending_moves(&mut self, out: &mut Vec<FsEvent>) {
        let now = Instant::now();
        let expired: Vec<u32> = self
            .pending_moves
            .iter()
            .filter(|(_, pm)| now.duration_since(pm.seen_at) >= MOVE_COOKIE_TIMEOUT)
            .map(|(cookie, _)| *cookie)
            .collect();

        for cookie in expired {
            if let Some(pm) = self.pending_moves.remove(&cookie) {
                if pm.is_dir {
                    self.remove_watches_under(&pm.rel_path);
                }
                out.push(FsEvent::RemovePath(pm.rel_path));
            }
        }
    }
}

fn set_nonblocking(fd: RawFd) -> Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(Error::io_plain(std::io::Error::last_os_error()));
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(Error::io_plain(std::io::Error::last_os_error()));
    }
    Ok(())
}
