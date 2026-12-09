# git-fs-watcher

A Linux filesystem watcher, CLI, and C-linkable Rust library that mirrors a directory tree into a separate Git repository using hardlinks and automatically commits changes on configurable batching timers.

## How It Works

1. **Hardlink Mirroring**: Replicates the directory structure of `source` into `mirror` and hardlinks regular files (`link(2)`). Both trees share the same inodes (zero extra working-tree disk space), while `mirror` has its own independent `.git` repository.
2. **Recursive Linux `inotify`**: Watches the source tree for creates, writes (`IN_CLOSE_WRITE`), deletes, renames/moves, and attribute changes (`chmod +x`), automatically recovering via full reconciliation on `IN_Q_OVERFLOW`.
3. **Batched Auto-Commits**: Coalesces rapid bursts with configurable `debounce` and `max-wait` timers, then stages and commits in-process using `libgit2`.
4. **Storage Hygiene**: Excludes nested `.git` directories, `.gitignore` files, user-specified globs, and files larger than `max_file_size_bytes` (default **5 MiB**), with periodic `git gc --auto`.

> **Important**: Hardlinked files share inodes. Treat the mirror working tree as read-only. To restore a previous version, read from Git history (`git -C <mirror> show <rev>:<path>`, `git archive`, or `git worktree`) instead of editing mirror files in-place.

## Building

```bash
cargo build --release --workspace
```

Artifacts produced:
- CLI binary: `target/release/git-fs-watcher`
- Git subcommand wrapper: `target/release/git-watch`
- C shared library: `target/release/libgit_fs_watcher.so`
- C static library: `target/release/libgit_fs_watcher.a`
- Generated C header: `include/git_fs_watcher.h`

Install both binaries onto your `PATH` (so `git watch ...` works as a Git subcommand):

```bash
cargo install --path crates/git-fs-watcher-cli
```

## `git watch` Convenience Wrapper

The `git-watch` binary acts as a `git watch` subcommand that manages one-off background `nohup` watchers, mirrors, logs, and PID files under `~/.git-watchers/` (overridable via `GIT_WATCHERS_DIR` or `--watchers-dir`).

```bash
# Watch the current branch and push auto-commits to the local repo as <branch_fs_watch>
git watch <branch_fs_watch>

# Watch the current branch and push auto-commits to <remote> as <branch_fs_watch>
git watch <remote> <branch_fs_watch>

# List active local watchers
git watch --list

# List all active watchers, including those pushing to remotes
git watch --remote

# Stop the active local watcher for the current repository and branch
git watch --off

# Stop the active remote watcher(s) for the current repository and branch
git watch --off --remote
```

Optional flags (`--debounce`, `--max-wait`, `--min-interval`, `--max-file-size`, `--exclude`, `--force`) are forwarded to `git-fs-watcher monitor`.

## CLI Usage

### Monitor mode (synchronous foreground)

```bash
git-fs-watcher monitor \
  --source /path/to/source \
  --mirror /path/to/mirror \
  --debounce 5s \
  --max-wait 60s \
  --max-file-size 5M \
  --exclude '*.swp' \
  --exclude 'target/' \
  --push-remote /path/to/repo-or-remote-url \
  --push-branch my-watch-branch
```

Signals:
- `SIGINT` / `SIGTERM`: flush pending changes (unless `--no-flush-on-stop`) and exit cleanly.
- `SIGUSR1`: immediately flush and commit any pending changes.

### One-shot sync

```bash
git-fs-watcher sync --source /path/to/source --mirror /path/to/mirror
```

### Mirror status

```bash
git-fs-watcher status --mirror /path/to/mirror
```

### TOML configuration file

```toml
source_dir = "/path/to/source"
mirror_dir = "/path/to/mirror"
debounce_ms = 5000
max_wait_ms = 60000
min_interval_ms = 1000
max_file_size_bytes = 5242880 # 5 MiB (0 = unlimited)
exclude_globs = ["*.swp", "*~", "target/", "node_modules/"]
author_name = "git-fs-watcher"
author_email = "git-fs-watcher@localhost"
flush_on_stop = true
gc_every_n_commits = 200
```

```bash
git-fs-watcher monitor --config watcher.toml
```

## C Embedding

Include `include/git_fs_watcher.h` and link against `libgit_fs_watcher`. See `examples/c_host.c` for a complete example.

### Dynamic linking

```bash
cc -Iinclude examples/c_host.c \
  -Ltarget/release -lgit_fs_watcher -Wl,-rpath,target/release \
  -o c_host
```

### Static linking

```bash
cc -Iinclude examples/c_host.c \
  target/release/libgit_fs_watcher.a -lz -lpthread -ldl -lm \
  -o c_host_static
```

## Testing

```bash
cargo test --workspace
```

## Constraints

- **Linux only** (`inotify`, `eventfd`, `flock`, POSIX hardlinks).
- **Same filesystem required**: `source` and `mirror` must reside on the same mount (`st_dev`); cross-device paths fail fast with `EXDEV`.
