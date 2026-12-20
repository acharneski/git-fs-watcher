# git-fs-watcher — Implementation Plan

## 1. Overview & Goals

`git-fs-watcher` is a Linux daemon, CLI, and C-linkable Rust library that continuously backs up a source directory tree into a separate Git repository with minimal disk overhead and zero user intervention.

### Core Mechanism

1. **Hardlink Mirroring**: Replicate the directory structure of a `source` tree into a `mirror` tree and hardlink regular files (`link(2)`). Both trees share the same inodes (zero extra working-tree storage), while the mirror owns an independent `.git` repository.
2. **Event-Driven Watching**: Monitor the `source` tree via Linux `inotify` (recursively managed) and incrementally sync file/directory creates, modifications, renames, attribute changes, and deletions into the mirror.
3. **Batched Auto-Commits**: Coalesce rapid filesystem activity using configurable collection timing (`debounce` + `max_wait`), then commit the resulting snapshot to the mirror's Git repository.
4. **C-Linkable Architecture**: Expose the core engine as a C-ABI shared/static library (`libgit_fs_watcher.so` / `.a` + generated C header) alongside a native Linux CLI binary.

### Non-Goals

- Bi-directional sync (the mirror is a one-way backup target; editing files in-place inside the mirror is unsupported because hardlinked inodes are shared).
- Cross-platform support in v1 (Linux-only; relies on `inotify` and POSIX hardlinks).
- Real-time distributed replication or remote pushing (optional future hook/extension).

---

## 2. Architecture & Crate Layout

Use a Cargo workspace that cleanly separates core logic, C FFI bindings, and the Linux CLI:

```text
git-fs-watcher/
├── Cargo.toml                      # Workspace manifest
├── crates/
│   ├── git-fs-watcher-core/        # Pure Rust engine (sync, inotify, debouncer, git, config)
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── config.rs           # Configuration & validation
│   │       ├── filter.rs           # Ignore / exclude rules & max file size
│   │       ├── mirror.rs           # Hardlink mirror engine & full reconciliation
│   │       ├── watcher.rs          # Recursive Linux inotify manager
│   │       ├── scheduler.rs        # Debounce + max-wait event batcher
│   │       ├── git/
│   │       │   ├── mod.rs          # GitBackend trait & commit message formatting
│   │       │   └── libgit2.rs      # In-process libgit2 (git2) implementation
│   │       ├── lock.rs             # flock-based single-instance mirror lock
│   │       └── daemon.rs           # Orchestrator event loop & lifecycle control
│   ├── git-fs-watcher-ffi/         # C-linkable library (cdylib + staticlib)
│   │   ├── cbindgen.toml
│   │   ├── build.rs                # Generates include/git_fs_watcher.h
│   │   └── src/
│   │       └── lib.rs              # extern "C" API, opaque handles, error handling
│   └── git-fs-watcher-cli/         # Linux CLI binary (`git-fs-watcher`)
│       └── src/
│           └── main.rs             # clap subcommands, signal handling, logging
├── include/
│   └── git_fs_watcher.h            # Generated C header
├── examples/
│   └── c_host.c                    # Minimal C host linking against libgit_fs_watcher
└── tests/
    └── integration/                # End-to-end filesystem + git + FFI tests
```

---

## 3. Detailed Component Design

### 3.1 Hardlink Mirror Engine (`mirror.rs`)

Responsible for keeping `mirror` content-identical to `source` (excluding ignored paths and `mirror/.git`).

- **Pre-flight Validation**:
  - Canonicalize `source` and `mirror` paths; reject if `mirror` is inside `source` or `source` is inside `mirror`.
  - Verify `stat(source).st_dev == stat(mirror).st_dev` (same filesystem required for hardlinks). Fail fast with `EXDEV` (`GFW_ERR_CROSS_DEVICE`) on mismatch (cross-filesystem compatibility can be added later).
- **File Sync Semantics**:
  - **Regular files**: Compare `(st_dev, st_ino)` of `source` and `mirror` paths.
    - If `mirror` is missing -> `hard_link(src, dst)`.
    - If inodes differ (e.g., editor performed atomic save-via-rename) -> `unlink(dst)` then `hard_link(src, dst)`.
    - If inodes match (in-place write) -> content is already identical; mark path dirty for Git staging.
  - **Directories**: `create_dir_all` on mirror; never hardlink directories.
  - **Symlinks**: Replicate symlink target (`read_link` + `symlink`) rather than following or hardlinking.
  - **Special files (FIFOs, sockets, device nodes)**: Skip with debug log (Git cannot store them).
  - **Deletions**: Remove file/symlink/subtree in mirror (never touching `mirror/.git`).
