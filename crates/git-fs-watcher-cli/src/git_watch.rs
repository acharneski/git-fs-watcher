use clap::Parser;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const WATCHERS_DIR_ENV: &str = "GIT_WATCHERS_DIR";
const WATCHER_BIN_ENV: &str = "GIT_FS_WATCHER_BIN";
const METADATA_FILE: &str = "watcher.toml";
const PID_FILE: &str = "watcher.pid";
const LOG_FILE: &str = "watcher.log";
const MIRROR_DIR_NAME: &str = "mirror";

#[derive(Parser, Debug)]
#[command(
    name = "git-watch",
    version,
    about = "Manage background git-fs-watcher daemons under ~/.git-watchers/",
    long_about = "Convenience wrapper for git-fs-watcher.\n\n\
        Usage:\n  \
        git watch <branch_fs_watch>             Watch current branch (+ submodules recursively), push to local repo\n  \
        git watch <remote> <branch_fs_watch>    Watch current branch (+ submodules recursively), push to remote repo\n  \
        git watch --list                        List active local watchers\n  \
        git watch --remote                      List all active watchers (including remotes)\n  \
        git watch --off                         Stop local watcher(s) for current branch (+ submodules recursively)\n  \
        git watch --off --remote [remote]       Stop remote watcher(s) for current branch (+ submodules recursively)"
)]
struct Cli {
    /// List active local watchers
    #[arg(long, short = 'l')]
    list: bool,

    /// Include remote watchers (listing) or target remote watcher(s) (with --off)
    #[arg(long, short = 'r')]
    remote: bool,

    /// Stop the active watcher for the current repository and branch
    #[arg(long)]
    off: bool,

    /// Override watchers directory (default: ~/.git-watchers or $GIT_WATCHERS_DIR)
    #[arg(long)]
    watchers_dir: Option<PathBuf>,

    /// Quiet window before committing (e.g. 5s, 500ms, 1m)
    #[arg(long)]
    debounce: Option<String>,

    /// Maximum delay before forcing a commit under continuous writes (e.g. 60s)
    #[arg(long)]
    max_wait: Option<String>,

    /// Minimum interval between consecutive commits (e.g. 1s)
    #[arg(long)]
    min_interval: Option<String>,

    /// Maximum file size to mirror (e.g. 5M, 512K, 0 for unlimited)
    #[arg(long)]
    max_file_size: Option<String>,

    /// Exclude glob pattern (repeatable, e.g. --exclude '*.swp')
    #[arg(long = "exclude", short = 'x')]
    excludes: Vec<String>,

    /// Do not respect .gitignore and .git/info/exclude files
    #[arg(long)]
    no_gitignore: bool,

    /// Force-push to the target branch (+HEAD:refs/heads/<branch>)
    #[arg(long)]
    force: bool,

    /// Do not recursively start or stop watchers for initialized Git submodules
    #[arg(long)]
    no_submodules: bool,

    /// Positional arguments: <branch_fs_watch> | <remote> <branch_fs_watch>
    #[arg(value_name = "ARGS")]
    args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WatcherRecord {
    id: String,
    repo_root: PathBuf,
    source_branch: String,
    watch_branch: String,
    is_remote: bool,
    remote_name: Option<String>,
    push_target: String,
    mirror_dir: PathBuf,
    log_file: PathBuf,
    pid_file: PathBuf,
    started_at: u64,
}

#[derive(Debug, Clone)]
struct ActiveWatcher {
    pid: u32,
    record: WatcherRecord,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let watchers_root = resolve_watchers_dir(cli.watchers_dir.as_deref())?;

    if cli.off {
        if cli.list {
            return Err("--off and --list cannot be combined".into());
        }
        if cli.remote {
            if cli.args.len() > 1 {
                return Err("usage: git watch --off --remote [remote]".into());
            }
            let filter_remote = cli.args.first().map(|s| s.as_str());
            return cmd_off(&watchers_root, true, filter_remote, !cli.no_submodules);
        } else {
            if !cli.args.is_empty() {
                return Err("usage: git watch --off".into());
            }
            return cmd_off(&watchers_root, false, None, !cli.no_submodules);
        }
    }

