use clap::{Args, Parser, Subcommand};
use git_fs_watcher_core::{Config, Libgit2Backend, Watcher};
use signal_hook::consts::{SIGINT, SIGTERM, SIGUSR1};
use signal_hook::iterator::Signals;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "git-fs-watcher",
    version,
    about = "Continuously mirror a directory tree via hardlinks into a Git backup repository"
)]
struct Cli {
    /// Log verbosity (error, warn, info, debug, trace)
    #[arg(long, global = true, default_value = "info")]
    log_level: String,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Synchronously monitor source directory and auto-commit changes to mirror
    Monitor(MonitorArgs),

    /// Perform a one-shot full sync and commit, then exit
    Sync(CommonSyncArgs),

    /// Show mirror repository status, latest commit, and disk usage
    Status {
        /// Path to the mirror Git repository
        #[arg(long, short = 'm')]
        mirror: PathBuf,
    },
}

#[derive(Args, Debug)]
struct CommonSyncArgs {
    /// Optional TOML configuration file (CLI flags override file values)
    #[arg(long, short = 'c')]
    config: Option<PathBuf>,

    /// Source directory to mirror
    #[arg(long, short = 's')]
    source: Option<PathBuf>,

    /// Mirror directory (must be on the same filesystem as source)
    #[arg(long, short = 'm')]
    mirror: Option<PathBuf>,

    /// Maximum file size to mirror (e.g. 5M, 512K, 1048576, 0 for unlimited)
    #[arg(long)]
    max_file_size: Option<String>,

    /// Exclude glob pattern (repeatable, e.g. --exclude '*.swp' --exclude 'target/')
    #[arg(long = "exclude", short = 'x')]
    excludes: Vec<String>,

    /// Do not respect .gitignore and .git/info/exclude files in the source tree
    #[arg(long)]
    no_gitignore: bool,

    /// Git commit author name
    #[arg(long)]
    author_name: Option<String>,

    /// Git commit author email
    #[arg(long)]
    author_email: Option<String>,

    /// Git remote URL or local repository path to push commits to
    #[arg(long)]
    push_remote: Option<String>,

    /// Target branch name on push remote (pushes HEAD:refs/heads/<branch>)
    #[arg(long)]
    push_branch: Option<String>,

    /// Force-push to the target branch (+HEAD:refs/heads/<branch>)
    #[arg(long)]
    push_force: bool,
}

#[derive(Args, Debug)]
struct MonitorArgs {
    #[command(flatten)]
    common: CommonSyncArgs,

    /// Quiet window before committing (e.g. 5s, 500ms, 1m)
    #[arg(long)]
    debounce: Option<String>,

    /// Maximum delay before forcing a commit under continuous writes (e.g. 60s)
    #[arg(long)]
    max_wait: Option<String>,

    /// Minimum interval between consecutive commits (e.g. 1s)
    #[arg(long)]
    min_interval: Option<String>,

    /// Do not flush pending changes on SIGINT/SIGTERM
    #[arg(long)]
    no_flush_on_stop: bool,

    /// Run git gc --auto every N commits (0 disables)
    #[arg(long)]
    gc_every: Option<u64>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(&cli.log_level));
    let use_ansi = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_ansi(use_ansi)
        .with_target(false)
        .init();

    let result = match cli.command {
        Commands::Monitor(args) => run_monitor(args),
        Commands::Sync(args) => run_sync(args),
        Commands::Status { mirror } => run_status(mirror),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            error!("{msg}");
            ExitCode::FAILURE
        }
    }
}

fn run_monitor(args: MonitorArgs) -> Result<(), String> {
    let mut config = build_config(&args.common)?;

    if let Some(ref s) = args.debounce {
        config.debounce_ms = parse_duration_ms(s)?;
    }
    if let Some(ref s) = args.max_wait {
        config.max_wait_ms = parse_duration_ms(s)?;
    }
    if let Some(ref s) = args.min_interval {
        config.min_interval_ms = parse_duration_ms(s)?;
    }
    if args.no_flush_on_stop {
        config.flush_on_stop = false;
    }
    if let Some(n) = args.gc_every {
        config.gc_every_n_commits = n;
    }

    let mut watcher = Watcher::new(config).map_err(|e| e.to_string())?;
    let control = watcher.control();

    let mut signals =
        Signals::new([SIGINT, SIGTERM, SIGUSR1]).map_err(|e| format!("signal setup failed: {e}"))?;
    let signals_handle = signals.handle();
    let sig_thread = thread::spawn(move || {
        for sig in signals.forever() {
            match sig {
                SIGINT | SIGTERM => {
                    info!(signal = sig, "received shutdown signal");
                    control.request_stop();
                    break;
                }
                SIGUSR1 => {
                    info!("received SIGUSR1; requesting immediate flush");
                    control.request_flush();
                }
                _ => {}
            }
        }
    });

    let run_res = watcher.run_blocking().map_err(|e| e.to_string());
    signals_handle.close();
    let _ = sig_thread.join();
    run_res
}