- **Full Reconciliation (`full_sync`)**:
  - Walks both `source` and `mirror` (skipping `.git` and ignored paths), adds/re-links missing or inode-mismatched files, and prunes files/directories present in `mirror` that no longer exist in `source`.
  - Runs once on daemon startup and automatically on `inotify` queue overflow (`IN_Q_OVERFLOW`).
- **Safety Note**:
  - Hardlinked files share inodes. The mirror working tree must be treated as read-only by external tools. Restoring historical versions should be done via `git show`, `git archive`, or `git worktree` rather than editing mirror files in-place.

### 3.2 Filtering & Ignore Rules (`filter.rs`)

- Always exclude nested `.git` directories and `.gitignore` files inside `source` by default (prevents nested Git repos or their ignore rules from interfering with the mirror repository).
- Support configurable `.gitignore`-style exclude glob patterns via `globset` (e.g., `*.swp`, `*~`, `target/`, `node_modules/`).
- Exclude large files over a configurable `max_file_size_bytes` limit (default: **5 MiB** / `5_242_880` bytes; `0` = unlimited), logging a warning when a file is skipped so backup storage stays bounded.

### 3.3 Recursive Linux `inotify` Watcher (`watcher.rs`)

Because Linux `inotify` is non-recursive, the watcher maintains its own directory watch table:

- **Watch Table**: Bidirectional map `WatchDescriptor <-> PathBuf` (relative to `source` root).
- **Watched Masks**:
  - `IN_CLOSE_WRITE` (primary signal for finished writes; avoids committing half-written files)
  - `IN_CREATE`, `IN_DELETE`
  - `IN_MOVED_FROM`, `IN_MOVED_TO`
  - `IN_ATTRIB` (captures `chmod +x` executable-bit changes tracked by Git)
  - `IN_DELETE_SELF`, `IN_MOVE_SELF`
  - `IN_ONLYDIR` when attaching watches to directories
- **Race-Free New Directories**:
  - On `IN_CREATE | IN_ISDIR` or `IN_MOVED_TO | IN_ISDIR`: attach the `inotify` watch _first_, then recursively scan the new directory to catch files created between `mkdir` and `inotify_add_watch`, syncing all discovered entries to the mirror.
- **Move / Rename Tracking**:
  - Pair `IN_MOVED_FROM` and `IN_MOVED_TO` events by `cookie` (with a short expiration window).
  - Internal directory move: update all descendant `wd -> PathBuf` entries and mirror the rename.
  - Move out of watched tree (unpaired `IN_MOVED_FROM`): remove watches on subtree and delete from mirror.
  - Move into watched tree (unpaired `IN_MOVED_TO`): recursively add watches and sync subtree.
- **Overflow & Limit Handling**:
  - On `IN_Q_OVERFLOW`: emit a `ResyncRequired` event triggering `full_sync`.
  - On `ENOSPC` when adding a watch: surface a clear error referencing `/proc/sys/fs/inotify/max_user_watches`.
- **Non-blocking I/O**:
  - Use `epoll` / `poll` with an `eventfd` wakeup handle so the watcher thread can be cleanly interrupted by `stop()`, `flush()`, or config reload without polling loops.

### 3.4 Configurable Collection Timing (`scheduler.rs`)

Coalesces raw filesystem events into commit batches using a deterministic state machine (injectable clock for unit tests):

- `debounce_ms` (default: `5000` ms): Quiet window. Resets whenever a new change arrives; commits once the tree has been quiet for `debounce_ms`.
- `max_wait_ms` (default: `60000` ms): Upper bound from the first dirty event in the current batch. Forces a commit even under continuous write activity so backups never stall indefinitely.
- `min_interval_ms` (default: `1000` ms): Minimum cooldown between consecutive commits.
- Tracks a deduplicated dirty set (`added`, `modified`, `deleted` relative paths) to feed both incremental staging and commit message generation.

### 3.5 Git Auto-Commit Engine (`git/`)

- **Implementation: `libgit2` (`git2` crate)** (behind a small `GitBackend` trait for testability):
  - Runs entirely in-process (no `fork`/`exec` hazards when embedded in a multithreaded C host application).
  - Stages changed/added/deleted paths directly in the index, writes the tree, and creates a commit only if the new tree OID differs from `HEAD` (avoids empty commits on touch/no-op writes).
- **Commit Messages**:
  - Concise structured summary, e.g.:
    `auto: +2 ~3 -1 (docs/notes.md, src/main.rs, ...)`
  - Configurable author name/email (defaults to `git-fs-watcher <git-fs-watcher@localhost>`).
- **Storage Hygiene**:
  - Periodic repack / GC trigger (e.g., every `gc_every_n_commits`, default `200`) to ensure loose objects are delta-compressed into packfiles.

