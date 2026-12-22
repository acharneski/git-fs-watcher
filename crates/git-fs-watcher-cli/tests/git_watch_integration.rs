use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const GIT_WATCH_BIN: &str = env!("CARGO_BIN_EXE_git-watch");
const GIT_FS_WATCHER_BIN: &str = env!("CARGO_BIN_EXE_git-fs-watcher");

/// Cleanup guard that kills any watcher PIDs left under `watchers_dir` if a test panics.
struct WatcherGuard {
    watchers_dir: PathBuf,
}

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        if let Ok(entries) = fs::read_dir(&self.watchers_dir) {
            for entry in entries.flatten() {
                let pid_file = entry.path().join("watcher.pid");
                if let Ok(raw) = fs::read_to_string(&pid_file) {
                    if let Ok(pid) = raw.trim().parse::<i32>() {
                        unsafe {
                            libc::kill(pid, libc::SIGTERM);
                        }
                    }
                }
            }
        }
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("failed to execute git");
    assert!(
        out.status.success(),
        "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_test_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    run_git(dir, &["init", "-b", "main"]);
    run_git(dir, &["config", "user.name", "Test User"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
    fs::write(dir.join("README.md"), "initial content\n").unwrap();
    run_git(dir, &["add", "README.md"]);
    run_git(dir, &["commit", "-m", "initial commit"]);
}

fn run_git_watch(repo_dir: &Path, watchers_dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(GIT_WATCH_BIN)
        .current_dir(repo_dir)
        .env("GIT_WATCHERS_DIR", watchers_dir)
        .env("GIT_FS_WATCHER_BIN", GIT_FS_WATCHER_BIN)
        .args(args)
        .output()
        .expect("failed to run git-watch")
}

fn wait_for_branch_file(repo: &Path, branch: &str, file: &str, expected: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let spec = format!("{branch}:{file}");
    while Instant::now() < deadline {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["show", &spec])
            .output()
            .unwrap();
        if out.status.success() && String::from_utf8_lossy(&out.stdout) == expected {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let branches = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["branch", "-a"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    panic!(
        "timed out waiting for {spec} == {expected:?} in {}\nbranches:\n{branches}",
        repo.display()
    );
}

#[test]
fn local_and_remote_watch_list_and_off_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("my-repo");
    let bare_remote = tmp.path().join("origin.git");
    let watchers_dir = tmp.path().join("watchers");
    fs::create_dir_all(&watchers_dir).unwrap();
    let _guard = WatcherGuard {
        watchers_dir: watchers_dir.clone(),
    };

    init_test_repo(&repo_dir);

    // Create a local bare repo as "origin" remote.
    fs::create_dir_all(&bare_remote).unwrap();
    run_git(&bare_remote, &["init", "--bare"]);
    run_git(
        &repo_dir,
        &["remote", "add", "origin", bare_remote.to_str().unwrap()],
    );

    // Reject watching into the currently checked-out branch locally.
    let same_branch = run_git_watch(&repo_dir, &watchers_dir, &["main"]);
    assert!(!same_branch.status.success());

    // Start local watcher: `git watch main-watch`
    let start_local = run_git_watch(
        &repo_dir,
        &watchers_dir,
        &[
            "--debounce",
            "100ms",
            "--max-wait",
            "500ms",
            "--min-interval",
            "50ms",
            "main-watch",
        ],
    );
    assert!(
        start_local.status.success(),
        "start local failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start_local.stdout),
        String::from_utf8_lossy(&start_local.stderr)
    );

    // Duplicate local start should fail.
    let dup_local = run_git_watch(&repo_dir, &watchers_dir, &["main-watch"]);
    assert!(!dup_local.status.success());

    // Start remote watcher: `git watch origin remote-watch`
    let start_remote = run_git_watch(
        &repo_dir,
        &watchers_dir,
        &[
            "--debounce",
            "100ms",
            "--max-wait",
            "500ms",
            "--min-interval",
            "50ms",
            "origin",
            "remote-watch",
        ],
    );
    assert!(
        start_remote.status.success(),
        "start remote failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start_remote.stdout),
        String::from_utf8_lossy(&start_remote.stderr)
    );

    // Verify `git watch --list` shows local watcher and hides remote watcher.
    let list_local = run_git_watch(&repo_dir, &watchers_dir, &["--list"]);
    assert!(list_local.status.success());
    let list_local_out = String::from_utf8_lossy(&list_local.stdout);
    assert!(
        list_local_out.contains("main-watch"),
        "stdout: {list_local_out}"
    );
    assert!(
        !list_local_out.contains("remote-watch"),
        "stdout: {list_local_out}"
    );

    // Verify `git watch --remote` shows BOTH local and remote watchers.
    let list_all = run_git_watch(&repo_dir, &watchers_dir, &["--remote"]);
    assert!(list_all.status.success());
    let list_all_out = String::from_utf8_lossy(&list_all.stdout);
    assert!(
        list_all_out.contains("main-watch"),
        "stdout: {list_all_out}"
    );
    assert!(
        list_all_out.contains("remote-watch"),
        "stdout: {list_all_out}"
    );
    assert!(
        list_all_out.contains("remote:origin"),
        "stdout: {list_all_out}"
    );

    // Edit a file in the working tree; both local and remote watch branches should receive it!
    fs::write(repo_dir.join("notes.txt"), "hello from fs watcher\n").unwrap();

    wait_for_branch_file(
        &repo_dir,
        "main-watch",
        "notes.txt",
        "hello from fs watcher\n",
        Duration::from_secs(5),
    );
    wait_for_branch_file(
        &bare_remote,
        "remote-watch",
        "notes.txt",
        "hello from fs watcher\n",
        Duration::from_secs(5),
    );

    // Verify local watch branch shares ancestry with `main`.
    let merge_base = run_git(&repo_dir, &["merge-base", "main", "main-watch"]);
    let main_head = run_git(&repo_dir, &["rev-parse", "main"]);
    assert_eq!(merge_base, main_head);

    // Stop local watcher only: `git watch --off`
    let off_local = run_git_watch(&repo_dir, &watchers_dir, &["--off"]);
    assert!(
        off_local.status.success(),
        "off local failed: {}",
        String::from_utf8_lossy(&off_local.stderr)
    );

    // Local list should now show no active local watchers, while `--remote` still shows remote-watch.
    let list_after_local_off = run_git_watch(&repo_dir, &watchers_dir, &["--list"]);
    let out1 = String::from_utf8_lossy(&list_after_local_off.stdout);
    assert!(out1.contains("No active local watchers"), "stdout: {out1}");

    let remote_after_local_off = run_git_watch(&repo_dir, &watchers_dir, &["--remote"]);
    let out2 = String::from_utf8_lossy(&remote_after_local_off.stdout);
    assert!(!out2.contains("main-watch"), "stdout: {out2}");
    assert!(out2.contains("remote-watch"), "stdout: {out2}");

    // Stop remote watcher: `git watch --off --remote`
    let off_remote = run_git_watch(&repo_dir, &watchers_dir, &["--off", "--remote"]);
    assert!(
        off_remote.status.success(),
        "off remote failed: {}",
        String::from_utf8_lossy(&off_remote.stderr)
    );

    // Both should now be gone.
    let final_list = run_git_watch(&repo_dir, &watchers_dir, &["--remote"]);
    let out3 = String::from_utf8_lossy(&final_list.stdout);
    assert!(out3.contains("No active watchers"), "stdout: {out3}");
}

#[test]
fn resumes_existing_watch_branch_and_cleans_stale_pid() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("resume-repo");
    let watchers_dir = tmp.path().join("watchers");
    fs::create_dir_all(&watchers_dir).unwrap();
    let _guard = WatcherGuard {
        watchers_dir: watchers_dir.clone(),
    };

    init_test_repo(&repo_dir);

    // First session: start, edit, stop.
    let s1 = run_git_watch(
        &repo_dir,
        &watchers_dir,
        &[
            "--debounce",
            "100ms",
            "--max-wait",
            "400ms",
            "--min-interval",
            "50ms",
            "auto-snap",
        ],
    );
    assert!(s1.status.success());

    fs::write(repo_dir.join("a.txt"), "v1\n").unwrap();
    wait_for_branch_file(
        &repo_dir,
        "auto-snap",
        "a.txt",
        "v1\n",
        Duration::from_secs(5),
    );

    let off1 = run_git_watch(&repo_dir, &watchers_dir, &["--off"]);
    assert!(off1.status.success());

    // Simulate a stale pidfile left behind by a crashed process.
    let stale_dir = watchers_dir.join("stale-entry");
    fs::create_dir_all(&stale_dir).unwrap();
    fs::write(stale_dir.join("watcher.pid"), "99999999\n").unwrap();
    fs::write(
        stale_dir.join("watcher.toml"),
        "id = \"stale\"\nrepo_root = \"/tmp\"\nsource_branch = \"main\"\nwatch_branch = \"w\"\nis_remote = false\npush_target = \"/tmp\"\nmirror_dir = \"/tmp\"\nlog_file = \"/tmp\"\npid_file = \"/tmp\"\nstarted_at = 0\n",
    )
    .unwrap();

    let list_res = run_git_watch(&repo_dir, &watchers_dir, &["--remote"]);
    assert!(list_res.status.success());
    assert!(String::from_utf8_lossy(&list_res.stdout).contains("No active watchers"));
    assert!(
        !stale_dir.join("watcher.pid").exists(),
        "stale pidfile should be removed"
    );

    // Second session: resume watching same branch, verify fast-forward push works.
    let s2 = run_git_watch(
        &repo_dir,
        &watchers_dir,
        &[
            "--debounce",
            "100ms",
            "--max-wait",
            "400ms",
            "--min-interval",
            "50ms",
            "auto-snap",
        ],
    );
    assert!(
        s2.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&s2.stderr)
    );

    fs::write(repo_dir.join("a.txt"), "v2\n").unwrap();
    wait_for_branch_file(
        &repo_dir,
        "auto-snap",
        "a.txt",
        "v2\n",
        Duration::from_secs(5),
    );

    let off2 = run_git_watch(&repo_dir, &watchers_dir, &["--off"]);
    assert!(off2.status.success());
}

#[test]
fn recursive_submodule_watch_and_off() {
    let tmp = TempDir::new().unwrap();
    let watchers_dir = tmp.path().join("watchers");
    fs::create_dir_all(&watchers_dir).unwrap();
    let _guard = WatcherGuard {
        watchers_dir: watchers_dir.clone(),
    };

    // Build a 3-level repo hierarchy: parent -> libs/child -> nested/grandchild.
    let grandchild_src = tmp.path().join("grandchild-src");
    init_test_repo(&grandchild_src);
    fs::write(grandchild_src.join("gc.txt"), "gc initial\n").unwrap();
    run_git(&grandchild_src, &["add", "gc.txt"]);
    run_git(&grandchild_src, &["commit", "-m", "add gc.txt"]);

    let child_src = tmp.path().join("child-src");
    init_test_repo(&child_src);
    fs::write(child_src.join("child.txt"), "child initial\n").unwrap();
    run_git(&child_src, &["add", "child.txt"]);
    run_git(&child_src, &["commit", "-m", "add child.txt"]);
    run_git(
        &child_src,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            grandchild_src.to_str().unwrap(),
            "nested/grandchild",
        ],
    );
    run_git(&child_src, &["commit", "-m", "add grandchild submodule"]);

    let parent_dir = tmp.path().join("parent");
    init_test_repo(&parent_dir);
    run_git(
        &parent_dir,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            child_src.to_str().unwrap(),
            "libs/child",
        ],
    );
    run_git(
        &parent_dir,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--recursive",
        ],
    );
    run_git(&parent_dir, &["commit", "-m", "add child submodule"]);

    let child_dir = parent_dir.join("libs/child");
    let grandchild_dir = child_dir.join("nested/grandchild");
    assert!(child_dir.join(".git").exists());
    assert!(grandchild_dir.join(".git").exists());

    // Start watcher from parent; should automatically start watchers for parent, child, and grandchild.
    let start = run_git_watch(
        &parent_dir,
        &watchers_dir,
        &[
            "--debounce",
            "100ms",
            "--max-wait",
            "500ms",
            "--min-interval",
            "50ms",
            "sub-watch",
        ],
    );
    assert!(
        start.status.success(),
        "start failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr)
    );

    // Verify all three repos are listed as active watchers.
    let list = run_git_watch(&parent_dir, &watchers_dir, &["--list"]);
    assert!(list.status.success());
    let list_out = String::from_utf8_lossy(&list.stdout);
    let canon_parent = fs::canonicalize(&parent_dir).unwrap();
    let canon_child = fs::canonicalize(&child_dir).unwrap();
    let canon_grandchild = fs::canonicalize(&grandchild_dir).unwrap();
    assert!(
        list_out.contains(&canon_parent.to_string_lossy().into_owned()),
        "parent missing from list:\n{list_out}"
    );
    assert!(
        list_out.contains(&canon_child.to_string_lossy().into_owned()),
        "child submodule missing from list:\n{list_out}"
    );
    assert!(
        list_out.contains(&canon_grandchild.to_string_lossy().into_owned()),
        "grandchild submodule missing from list:\n{list_out}"
    );

    // Edit files in all three repos.
    fs::write(parent_dir.join("parent_edit.txt"), "from parent\n").unwrap();
    fs::write(child_dir.join("child_edit.txt"), "from child\n").unwrap();
    fs::write(grandchild_dir.join("gc_edit.txt"), "from grandchild\n").unwrap();

    wait_for_branch_file(
        &parent_dir,
        "sub-watch",
        "parent_edit.txt",
        "from parent\n",
        Duration::from_secs(5),
    );
    wait_for_branch_file(
        &child_dir,
        "sub-watch",
        "child_edit.txt",
        "from child\n",
        Duration::from_secs(5),
    );
    wait_for_branch_file(
        &grandchild_dir,
        "sub-watch",
        "gc_edit.txt",
        "from grandchild\n",
        Duration::from_secs(5),
    );

    // Ensure parent's watch branch does NOT contain submodule files, and child's watch branch
    // does NOT contain grandchild's files.
    let parent_tree = run_git(&parent_dir, &["ls-tree", "-r", "--name-only", "sub-watch"]);
    assert!(
        !parent_tree.contains("libs/child/child_edit.txt"),
        "parent watch branch must not recurse into child submodule:\n{parent_tree}"
    );
    assert!(
        !parent_tree.contains("gc_edit.txt"),
        "parent watch branch must not recurse into grandchild submodule:\n{parent_tree}"
    );

    let child_tree = run_git(&child_dir, &["ls-tree", "-r", "--name-only", "sub-watch"]);
    assert!(
        !child_tree.contains("nested/grandchild/gc_edit.txt"),
        "child watch branch must not recurse into grandchild submodule:\n{child_tree}"
    );

    // `git watch --off` from parent should stop parent + all recursive submodule watchers.
    let off = run_git_watch(&parent_dir, &watchers_dir, &["--off"]);
    assert!(
        off.status.success(),
        "off failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&off.stdout),
        String::from_utf8_lossy(&off.stderr)
    );

    let list_after_off = run_git_watch(&parent_dir, &watchers_dir, &["--list"]);
    let out_after_off = String::from_utf8_lossy(&list_after_off.stdout);
    assert!(
        out_after_off.contains("No active watchers"),
        "expected all watchers stopped:\n{out_after_off}"
    );

    // `--no-submodules` should start only the parent watcher.
    let start_no_sub = run_git_watch(
        &parent_dir,
        &watchers_dir,
        &[
            "--no-submodules",
            "--debounce",
            "100ms",
            "--max-wait",
            "500ms",
            "--min-interval",
            "50ms",
            "sub-watch",
        ],
    );
    assert!(start_no_sub.status.success());

    let list_no_sub = run_git_watch(&parent_dir, &watchers_dir, &["--list"]);
    let out_no_sub = String::from_utf8_lossy(&list_no_sub.stdout);
    assert!(out_no_sub.contains(&canon_parent.to_string_lossy().into_owned()));
    assert!(
        !out_no_sub.contains(&canon_child.to_string_lossy().into_owned()),
        "child should not be watched with --no-submodules:\n{out_no_sub}"
    );

    let off_final = run_git_watch(&parent_dir, &watchers_dir, &["--off", "--no-submodules"]);
    assert!(off_final.status.success());
}