    if cli.list || cli.remote {
        if !cli.args.is_empty() {
            return Err("unexpected positional arguments with --list/--remote".into());
        }
        return cmd_list(&watchers_root, cli.remote);
    }

    match cli.args.len() {
        1 => cmd_start(&watchers_root, None, &cli.args[0], &cli),
        2 => cmd_start(&watchers_root, Some(&cli.args[0]), &cli.args[1], &cli),
        _ => Err(
            "usage:\n  \
             git watch <branch_fs_watch>\n  \
             git watch <remote> <branch_fs_watch>\n  \
             git watch --list\n  \
             git watch --remote\n  \
             git watch --off\n  \
             git watch --off --remote [remote]"
                .into(),
        ),
    }
}

enum StartOutcome {
    Started,
    AlreadyRunning { id: String, pid: u32 },
}

fn cmd_start(
    watchers_root: &Path,
    remote_name: Option<&str>,
    watch_branch: &str,
    cli: &Cli,
) -> Result<(), String> {
    let repo_root = current_git_repo_root()?;

    match start_watcher_for_repo(watchers_root, &repo_root, remote_name, watch_branch, cli)? {
        StartOutcome::Started => {}
        StartOutcome::AlreadyRunning { id, pid } => {
            let stop_hint = if remote_name.is_some() {
                "git watch --off --remote"
            } else {
                "git watch --off"
            };
            return Err(format!(
                "watcher '{id}' is already running (pid {pid}); stop it first with `{stop_hint}`"
            ));
        }
    }

    if !cli.no_submodules {
        let submodules = discover_submodules_recursive(&repo_root)?;
        for sub_root in submodules {
            match start_watcher_for_repo(watchers_root, &sub_root, remote_name, watch_branch, cli) {
                Ok(StartOutcome::Started) => {}
                Ok(StartOutcome::AlreadyRunning { id, pid }) => {
                    println!(
                        "Submodule watcher already running (pid {pid}): {} ({id})",
                        sub_root.display()
                    );
                }
                Err(err) => {
                    eprintln!(
                        "warning: skipping submodule {}: {err}",
                        sub_root.display()
                    );
                }
            }
        }
    }

    Ok(())
}

fn start_watcher_for_repo(
    watchers_root: &Path,
    repo_root: &Path,
    remote_name: Option<&str>,
    watch_branch: &str,
    cli: &Cli,
) -> Result<StartOutcome, String> {
    let source_branch = current_git_branch(repo_root)?;

    validate_branch_name(repo_root, watch_branch)?;

    if remote_name.is_none() && watch_branch == source_branch {
        return Err(format!(
            "watch branch '{watch_branch}' cannot be the same as the currently checked-out branch '{source_branch}'; choose a different branch name"
        ));
    }

    let (is_remote, push_target) = match remote_name {
        Some(remote) => {
            let url = resolve_remote_push_url(repo_root, remote)?;
            (true, url)
        }
        None => (false, repo_root.to_string_lossy().into_owned()),
    };

    fs::create_dir_all(watchers_root).map_err(|e| {
        format!(
            "failed to create watchers directory {}: {e}",
            watchers_root.display()
        )
    })?;

    ensure_same_filesystem(repo_root, watchers_root)?;

    let id = make_watcher_id(repo_root, &source_branch, remote_name);
    let watcher_dir = watchers_root.join(&id);
    let pid_file = watcher_dir.join(PID_FILE);
    let log_file = watcher_dir.join(LOG_FILE);
    let meta_file = watcher_dir.join(METADATA_FILE);
    let mirror_dir = watcher_dir.join(MIRROR_DIR_NAME);

    // Check if an active watcher already exists for this (repo, branch, scope).
    if let Some(existing_pid) = read_live_pid(&pid_file) {
        return Ok(StartOutcome::AlreadyRunning {
            id,
            pid: existing_pid,
        });
    } else if pid_file.exists() {
        let _ = fs::remove_file(&pid_file);
    }

    fs::create_dir_all(&mirror_dir).map_err(|e| {
        format!(
            "failed to create mirror directory {}: {e}",
            mirror_dir.display()
        )
    })?;

    seed_mirror_repo(repo_root, &mirror_dir, &push_target, watch_branch, is_remote)?;

    let watcher_bin = find_watcher_binary()?;

    let log_out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_file)
        .map_err(|e| format!("failed to open log file {}: {e}", log_file.display()))?;
    let log_err = log_out
        .try_clone()
        .map_err(|e| format!("failed to clone log handle: {e}"))?;