### 3.6 Daemon Lifecycle & Concurrency (`daemon.rs`, `lock.rs`)

- **Single-Instance Lock**: Acquire an exclusive `flock` on `<mirror>/.git-fs-watcher.lock` (ignored by Git via `.git/info/exclude`) to prevent concurrent daemons from corrupting the same mirror.
- **Startup Sequence**:
  1. Validate config, paths, and same-filesystem invariant.
  2. Acquire mirror lock.
  3. Open or initialize mirror Git repo; ensure internal exclude rules are configured.
  4. Attach recursive `inotify` watches across `source`.
  5. Run initial `full_sync` and commit any initial diff (if dirty).
  6. Enter event loop (watch -> sync to mirror -> feed scheduler -> commit on timer).
- **Graceful Shutdown**:
  - On `stop()` / `SIGTERM` / `SIGINT`: optionally flush pending dirty batch with a final commit, release lock, close `inotify` fd.
  - On `SIGUSR1`: force immediate flush + commit of pending changes.

---

## 4. C-Linkable FFI Design (`git-fs-watcher-ffi`)

Built as both `cdylib` (`libgit_fs_watcher.so`) and `staticlib` (`libgit_fs_watcher.a`), with `cbindgen` generating `include/git_fs_watcher.h` and a `git-fs-watcher.pc` pkg-config file.

### Core C API Surface

```c
typedef struct GfwWatcher GfwWatcher;

typedef enum GfwStatus {
    GFW_OK = 0,
    GFW_ERR_INVALID_ARG = 1,
    GFW_ERR_IO = 2,
    GFW_ERR_CROSS_DEVICE = 3,
    GFW_ERR_GIT = 4,
    GFW_ERR_INOTIFY_LIMIT = 5,
    GFW_ERR_ALREADY_RUNNING = 6,
    GFW_ERR_INTERNAL = 255,
} GfwStatus;

typedef struct GfwConfig {
    const char *source_dir;
    const char *mirror_dir;
    uint64_t debounce_ms;
    uint64_t max_wait_ms;
    uint64_t min_interval_ms;
    uint64_t max_file_size_bytes;   // default 5 MiB (5242880); 0 = unlimited
    const char *const *exclude_globs;
    size_t exclude_globs_len;
    const char *author_name;        // NULL = default
    const char *author_email;       // NULL = default
    bool flush_on_stop;
} GfwConfig;

typedef void (*GfwCommitCallback)(
    const char *commit_oid,
    size_t files_changed,
    void *user_data
);

typedef void (*GfwErrorCallback)(
    GfwStatus code,
    const char *message,
    void *user_data
);

// Lifecycle
GfwStatus gfw_watcher_create(const GfwConfig *config, GfwWatcher **out_watcher);
GfwStatus gfw_watcher_set_callbacks(GfwWatcher *w, GfwCommitCallback on_commit, GfwErrorCallback on_error, void *user_data);
GfwStatus gfw_watcher_start(GfwWatcher *w);        // Spawns background thread
GfwStatus gfw_watcher_run_blocking(GfwWatcher *w); // Runs on caller's thread
GfwStatus gfw_watcher_flush(GfwWatcher *w);        // Thread-safe immediate commit
GfwStatus gfw_watcher_stop(GfwWatcher *w);         // Thread-safe graceful shutdown
void      gfw_watcher_destroy(GfwWatcher *w);      // Stops if running & frees

// Diagnostics
const char *gfw_last_error(void);                  // Thread-local error message
const char *gfw_version(void);
```

### FFI Safety Guarantees

- Every `extern "C"` function wraps its body in `std::panic::catch_unwind` so Rust panics never unwind across the C ABI.
- All null pointers and invalid UTF-8 strings are validated and return `GFW_ERR_INVALID_ARG`.
- Thread-local last-error string stored safely without caller-managed frees; any heap-allocated strings returned by future APIs will pair with `gfw_string_free`.
- `gfw_watcher_stop` and `gfw_watcher_flush` are thread-safe (backed by `eventfd` + atomic flags).

---

## 5. CLI Design (`git-fs-watcher-cli`)

A single, synchronous binary watching one `(source, mirror)` pair per invocation—simple to run directly in a terminal and easy to wrap in `systemd` or any external supervisor later.

Configuration via CLI flags and/or optional TOML config file (`--config <FILE>`).

### Subcommands

- `git-fs-watcher monitor --source <DIR> --mirror <DIR> [--debounce 5s] [--max-wait 60s] [--max-file-size 5M] [--exclude <GLOB>...] [--config <FILE>]`
  - Runs synchronously in the foreground: performs initial sync + commit, then monitors `inotify` events and auto-commits until interrupted (`SIGINT`/`SIGTERM`).