fn run_sync(args: CommonSyncArgs) -> Result<(), String> {
    let config = build_config(&args)?;
    match Watcher::sync_once(config).map_err(|e| e.to_string())? {
        Some(commit) => {
            println!(
                "Committed {} ({} files): {}",
                &commit.oid[..12.min(commit.oid.len())],
                commit.files_changed,
                commit.message
            );
        }
        None => {
            println!("No changes to commit.");
        }
    }
    Ok(())
}

fn run_status(mirror: PathBuf) -> Result<(), String> {
    let status = Libgit2Backend::status(&mirror).map_err(|e| e.to_string())?;
    println!("Mirror:        {}", status.mirror_dir.display());
    println!(
        "State:         {}",
        if status.is_running {
            "running (lock held)"
        } else {
            "stopped"
        }
    );
    println!("Tracked files: {}", status.tracked_files);
    println!("Git dir size:  {} bytes", status.git_dir_bytes);
    match status.head_oid {
        Some(oid) => {
            println!("HEAD:          {oid}");
            if let Some(ts) = status.head_timestamp {
                println!("Commit time:   {ts} (unix)");
            }
            if let Some(msg) = status.head_message {
                println!("Last message:  {msg}");
            }
        }
        None => println!("HEAD:          (no commits yet)"),
    }
    Ok(())
}

fn build_config(args: &CommonSyncArgs) -> Result<Config, String> {
    let mut config = if let Some(ref path) = args.config {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config {}: {e}", path.display()))?;
        toml::from_str::<Config>(&raw)
            .map_err(|e| format!("failed to parse config {}: {e}", path.display()))?
    } else {
        Config::default()
    };

    if let Some(ref s) = args.source {
        config.source_dir = s.clone();
    }
    if let Some(ref m) = args.mirror {
        config.mirror_dir = m.clone();
    }
    if let Some(ref sz) = args.max_file_size {
        config.max_file_size_bytes = parse_size_bytes(sz)?;
    }
    if !args.excludes.is_empty() {
        config.exclude_globs.extend(args.excludes.iter().cloned());
    }
    if args.no_gitignore {
        config.respect_gitignore = false;
    }
    if let Some(ref name) = args.author_name {
        config.author_name = name.clone();
    }
    if let Some(ref email) = args.author_email {
        config.author_email = email.clone();
    }
    if let Some(ref remote) = args.push_remote {
        config.push_remote = Some(remote.clone());
    }
    if let Some(ref branch) = args.push_branch {
        config.push_branch = Some(branch.clone());
    }
    if args.push_force {
        config.push_force = true;
    }

    if config.source_dir.as_os_str().is_empty() {
        return Err("missing --source (or source_dir in config file)".into());
    }
    if config.mirror_dir.as_os_str().is_empty() {
        return Err("missing --mirror (or mirror_dir in config file)".into());
    }

    Ok(config)
}

fn parse_duration_ms(input: &str) -> Result<u64, String> {
    let s = input.trim();
    if let Some(v) = s.strip_suffix("ms") {
        return v
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("invalid duration: {input}"));
    }
    if let Some(v) = s.strip_suffix('s') {
        return v
            .trim()
            .parse::<u64>()
            .map(|n| n.saturating_mul(1_000))
            .map_err(|_| format!("invalid duration: {input}"));
    }
    if let Some(v) = s.strip_suffix('m') {
        return v
            .trim()
            .parse::<u64>()
            .map(|n| n.saturating_mul(60_000))
            .map_err(|_| format!("invalid duration: {input}"));
    }
    s.parse::<u64>()
        .map_err(|_| format!("invalid duration (use e.g. 500ms, 5s, 1m): {input}"))
}

fn parse_size_bytes(input: &str) -> Result<u64, String> {
    let s = input.trim().to_ascii_uppercase();
    let (num_part, mult) = if let Some(v) = s.strip_suffix("GIB").or_else(|| s.strip_suffix('G')) {
        (v, 1024u64 * 1024 * 1024)
    } else if let Some(v) = s.strip_suffix("MIB").or_else(|| s.strip_suffix('M')) {
        (v, 1024u64 * 1024)
    } else if let Some(v) = s.strip_suffix("KIB").or_else(|| s.strip_suffix('K')) {
        (v, 1024u64)
    } else if let Some(v) = s.strip_suffix('B') {
        (v, 1u64)
    } else {
        (s.as_str(), 1u64)
    };

    num_part
        .trim()
        .parse::<u64>()
        .map(|n| n.saturating_mul(mult))
        .map_err(|_| format!("invalid size (use e.g. 5M, 512K, 1048576): {input}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations_and_sizes() {
        assert_eq!(parse_duration_ms("500ms").unwrap(), 500);
        assert_eq!(parse_duration_ms("5s").unwrap(), 5_000);
        assert_eq!(parse_duration_ms("2m").unwrap(), 120_000);
        assert_eq!(parse_duration_ms("250").unwrap(), 250);

        assert_eq!(parse_size_bytes("5M").unwrap(), 5 * 1024 * 1024);
        assert_eq!(parse_size_bytes("5MiB").unwrap(), 5 * 1024 * 1024);
        assert_eq!(parse_size_bytes("512k").unwrap(), 512 * 1024);
        assert_eq!(parse_size_bytes("0").unwrap(), 0);
    }
}
