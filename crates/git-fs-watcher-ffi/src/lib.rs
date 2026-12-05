use git_fs_watcher_core::config::{
    DEFAULT_DEBOUNCE_MS, DEFAULT_MAX_FILE_SIZE_BYTES, DEFAULT_MAX_WAIT_MS, DEFAULT_MIN_INTERVAL_MS,
};
use git_fs_watcher_core::{Callbacks, Config, ControlHandle, Error, Watcher};
use std::cell::RefCell;
use std::ffi::{c_char, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

static VERSION_CSTR: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();

fn set_last_error(msg: impl Into<String>) {
    let s = msg.into().replace('\0', " ");
    let cstr = CString::new(s).unwrap_or_else(|_| CString::new("error").unwrap());
    LAST_ERROR.with(|cell| {
        *cell.borrow_mut() = Some(cstr);
    });
}

fn clear_last_error() {
    LAST_ERROR.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

#[repr(C)]
#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GfwStatus {
    GFW_OK = 0,
    GFW_ERR_INVALID_ARG = 1,
    GFW_ERR_IO = 2,
    GFW_ERR_CROSS_DEVICE = 3,
    GFW_ERR_GIT = 4,
    GFW_ERR_INOTIFY_LIMIT = 5,
    GFW_ERR_ALREADY_RUNNING = 6,
    GFW_ERR_INTERNAL = 255,
}

fn map_error(err: &Error) -> GfwStatus {
    set_last_error(err.to_string());
    match err {
        Error::InvalidConfig(_) | Error::NestedPaths { .. } | Error::Glob(_) => {
            GfwStatus::GFW_ERR_INVALID_ARG
        }
        Error::CrossDevice { .. } => GfwStatus::GFW_ERR_CROSS_DEVICE,
        Error::Io { .. } => GfwStatus::GFW_ERR_IO,
        Error::Git(_) => GfwStatus::GFW_ERR_GIT,
        Error::InotifyLimit(_) => GfwStatus::GFW_ERR_INOTIFY_LIMIT,
        Error::AlreadyRunning(_) => GfwStatus::GFW_ERR_ALREADY_RUNNING,
        Error::Other(_) => GfwStatus::GFW_ERR_INTERNAL,
    }
}

#[repr(C)]
pub struct GfwConfig {
    pub source_dir: *const c_char,
    pub mirror_dir: *const c_char,
    pub debounce_ms: u64,
    pub max_wait_ms: u64,
    pub min_interval_ms: u64,
    /// Maximum file size in bytes (default 5 MiB; 0 = unlimited).
    pub max_file_size_bytes: u64,
    pub exclude_globs: *const *const c_char,
    pub exclude_globs_len: usize,
    pub author_name: *const c_char,
    pub author_email: *const c_char,
    pub flush_on_stop: bool,
}

pub type GfwCommitCallback =
    Option<extern "C" fn(commit_oid: *const c_char, files_changed: usize, user_data: *mut c_void)>;

pub type GfwErrorCallback =
    Option<extern "C" fn(code: GfwStatus, message: *const c_char, user_data: *mut c_void)>;

struct SendPtr(*mut c_void);
unsafe impl Send for SendPtr {}
unsafe impl Sync for SendPtr {}

enum WatcherState {
    Idle(Option<Watcher>),
    Running(JoinHandle<git_fs_watcher_core::Result<Watcher>>),
}

pub struct GfwWatcher {
    state: Mutex<WatcherState>,
    control: ControlHandle,
}

fn ffi_guard<F>(f: F) -> GfwStatus
where
    F: FnOnce() -> GfwStatus,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(status) => status,
        Err(_) => {
            set_last_error("internal panic caught at FFI boundary");
            GfwStatus::GFW_ERR_INTERNAL
        }
    }
}

unsafe fn cstr_to_string(ptr: *const c_char, field: &str) -> Result<String, GfwStatus> {
    if ptr.is_null() {
        set_last_error(format!("{field} must not be NULL"));
        return Err(GfwStatus::GFW_ERR_INVALID_ARG);
    }
    match CStr::from_ptr(ptr).to_str() {
        Ok(s) => Ok(s.to_owned()),
        Err(_) => {
            set_last_error(format!("{field} is not valid UTF-8"));
            Err(GfwStatus::GFW_ERR_INVALID_ARG)
        }
    }
}

/// Returns a `GfwConfig` populated with library defaults.
#[no_mangle]
pub extern "C" fn gfw_config_default() -> GfwConfig {
    GfwConfig {
        source_dir: ptr::null(),
        mirror_dir: ptr::null(),
        debounce_ms: DEFAULT_DEBOUNCE_MS,
        max_wait_ms: DEFAULT_MAX_WAIT_MS,
        min_interval_ms: DEFAULT_MIN_INTERVAL_MS,
        max_file_size_bytes: DEFAULT_MAX_FILE_SIZE_BYTES,
        exclude_globs: ptr::null(),
        exclude_globs_len: 0,
        author_name: ptr::null(),
        author_email: ptr::null(),
        flush_on_stop: true,
    }
}