- `git-fs-watcher sync --source <DIR> --mirror <DIR> [--max-file-size 5M] [--exclude <GLOB>...] [--config <FILE>]`
  - Performs a one-shot `full_sync` + commit and exits.
- `git-fs-watcher status --mirror <DIR>`
  - Reports lock/running state, latest commit hash/timestamp, tracked file count, and `.git` disk usage.

### Logging

- Structured logging via `tracing` (`--log-level`, `RUST_LOG`).

---

## 6. Phased Implementation Roadmap

### Phase 1: Workspace & Hardlink Mirror Engine

- Initialize Cargo workspace (`core`, `ffi`, `cli`).
- Implement `Config` validation (path canonicalization, nesting check, `st_dev` check) and `Filter` (ignore globs, `.git` exclusion, max file size).
- Implement `mirror.rs`: single-entry sync (regular file hardlink, inode mismatch re-link, symlink, dir, delete) and `full_sync` reconciliation.
- Unit + integration tests verifying inode sharing, atomic rename-replace handling, deletions, and `EXDEV` rejection.

### Phase 2: Git Auto-Commit Engine

- Define `GitBackend` trait and implement `libgit2` backend (`git2` crate).
- Handle repo init, incremental index staging, no-op diff detection, structured commit messages, and mirror `.git/info/exclude` setup.
- Implement `flock`-based `MirrorLock`.
- Integration tests verifying commit history, executable-bit tracking, and empty-commit suppression.

### Phase 3: Linux `inotify` Watcher & Batch Scheduler

- Implement `watcher.rs` using `inotify` + `poll`/`epoll` + `eventfd`.
- Handle recursive watch registration, race-free subdir creation, move-cookie pairing, and `IN_Q_OVERFLOW` -> `full_sync` recovery.
- Implement `scheduler.rs` (`debounce_ms`, `max_wait_ms`, `min_interval_ms`) with a mocked clock for deterministic unit tests.
- Wire `daemon.rs` orchestrating watcher -> mirror -> scheduler -> git.

### Phase 4: Linux CLI (`monitor` Mode & Signals)

- Build `git-fs-watcher-cli` with `clap` (`monitor`, `sync`, `status`), TOML config loading, and `tracing` logs.
- Wire Unix signal handling (`SIGTERM`/`SIGINT` graceful flush & exit, `SIGUSR1` immediate flush).
- End-to-end CLI tests simulating burst edits, sustained writes, large-file exclusion, and graceful shutdown.

### Phase 5: C-Linkable FFI & Packaging

- Implement `git-fs-watcher-ffi` (`cdylib` + `staticlib`), `cbindgen` header generation, and `git-fs-watcher.pc`.
- Write `examples/c_host.c` exercising create -> callbacks -> start -> filesystem edits -> flush -> stop -> destroy.
- Add automated C compilation + link test (both dynamic `.so` and static `.a`) and memory/leak verification.

### Phase 6: Hardening & Storage Maintenance

- Add periodic `git gc` / packfile maintenance policy.
- Stress-test high-churn workloads (e.g., `IN_Q_OVERFLOW` recovery, rapid directory renames, large file skips, watch limit errors).
- Document usage, C embedding guide, and restore workflows in `README.md`.

---

## 7. Verification Strategy

- **Unit Tests**: Ignore/glob matching, debounce + max-wait state machine, move-cookie pairing, commit message formatting.
- **Linux Filesystem Integration Tests**:
  - In-place file modification (inode unchanged, content committed).
  - Atomic save-by-rename (inode changed, hardlink refreshed, content committed).
  - Directory tree creation, nested rename, move-in, move-out, and deletion.
  - Symlink creation/update and `chmod +x` mode tracking.
  - Burst coalescing (100 rapid writes -> 1 commit) and sustained writes (`max_wait` triggers periodic commits).
  - `full_sync` recovery after simulated missed events.
- **C ABI Verification**:
  - Compile and run `examples/c_host.c` against both `libgit_fs_watcher.so` and `libgit_fs_watcher.a`.
  - Verify clean shutdown and zero leaks under Valgrind / AddressSanitizer.

---

## 8. Confirmed Design Decisions

1. **Git Backend**: `libgit2` (`git2` crate) for self-contained, fork-free C FFI embedding.
2. **Cross-Filesystem Behavior**: Fail fast on `EXDEV` (`GFW_ERR_CROSS_DEVICE`) for v1; cross-filesystem compatibility can be added later.
3. **Exclusions & Size Limit**: Ignore nested `.git` directories and `.gitignore` files inside `source` by default, and exclude files larger than a configurable limit (default **5 MiB**).
4. **Execution Model**: Single `(source, mirror)` pair per invocation, running simply and synchronously in `monitor` mode; daemon management (e.g., `systemd`) can wrap the binary externally later.