    let mut monitor_args: Vec<String> = vec![
        "monitor".into(),
        "--source".into(),
        repo_root.to_string_lossy().into_owned(),
        "--mirror".into(),
        mirror_dir.to_string_lossy().into_owned(),
        "--push-remote".into(),
        push_target.clone(),
        "--push-branch".into(),
        watch_branch.to_string(),
    ];

    if cli.force {
        monitor_args.push("--push-force".into());
    }
    if let Some(ref v) = cli.debounce {
        monitor_args.push("--debounce".into());
        monitor_args.push(v.clone());
    }
    if let Some(ref v) = cli.max_wait {
        monitor_args.push("--max-wait".into());
        monitor_args.push(v.clone());
    }
    if let Some(ref v) = cli.min_interval {
        monitor_args.push("--min-interval".into());
        monitor_args.push(v.clone());
    }
    if let Some(ref v) = cli.max_file_size {
        monitor_args.push("--max-file-size".into());
        monitor_args.push(v.clone());
    }
    for pat in &cli.excludes {
        monitor_args.push("--exclude".into());
        monitor_args.push(pat.clone());
    }
    if cli.no_gitignore {
        monitor_args.push("--no-gitignore".into());
    }

    let mut cmd = Command::new("nohup");
    cmd.arg(&watcher_bin)
        .args(&monitor_args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err))
        .process_group(0);

    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "failed to launch `nohup {}`: {e}",
            watcher_bin.display()
        )
    })?;

    let pid = child.id();

    // Give the daemon a brief moment to detect immediate startup errors.
    let start_check_deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < start_check_deadline {
        match child.try_wait() {
            Ok(Some(status)) => {
                let tail = read_log_tail(&log_file, 15);
                return Err(format!(
                    "watcher exited immediately with {status}.\nLog ({}):\n{tail}",
                    log_file.display()
                ));
            }
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(e) => return Err(format!("failed to check watcher status: {e}")),
        }
    }

    let started_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let record = WatcherRecord {
        id: id.clone(),
        repo_root: repo_root.to_path_buf(),
        source_branch: source_branch.clone(),
        watch_branch: watch_branch.to_string(),
        is_remote,
        remote_name: remote_name.map(|s| s.to_string()),
        push_target: push_target.clone(),
        mirror_dir: mirror_dir.clone(),
        log_file: log_file.clone(),
        pid_file: pid_file.clone(),
        started_at,
    };

    fs::write(&pid_file, format!("{pid}\n"))
        .map_err(|e| format!("failed to write pidfile {}: {e}", pid_file.display()))?;
    let toml_str =
        toml::to_string_pretty(&record).map_err(|e| format!("failed to serialize metadata: {e}"))?;
    fs::write(&meta_file, toml_str)
        .map_err(|e| format!("failed to write metadata {}: {e}", meta_file.display()))?;

    let target_desc = match remote_name {
        Some(r) => format!("remote '{r}' ({push_target}) branch '{watch_branch}'"),
        None => format!("local repo branch '{watch_branch}'"),
    };

    println!("Started watcher (pid {pid})");
    println!("  Repo:   {} ({source_branch})", repo_root.display());
    println!("  Target: {target_desc}");
    println!("  Mirror: {}", mirror_dir.display());
    println!("  Log:    {}", log_file.display());
    println!("  PID:    {}", pid_file.display());
    Ok(StartOutcome::Started)
}