/// Creates a new watcher instance from `config`.
#[no_mangle]
pub unsafe extern "C" fn gfw_watcher_create(
    config: *const GfwConfig,
    out_watcher: *mut *mut GfwWatcher,
) -> GfwStatus {
    ffi_guard(|| {
        clear_last_error();
        if config.is_null() || out_watcher.is_null() {
            set_last_error("config and out_watcher must not be NULL");
            return GfwStatus::GFW_ERR_INVALID_ARG;
        }
        *out_watcher = ptr::null_mut();

        let cfg = &*config;
        let source_dir = match cstr_to_string(cfg.source_dir, "source_dir") {
            Ok(s) => PathBuf::from(s),
            Err(st) => return st,
        };
        let mirror_dir = match cstr_to_string(cfg.mirror_dir, "mirror_dir") {
            Ok(s) => PathBuf::from(s),
            Err(st) => return st,
        };

        let mut rust_cfg = Config::new(source_dir, mirror_dir);
        rust_cfg.debounce_ms = cfg.debounce_ms;
        rust_cfg.max_wait_ms = cfg.max_wait_ms;
        rust_cfg.min_interval_ms = cfg.min_interval_ms;
        rust_cfg.max_file_size_bytes = cfg.max_file_size_bytes;
        rust_cfg.flush_on_stop = cfg.flush_on_stop;

        if !cfg.author_name.is_null() {
            match cstr_to_string(cfg.author_name, "author_name") {
                Ok(s) => rust_cfg.author_name = s,
                Err(st) => return st,
            }
        }
        if !cfg.author_email.is_null() {
            match cstr_to_string(cfg.author_email, "author_email") {
                Ok(s) => rust_cfg.author_email = s,
                Err(st) => return st,
            }
        }

        if cfg.exclude_globs_len > 0 {
            if cfg.exclude_globs.is_null() {
                set_last_error("exclude_globs is NULL while exclude_globs_len > 0");
                return GfwStatus::GFW_ERR_INVALID_ARG;
            }
            let slice = std::slice::from_raw_parts(cfg.exclude_globs, cfg.exclude_globs_len);
            for (i, &p) in slice.iter().enumerate() {
                match cstr_to_string(p, &format!("exclude_globs[{i}]")) {
                    Ok(s) => rust_cfg.exclude_globs.push(s),
                    Err(st) => return st,
                }
            }
        }

        match Watcher::new(rust_cfg) {
            Ok(watcher) => {
                let control = watcher.control();
                let boxed = Box::new(GfwWatcher {
                    state: Mutex::new(WatcherState::Idle(Some(watcher))),
                    control,
                });
                *out_watcher = Box::into_raw(boxed);
                GfwStatus::GFW_OK
            }
            Err(e) => map_error(&e),
        }
    })
}

/// Registers optional commit and error callbacks before starting the watcher.
#[no_mangle]
pub unsafe extern "C" fn gfw_watcher_set_callbacks(
    w: *mut GfwWatcher,
    on_commit: GfwCommitCallback,
    on_error: GfwErrorCallback,
    user_data: *mut c_void,
) -> GfwStatus {
    ffi_guard(|| {
        clear_last_error();
        if w.is_null() {
            set_last_error("watcher pointer is NULL");
            return GfwStatus::GFW_ERR_INVALID_ARG;
        }
        let handle = &*w;
        let Ok(mut guard) = handle.state.lock() else {
            set_last_error("watcher mutex poisoned");
            return GfwStatus::GFW_ERR_INTERNAL;
        };

        let WatcherState::Idle(Some(ref mut watcher)) = *guard else {
            set_last_error("cannot set callbacks while watcher is running");
            return GfwStatus::GFW_ERR_ALREADY_RUNNING;
        };

        let ud = Arc::new(SendPtr(user_data));
        let mut cbs = Callbacks::default();
        if let Some(cb) = on_commit {
            let ud_clone = Arc::clone(&ud);
            cbs.on_commit = Some(Arc::new(move |info| {
                if let Ok(c_oid) = CString::new(info.oid.as_str()) {
                    cb(c_oid.as_ptr(), info.files_changed, ud_clone.0);
                }
            }));
        }
        if let Some(cb) = on_error {
            let ud_clone = Arc::clone(&ud);
            cbs.on_error = Some(Arc::new(move |err| {
                let code = map_error(err);
                if let Ok(c_msg) = CString::new(err.to_string().replace('\0', " ")) {
                    cb(code, c_msg.as_ptr(), ud_clone.0);
                }
            }));
        }
        watcher.set_callbacks(cbs);
        GfwStatus::GFW_OK
    })
}