fn cmd_list(watchers_root: &Path, include_remotes: bool) -> Result<(), String> {
    let all_active = load_active_watchers(watchers_root)?;
    let (local_count, remote_count) = all_active.iter().fold((0usize, 0usize), |(l, r), w| {
        if w.record.is_remote {
            (l, r + 1)
        } else {
            (l + 1, r)
        }
    });

    let visible: Vec<&ActiveWatcher> = all_active
        .iter()
        .filter(|w| include_remotes || !w.record.is_remote)
        .collect();

    if visible.is_empty() {
        if !include_remotes && remote_count > 0 {
            println!(
                "No active local watchers ({remote_count} remote watcher(s) active; run `git watch --remote` to list all)."
            );
        } else {
            println!("No active watchers.");
        }
        return Ok(());
    }

    println!(
        "{:<8} {:<16} {:<20} {:<20} {}",
        "PID", "TARGET", "BRANCH", "WATCH_BRANCH", "REPO"
    );
    for w in visible {
        let scope = match &w.record.remote_name {
            Some(r) => format!("remote:{r}"),
            None => "local".to_string(),
        };
        println!(
            "{:<8} {:<16} {:<20} {:<20} {}",
            w.pid,
            scope,
            w.record.source_branch,
            w.record.watch_branch,
            w.record.repo_root.display()
        );
    }

    if !include_remotes && remote_count > 0 {
        println!(
            "\n({local_count} local shown; {remote_count} remote watcher(s) hidden — use `git watch --remote` to include remotes)"
        );
    }

    Ok(())
}

fn cmd_off(
    watchers_root: &Path,
    remote_only: bool,
    filter_remote: Option<&str>,
    include_submodules: bool,
) -> Result<(), String> {
    let repo_root = current_git_repo_root()?;
    let source_branch = current_git_branch(&repo_root)?;

    let mut targets: Vec<(PathBuf, String)> = vec![(repo_root.clone(), source_branch.clone())];
    if include_submodules {
        match discover_submodules_recursive(&repo_root) {
            Ok(subs) => {
                for sub_root in subs {
                    if let Ok(sub_branch) = current_git_branch(&sub_root) {
                        targets.push((sub_root, sub_branch));
                    }
                }
            }
            Err(err) => {
                eprintln!("warning: failed to enumerate submodules: {err}");
            }
        }
    }

    let all_active = load_active_watchers(watchers_root)?;
    let matching: Vec<ActiveWatcher> = all_active
        .iter()
        .filter(|w| {
            targets
                .iter()
                .any(|(r, b)| w.record.repo_root == *r && w.record.source_branch == *b)
                && w.record.is_remote == remote_only
                && match filter_remote {
                    Some(r) => w.record.remote_name.as_deref() == Some(r),
                    None => true,
                }
        })
        .cloned()
        .collect();

    if matching.is_empty() {
        if !remote_only {
            let has_remote = all_active.iter().any(|w| {
                targets
                    .iter()
                    .any(|(r, b)| w.record.repo_root == *r && w.record.source_branch == *b)
                    && w.record.is_remote
            });
            if has_remote {
                return Err(format!(
                    "no active local watcher for {} ({source_branch}); a remote watcher is active — use `git watch --off --remote` to stop it",
                    repo_root.display()
                ));
            }
            return Err(format!(
                "no active local watcher for {} ({source_branch})",
                repo_root.display()
            ));
        } else {
            let desc = match filter_remote {
                Some(r) => format!("remote '{r}'"),
                None => "any remote".to_string(),
            };
            return Err(format!(
                "no active watcher on {desc} for {} ({source_branch})",
                repo_root.display()
            ));
        }
    }

    for w in matching {
        stop_process(w.pid)?;
        let _ = fs::remove_file(&w.record.pid_file);
        let scope = match &w.record.remote_name {
            Some(r) => format!("remote '{r}'"),
            None => "local".to_string(),
        };
        println!(
            "Stopped {scope} watcher (pid {}) for {} ({} -> {})",
            w.pid,
            w.record.repo_root.display(),
            w.record.source_branch,
            w.record.watch_branch
        );
    }

    Ok(())
}

fn load_active_watchers(watchers_root: &Path) -> Result<Vec<ActiveWatcher>, String> {
    if !watchers_root.exists() {
        return Ok(Vec::new());
    }

    let mut active = Vec::new();
    let entries = fs::read_dir(watchers_root).map_err(|e| {
        format!(
            "failed to read watchers directory {}: {e}",
            watchers_root.display()
        )
    })?;

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let meta_path = path.join(METADATA_FILE);
        let pid_path = path.join(PID_FILE);
        if !meta_path.exists() {
            continue;
        }

        let Some(pid) = read_live_pid(&pid_path) else {
            if pid_path.exists() {
                let _ = fs::remove_file(&pid_path);
            }
            continue;
        };

        let raw = match fs::read_to_string(&meta_path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let record: WatcherRecord = match toml::from_str(&raw) {
            Ok(r) => r,
            Err(_) => continue,
        };

        active.push(ActiveWatcher { pid, record });
    }

    active.sort_by(|a, b| {
        a.record
            .repo_root
            .cmp(&b.record.repo_root)
            .then_with(|| a.record.source_branch.cmp(&b.record.source_branch))
            .then_with(|| a.record.is_remote.cmp(&b.record.is_remote))
            .then_with(|| a.record.remote_name.cmp(&b.record.remote_name))
    });

    Ok(active)
}

fn resolve_watchers_dir(override_dir: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(dir) = override_dir {
        return Ok(dir.to_path_buf());
    }
    if let Ok(env_dir) = env::var(WATCHERS_DIR_ENV) {
        if !env_dir.trim().is_empty() {
            return Ok(PathBuf::from(env_dir));
        }
    }
    let home = env::var("HOME").map_err(|_| "HOME environment variable is not set".to_string())?;
    Ok(PathBuf::from(home).join(".git-watchers"))
}

fn current_git_repo_root() -> Result<PathBuf, String> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !out.status.success() {
        return Err("not inside a git repository".into());
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    fs::canonicalize(&raw).map_err(|e| format!("failed to canonicalize repo root '{raw}': {e}"))
}

/// Discovers all initialized Git submodules under `repo_root`, recursively.
fn discover_submodules_recursive(repo_root: &Path) -> Result<Vec<PathBuf>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args([
            "submodule",
            "foreach",
            "--quiet",
            "--recursive",
            "printf '%s\\0' \"$toplevel/$sm_path\"",
        ])
        .output()
        .map_err(|e| format!("failed to list git submodules: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git submodule foreach failed: {}", stderr.trim()));
    }

    let mut seen: HashSet<PathBuf> = HashSet::new();
    seen.insert(repo_root.to_path_buf());
    let mut submodules = Vec::new();

    for raw in out.stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let path = PathBuf::from(OsStr::from_bytes(raw));
        let canon = fs::canonicalize(&path).unwrap_or(path);
        if seen.insert(canon.clone()) {
            submodules.push(canon);
        }
    }

    Ok(submodules)
}

fn current_git_branch(repo_root: &Path) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["symbolic-ref", "--short", "HEAD"])
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if out.status.success() {
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !name.is_empty() {
            return Ok(name);
        }
    }
    // Detached HEAD fallback
    Ok("HEAD".to_string())
}

fn validate_branch_name(repo_root: &Path, branch: &str) -> Result<(), String> {
    if branch.trim().is_empty() {
        return Err("watch branch name must not be empty".into());
    }
    let status = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["check-ref-format", "--branch", branch])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("failed to validate branch name: {e}"))?;
    if !status.success() {
        return Err(format!("invalid git branch name: '{branch}'"));
    }
    Ok(())
}

fn resolve_remote_push_url(repo_root: &Path, remote: &str) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["remote", "get-url", "--push", remote])
        .output()
        .map_err(|e| format!("failed to resolve remote '{remote}': {e}"))?;

    let raw_url = if out.status.success() {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else {
        let fallback = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["remote", "get-url", remote])
            .output()
            .map_err(|e| format!("failed to resolve remote '{remote}': {e}"))?;
        if !fallback.status.success() {
            return Err(format!(
                "git remote '{remote}' not found in {}",
                repo_root.display()
            ));
        }
        String::from_utf8_lossy(&fallback.stdout).trim().to_string()
    };

    if raw_url.is_empty() {
        return Err(format!("git remote '{remote}' has an empty URL"));
    }

    // If the remote is a relative local filesystem path, resolve it relative to repo_root
    // so the mirror repo (which lives under ~/.git-watchers/) can still push to it.
    if is_relative_local_path(&raw_url) {
        let candidate = repo_root.join(&raw_url);
        if let Ok(canon) = fs::canonicalize(&candidate) {
            return Ok(canon.to_string_lossy().into_owned());
        }
        return Ok(candidate.to_string_lossy().into_owned());
    }

    Ok(raw_url)
}