/// Starts monitoring on a background thread.
#[no_mangle]
pub unsafe extern "C" fn gfw_watcher_start(w: *mut GfwWatcher) -> GfwStatus {
    ffi_guard(|| {
        clear_last_error();
        if w.is_null() {
            set_last_error("watcher pointer is NULL");
            return GfwStatus::GFW_ERR_INVALID_ARG;
        }
        let handle = &*w;
        let Ok(mut guard) = handle.state.lock() else {
            set_last_error("watcher mutex poisoned");
            return GfwStatus::GFW_ERR_INTERNAL;
        };

        let watcher = match &mut *guard {
            WatcherState::Idle(opt) => match opt.take() {
                Some(wt) => wt,
                None => {
                    set_last_error("watcher is not available");
                    return GfwStatus::GFW_ERR_INTERNAL;
                }
            },
            WatcherState::Running(_) => {
                set_last_error("watcher is already running");
                return GfwStatus::GFW_ERR_ALREADY_RUNNING;
            }
        };

        let join = thread::spawn(move || {
            let mut wt = watcher;
            wt.run_blocking()?;
            Ok(wt)
        });
        *guard = WatcherState::Running(join);
        GfwStatus::GFW_OK
    })
}

/// Runs monitoring synchronously on the caller's thread until `gfw_watcher_stop` is called.
#[no_mangle]
pub unsafe extern "C" fn gfw_watcher_run_blocking(w: *mut GfwWatcher) -> GfwStatus {
    ffi_guard(|| {
        clear_last_error();
        if w.is_null() {
            set_last_error("watcher pointer is NULL");
            return GfwStatus::GFW_ERR_INVALID_ARG;
        }
        let handle = &*w;
        let mut watcher = {
            let Ok(mut guard) = handle.state.lock() else {
                set_last_error("watcher mutex poisoned");
                return GfwStatus::GFW_ERR_INTERNAL;
            };
            match &mut *guard {
                WatcherState::Idle(opt) => match opt.take() {
                    Some(wt) => wt,
                    None => {
                        set_last_error("watcher is already running");
                        return GfwStatus::GFW_ERR_ALREADY_RUNNING;
                    }
                },
                WatcherState::Running(_) => {
                    set_last_error("watcher is already running");
                    return GfwStatus::GFW_ERR_ALREADY_RUNNING;
                }
            }
        };

        let res = watcher.run_blocking();

        if let Ok(mut guard) = handle.state.lock() {
            *guard = WatcherState::Idle(Some(watcher));
        }

        match res {
            Ok(()) => GfwStatus::GFW_OK,
            Err(e) => map_error(&e),
        }
    })
}

/// Thread-safely requests an immediate flush/commit of pending changes.
#[no_mangle]
pub unsafe extern "C" fn gfw_watcher_flush(w: *mut GfwWatcher) -> GfwStatus {
    ffi_guard(|| {
        clear_last_error();
        if w.is_null() {
            set_last_error("watcher pointer is NULL");
            return GfwStatus::GFW_ERR_INVALID_ARG;
        }
        let handle = &*w;
        handle.control.request_flush();
        GfwStatus::GFW_OK
    })
}

/// Thread-safely stops a running watcher and joins its background thread if started via `gfw_watcher_start`.
#[no_mangle]
pub unsafe extern "C" fn gfw_watcher_stop(w: *mut GfwWatcher) -> GfwStatus {
    ffi_guard(|| {
        clear_last_error();
        if w.is_null() {
            set_last_error("watcher pointer is NULL");
            return GfwStatus::GFW_ERR_INVALID_ARG;
        }
        let handle = &*w;
        handle.control.request_stop();

        let join_opt = {
            let Ok(mut guard) = handle.state.lock() else {
                set_last_error("watcher mutex poisoned");
                return GfwStatus::GFW_ERR_INTERNAL;
            };
            match std::mem::replace(&mut *guard, WatcherState::Idle(None)) {
                WatcherState::Running(jh) => Some(jh),
                other => {
                    *guard = other;
                    None
                }
            }
        };

        if let Some(jh) = join_opt {
            match jh.join() {
                Ok(Ok(wt)) => {
                    if let Ok(mut guard) = handle.state.lock() {
                        *guard = WatcherState::Idle(Some(wt));
                    }
                    GfwStatus::GFW_OK
                }
                Ok(Err(e)) => map_error(&e),
                Err(_) => {
                    set_last_error("watcher background thread panicked");
                    GfwStatus::GFW_ERR_INTERNAL
                }
            }
        } else {
            GfwStatus::GFW_OK
        }
    })
}

/// Stops the watcher (if running) and frees all associated resources.
#[no_mangle]
pub unsafe extern "C" fn gfw_watcher_destroy(w: *mut GfwWatcher) {
    let _ = ffi_guard(|| {
        if w.is_null() {
            return GfwStatus::GFW_OK;
        }
        let _ = gfw_watcher_stop(w);
        drop(Box::from_raw(w));
        GfwStatus::GFW_OK
    });
}

/// Returns the last error message on the calling thread, or NULL if no error occurred.
/// The returned pointer is valid until the next `gfw_*` call on the same thread.
#[no_mangle]
pub extern "C" fn gfw_last_error() -> *const c_char {
    LAST_ERROR.with(|cell| {
        cell.borrow()
            .as_ref()
            .map_or(ptr::null(), |cstr| cstr.as_ptr())
    })
}

/// Returns the static null-terminated version string of `libgit_fs_watcher`.
#[no_mangle]
pub extern "C" fn gfw_version() -> *const c_char {
    VERSION_CSTR.as_ptr().cast::<c_char>()
}