fn is_relative_local_path(url: &str) -> bool {
    if url.starts_with('/') || url.contains("://") {
        return false;
    }
    // SCP-like SSH syntax: user@host:path or host:path (colon before any slash)
    if let Some(colon_idx) = url.find(':') {
        let slash_idx = url.find('/').unwrap_or(usize::MAX);
        if colon_idx < slash_idx {
            return false;
        }
    }
    true
}

fn ensure_same_filesystem(source: &Path, watchers_root: &Path) -> Result<(), String> {
    let src_dev = fs::metadata(source)
        .map_err(|e| format!("failed to stat {}: {e}", source.display()))?
        .dev();
    let dst_dev = fs::metadata(watchers_root)
        .map_err(|e| format!("failed to stat {}: {e}", watchers_root.display()))?
        .dev();
    if src_dev != dst_dev {
        return Err(format!(
            "repository ({}) and watchers directory ({}) are on different filesystems; \
             hardlink mirroring requires the same mount (override with --watchers-dir or {WATCHERS_DIR_ENV})",
            source.display(),
            watchers_root.display()
        ));
    }
    Ok(())
}

fn seed_mirror_repo(
    repo_root: &Path,
    mirror_dir: &Path,
    push_target: &str,
    watch_branch: &str,
    is_remote: bool,
) -> Result<(), String> {
    if !mirror_dir.join(".git").exists() {
        let status = Command::new("git")
            .arg("-C")
            .arg(mirror_dir)
            .args(["init", "--quiet"])
            .status()
            .map_err(|e| format!("failed to initialize mirror git repo: {e}"))?;
        if !status.success() {
            return Err("git init failed in mirror directory".into());
        }
    }

    let branch_ref = format!("refs/heads/{watch_branch}");

    // If mirror already has commits on this watch branch (e.g. resuming), keep its history.
    let mirror_has_branch = Command::new("git")
        .arg("-C")
        .arg(mirror_dir)
        .args(["rev-parse", "--verify", "--quiet", &branch_ref])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if !mirror_has_branch {
        let mut seeded = false;

        if !is_remote {
            // If local repo already has the watch branch, fetch it so pushes fast-forward.
            let target_has_branch = Command::new("git")
                .arg("-C")
                .arg(repo_root)
                .args(["rev-parse", "--verify", "--quiet", &branch_ref])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);

            if target_has_branch {
                let refspec = format!("+{branch_ref}:{branch_ref}");
                seeded = Command::new("git")
                    .arg("-C")
                    .arg(mirror_dir)
                    .args(["fetch", "--quiet", "--no-tags"])
                    .arg(repo_root)
                    .arg(&refspec)
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
            }
        }

        // Seed from local repo HEAD so watch branch shares commit history with current branch.
        if !seeded {
            let repo_has_head = Command::new("git")
                .arg("-C")
                .arg(repo_root)
                .args(["rev-parse", "--verify", "--quiet", "HEAD"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);

            if repo_has_head {
                let refspec = format!("+HEAD:{branch_ref}");
                let _ = Command::new("git")
                    .arg("-C")
                    .arg(mirror_dir)
                    .args(["fetch", "--quiet", "--no-tags"])
                    .arg(repo_root)
                    .arg(&refspec)
                    .status();
            }
        }

        // For remote watchers, if the remote already has the watch branch, fetch it so we fast-forward.
        if is_remote {
            let refspec = format!("+{branch_ref}:{branch_ref}");
            let _ = Command::new("git")
                .arg("-C")
                .arg(mirror_dir)
                .env("GIT_TERMINAL_PROMPT", "0")
                .args(["fetch", "--quiet", "--no-tags", push_target, &refspec])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    // Point mirror HEAD at refs/heads/<watch_branch> without touching the working tree.
    let status = Command::new("git")
        .arg("-C")
        .arg(mirror_dir)
        .args(["symbolic-ref", "HEAD", &branch_ref])
        .status()
        .map_err(|e| format!("failed to set mirror HEAD: {e}"))?;
    if !status.success() {
        return Err(format!("failed to set mirror HEAD to {branch_ref}"));
    }

    Ok(())
}

fn find_watcher_binary() -> Result<PathBuf, String> {
    if let Ok(p) = env::var(WATCHER_BIN_ENV) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Ok(pb);
        }
    }

    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("git-fs-watcher");
            if sibling.is_file() {
                return Ok(sibling);
            }
        }
    }

    // Fall back to PATH lookup via `which` check or bare binary name.
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("git-fs-watcher");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    Err(
        "could not find 'git-fs-watcher' binary next to 'git-watch' or in PATH \
         (or set GIT_FS_WATCHER_BIN)"
            .into(),
    )
}

fn make_watcher_id(repo_root: &Path, source_branch: &str, remote_name: Option<&str>) -> String {
    let repo_name = repo_root
        .file_name()
        .and_then(|s| s.to_str())
        .map(sanitize_component)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "repo".to_string());

    let hash = fnv1a_32(repo_root.to_string_lossy().as_bytes());
    let branch_part = sanitize_component(source_branch);
    let scope_part = match remote_name {
        Some(r) => format!("remote-{}", sanitize_component(r)),
        None => "local".to_string(),
    };

    format!("{repo_name}-{hash:08x}-{scope_part}-{branch_part}")
}

fn sanitize_component(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &b in bytes {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn read_live_pid(pid_file: &Path) -> Option<u32> {
    let raw = fs::read_to_string(pid_file).ok()?;
    let pid: u32 = raw.trim().parse().ok()?;
    if is_watcher_alive(pid) {
        Some(pid)
    } else {
        None
    }
}

fn is_watcher_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }

    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EPERM) {
            return false;
        }
    }

    // Check /proc/<pid>/stat to exclude zombies.
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        if let Some(rparen) = stat.rfind(')') {
            let state = stat[rparen + 1..].trim_start().chars().next();
            if state == Some('Z') {
                return false;
            }
        }
    }

    // Verify the process is actually git-fs-watcher (guards against recycled PIDs).
    match fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(bytes) => {
            let cmdline = String::from_utf8_lossy(&bytes);
            cmdline.contains("git-fs-watcher")
        }
        Err(_) => false,
    }
}

fn stop_process(pid: u32) -> Result<(), String> {
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(format!("failed to send SIGTERM to pid {pid}: {err}"));
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !is_watcher_alive(pid) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }

    // Fallback to SIGKILL if still running.
    let _ = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    let kill_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < kill_deadline {
        if !is_watcher_alive(pid) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }

    Err(format!("timed out waiting for pid {pid} to exit"))
}

fn read_log_tail(log_file: &Path, max_lines: usize) -> String {
    match fs::read_to_string(log_file) {
        Ok(contents) => {
            let lines: Vec<&str> = contents.lines().collect();
            let start = lines.len().saturating_sub(max_lines);
            lines[start..].join("\n")
        }
        Err(_) => "(log unavailable)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_id_is_deterministic_and_scoped() {
        let repo = Path::new("/home/user/my-project");
        let id_local = make_watcher_id(repo, "feature/login", None);
        let id_remote = make_watcher_id(repo, "feature/login", Some("origin"));
        assert!(id_local.starts_with("my-project-"));
        assert!(id_local.ends_with("-local-feature_login"));
        assert!(id_remote.ends_with("-remote-origin-feature_login"));
        assert_ne!(id_local, id_remote);
    }

    #[test]
    fn detects_relative_local_paths() {
        assert!(is_relative_local_path("../bare.git"));
        assert!(is_relative_local_path("./remote"));
        assert!(is_relative_local_path("remotes/backup.git"));
        assert!(!is_relative_local_path("/tmp/bare.git"));
        assert!(!is_relative_local_path("https://github.com/org/repo.git"));
        assert!(!is_relative_local_path("ssh://git@github.com/org/repo.git"));
        assert!(!is_relative_local_path("git@github.com:org/repo.git"));
    }
}
