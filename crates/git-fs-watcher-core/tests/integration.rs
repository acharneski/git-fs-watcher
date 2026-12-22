use git2::Repository;
use git_fs_watcher_core::{Callbacks, Config, Error, Watcher};
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn commit_count(mirror: &std::path::Path) -> usize {
    let repo = Repository::open(mirror).unwrap();
    let Ok(head) = repo.head() else {
        return 0;
    };
    let mut revwalk = repo.revwalk().unwrap();
    revwalk.push(head.target().unwrap()).unwrap();
    revwalk.count()
}

fn wait_for_commits(counter: &AtomicUsize, expected: usize, timeout: Duration) {
    let start = Instant::now();
    while counter.load(Ordering::SeqCst) < expected {
        assert!(
            start.elapsed() < timeout,
            "timed out waiting for {expected} commits (got {})",
            counter.load(Ordering::SeqCst)
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn end_to_end_monitor_lifecycle_and_hardlinks() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("source");
    let dst = tmp.path().join("mirror");
    fs::create_dir_all(&src).unwrap();

    // Seed initial files, plus nested .git, .gitignore, and an oversized file.
    fs::write(src.join("initial.txt"), "v1\n").unwrap();
    fs::create_dir_all(src.join(".git")).unwrap();
    fs::write(src.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(src.join(".gitignore"), "*.log\n").unwrap();
    fs::write(src.join("huge.bin"), vec![0xAA; 2048]).unwrap();

    let mut cfg = Config::new(&src, &dst);
    cfg.debounce_ms = 120;
    cfg.max_wait_ms = 800;
    cfg.min_interval_ms = 20;
    cfg.max_file_size_bytes = 1024;
    cfg.exclude_globs = vec!["*.swp".into()];

    let commits = Arc::new(AtomicUsize::new(0));
    let commits_cb = Arc::clone(&commits);

    let mut watcher = Watcher::new(cfg).unwrap();
    watcher.set_callbacks(Callbacks {
        on_commit: Some(Arc::new(move |_| {
            commits_cb.fetch_add(1, Ordering::SeqCst);
        })),
        on_error: None,
    });
    let control = watcher.control();

    let handle = thread::spawn(move || watcher.run_blocking().unwrap());

    // 1. Initial commit should capture initial.txt only.
    wait_for_commits(&commits, 1, Duration::from_secs(5));
    assert!(dst.join("initial.txt").exists());
    assert!(!dst.join(".gitignore").exists());
    assert!(!dst.join("huge.bin").exists());
    assert_eq!(
        fs::metadata(src.join("initial.txt")).unwrap().ino(),
        fs::metadata(dst.join("initial.txt")).unwrap().ino()
    );

    // 2. In-place edit + ignored .swp file + nested dir + symlink + chmod +x.
    fs::write(src.join("initial.txt"), "v2 in-place\n").unwrap();
    fs::write(src.join("scratch.swp"), "ignored").unwrap();
    fs::create_dir_all(src.join("nested/sub")).unwrap();
    fs::write(src.join("nested/sub/tool.sh"), "#!/bin/sh\necho ok\n").unwrap();
    let mut perms = fs::metadata(src.join("nested/sub/tool.sh"))
        .unwrap()
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(src.join("nested/sub/tool.sh"), perms).unwrap();
    symlink("initial.txt", src.join("link.txt")).unwrap();

    wait_for_commits(&commits, 2, Duration::from_secs(5));
    assert!(!dst.join("scratch.swp").exists());
    assert_eq!(
        fs::read_to_string(dst.join("initial.txt")).unwrap(),
        "v2 in-place\n"
    );
    assert_eq!(
        fs::read_link(dst.join("link.txt")).unwrap(),
        std::path::Path::new("initial.txt")
    );
    assert_eq!(
        fs::metadata(dst.join("nested/sub/tool.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0o111
    );

    // 3. Atomic save-by-rename (new inode) + directory rename + delete.
    fs::write(src.join("initial.tmp"), "v3 renamed\n").unwrap();
    fs::rename(src.join("initial.tmp"), src.join("initial.txt")).unwrap();
    fs::rename(src.join("nested"), src.join("renamed_dir")).unwrap();
    fs::remove_file(src.join("link.txt")).unwrap();

    wait_for_commits(&commits, 3, Duration::from_secs(5));
    assert_eq!(
        fs::metadata(src.join("initial.txt")).unwrap().ino(),
        fs::metadata(dst.join("initial.txt")).unwrap().ino()
    );
    assert_eq!(
        fs::read_to_string(dst.join("initial.txt")).unwrap(),
        "v3 renamed\n"
    );
    assert!(!dst.join("nested").exists());
    assert!(dst.join("renamed_dir/sub/tool.sh").exists());
    assert!(!dst.join("link.txt").exists());

    control.request_stop();
    handle.join().unwrap();
    assert!(commit_count(&dst) >= 3);
}

#[test]
fn burst_coalesces_and_shutdown_flushes_pending() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();

    let mut cfg = Config::new(&src, &dst);
    cfg.debounce_ms = 5_000; // Long debounce so only shutdown flush commits the burst.
    cfg.max_wait_ms = 30_000;
    cfg.min_interval_ms = 0;
    cfg.flush_on_stop = true;

    let mut watcher = Watcher::new(cfg).unwrap();
    let control = watcher.control();
    let handle = thread::spawn(move || watcher.run_blocking().unwrap());

    thread::sleep(Duration::from_millis(150));

    for i in 0..25 {
        fs::write(src.join(format!("f_{i}.txt")), format!("payload {i}")).unwrap();
    }

    // Wait briefly for inotify to ingest events, then stop well before 5s debounce.
    thread::sleep(Duration::from_millis(200));
    control.request_stop();
    handle.join().unwrap();

    assert_eq!(
        commit_count(&dst),
        1,
        "all 25 burst files should coalesce into 1 commit"
    );
    for i in 0..25 {
        assert!(dst.join(format!("f_{i}.txt")).exists());
    }
}

#[test]
fn rejects_nested_source_and_mirror() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    let nested_mirror = src.join("mirror");
    fs::create_dir_all(&nested_mirror).unwrap();

    let cfg = Config::new(&src, &nested_mirror);
    let err = Watcher::new(cfg).err().expect("expected NestedPaths error");
    assert!(matches!(err, Error::NestedPaths { .. }));
}

#[test]
fn sync_once_respects_gitignore_and_nested_rules() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(src.join("node_modules/pkg")).unwrap();
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::create_dir_all(src.join(".git/info")).unwrap();

    fs::write(
        src.join(".gitignore"),
        "*.log\nnode_modules/\n/root_only.tmp\n",
    )
    .unwrap();
    fs::write(src.join(".git/info/exclude"), "*.local\n").unwrap();
    fs::write(src.join("sub/.gitignore"), "!keep.log\nsecret.txt\n").unwrap();

    fs::write(src.join("main.rs"), "fn main() {}\n").unwrap();
    fs::write(src.join("app.log"), "ignored\n").unwrap();
    fs::write(src.join("root_only.tmp"), "ignored\n").unwrap();
    fs::write(src.join("dev.local"), "ignored\n").unwrap();
    fs::write(src.join("node_modules/pkg/index.js"), "ignored\n").unwrap();
    fs::write(src.join("sub/root_only.tmp"), "kept\n").unwrap();
    fs::write(src.join("sub/app.log"), "ignored\n").unwrap();
    fs::write(src.join("sub/keep.log"), "kept via negation\n").unwrap();
    fs::write(src.join("sub/secret.txt"), "ignored by nested\n").unwrap();

    let cfg = Config::new(&src, &dst);
    let commit = Watcher::sync_once(cfg).unwrap().expect("expected commit");
    assert!(commit.files_changed >= 3);

    assert!(dst.join("main.rs").exists());
    assert!(dst.join("sub/root_only.tmp").exists());
    assert!(dst.join("sub/keep.log").exists());

    assert!(!dst.join("app.log").exists());
    assert!(!dst.join("root_only.tmp").exists());
    assert!(!dst.join("dev.local").exists());
    assert!(!dst.join("node_modules").exists());
    assert!(!dst.join("sub/app.log").exists());
    assert!(!dst.join("sub/secret.txt").exists());
}

#[test]
fn monitor_respects_gitignore_and_reloads_on_live_edit() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(src.join("build")).unwrap();

    fs::write(src.join(".gitignore"), "*.log\n").unwrap();
    fs::write(src.join("kept.txt"), "hello\n").unwrap();
    fs::write(src.join("ignored.log"), "nope\n").unwrap();
    fs::write(src.join("build/out.txt"), "artifact\n").unwrap();

    let mut cfg = Config::new(&src, &dst);
    cfg.debounce_ms = 100;
    cfg.max_wait_ms = 500;
    cfg.min_interval_ms = 20;

    let commits = Arc::new(AtomicUsize::new(0));
    let commits_cb = Arc::clone(&commits);

    let mut watcher = Watcher::new(cfg).unwrap();
    watcher.set_callbacks(Callbacks {
        on_commit: Some(Arc::new(move |_| {
            commits_cb.fetch_add(1, Ordering::SeqCst);
        })),
        on_error: None,
    });
    let control = watcher.control();
    let handle = thread::spawn(move || watcher.run_blocking().unwrap());

    // Initial sync: kept.txt and build/out.txt are mirrored, ignored.log is not.
    wait_for_commits(&commits, 1, Duration::from_secs(5));
    assert!(dst.join("kept.txt").exists());
    assert!(dst.join("build/out.txt").exists());
    assert!(!dst.join("ignored.log").exists());

    // Edit .gitignore to ignore build/ and un-ignore *.log (remove *.log).
    fs::write(src.join(".gitignore"), "build/\n").unwrap();

    // Watcher should reload .gitignore, prune build/, and sync ignored.log.
    wait_for_commits(&commits, 2, Duration::from_secs(5));
    assert!(
        !dst.join("build").exists(),
        "build/ should be pruned after adding to .gitignore"
    );
    assert!(
        dst.join("ignored.log").exists(),
        "ignored.log should appear after removing *.log from .gitignore"
    );

    // New files under newly ignored build/ should not be synced.
    fs::write(src.join("build/new.txt"), "still ignored\n").unwrap();
    fs::write(src.join("kept.txt"), "updated\n").unwrap();
    wait_for_commits(&commits, 3, Duration::from_secs(5));
    assert!(!dst.join("build/new.txt").exists());
    assert_eq!(
        fs::read_to_string(dst.join("kept.txt")).unwrap(),
        "updated\n"
    );

    control.request_stop();
    handle.join().unwrap();
}

#[test]
fn sync_once_does_not_recurse_into_submodules_or_nested_repos() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(src.join(".git")).unwrap();
    fs::create_dir_all(src.join("libs/sub/deep")).unwrap();
    fs::create_dir_all(src.join("libs/uninit")).unwrap();
    fs::create_dir_all(src.join("vendor/nested/.git")).unwrap();

    fs::write(src.join("root.txt"), "root\n").unwrap();
    fs::write(
        src.join(".gitmodules"),
        "[submodule \"libs/sub\"]\n\tpath = libs/sub\n\turl = ../sub\n\
         [submodule \"libs/uninit\"]\n\tpath = libs/uninit\n\turl = ../uninit\n",
    )
    .unwrap();
    // Initialized submodule uses a `.git` gitfile.
    fs::write(
        src.join("libs/sub/.git"),
        "gitdir: ../../.git/modules/libs/sub\n",
    )
    .unwrap();
    fs::write(src.join("libs/sub/sub.txt"), "inside submodule\n").unwrap();
    fs::write(src.join("libs/sub/deep/a.txt"), "deep inside submodule\n").unwrap();
    // Nested standalone git repo uses a `.git/` directory.
    fs::write(src.join("vendor/nested/nested.txt"), "inside nested repo\n").unwrap();

    let cfg = Config::new(&src, &dst);
    let commit = Watcher::sync_once(cfg).unwrap().expect("expected commit");
    assert!(commit.files_changed >= 2);

    assert!(dst.join("root.txt").exists());
    assert!(dst.join(".gitmodules").exists());
    assert!(
        !dst.join("libs/sub").exists(),
        "initialized submodule must not be mirrored"
    );
    assert!(
        !dst.join("libs/uninit").exists(),
        "uninitialized submodule must not be mirrored"
    );
    assert!(
        !dst.join("vendor/nested").exists(),
        "nested git repo must not be mirrored"
    );

    // Watching a submodule directly (where source_root/.git is a gitfile) MUST still work
    // for the submodule's own files while skipping any nested submodule inside it.
    let sub_dst = tmp.path().join("sub_dst");
    fs::create_dir_all(src.join("libs/sub/inner_sub")).unwrap();
    fs::write(
        src.join("libs/sub/inner_sub/.git"),
        "gitdir: ../../../.git/modules/inner\n",
    )
    .unwrap();
    fs::write(src.join("libs/sub/inner_sub/inner.txt"), "inner\n").unwrap();

    let sub_cfg = Config::new(src.join("libs/sub"), &sub_dst);
    Watcher::sync_once(sub_cfg)
        .unwrap()
        .expect("expected submodule commit");
    assert!(sub_dst.join("sub.txt").exists());
    assert!(sub_dst.join("deep/a.txt").exists());
    assert!(
        !sub_dst.join("inner_sub").exists(),
        "nested submodule inside watched submodule must not be mirrored"
    );
}

#[test]
fn monitor_ignores_submodule_edits_and_prunes_dynamic_nested_repo() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(src.join("libs/sub")).unwrap();
    fs::write(
        src.join("libs/sub/.git"),
        "gitdir: ../../.git/modules/sub\n",
    )
    .unwrap();
    fs::write(src.join("libs/sub/a.txt"), "sub v1\n").unwrap();
    fs::write(src.join("root.txt"), "root v1\n").unwrap();

    let mut cfg = Config::new(&src, &dst);
    cfg.debounce_ms = 100;
    cfg.max_wait_ms = 400;
    cfg.min_interval_ms = 20;

    let commits = Arc::new(AtomicUsize::new(0));
    let commits_cb = Arc::clone(&commits);

    let mut watcher = Watcher::new(cfg).unwrap();
    watcher.set_callbacks(Callbacks {
        on_commit: Some(Arc::new(move |_| {
            commits_cb.fetch_add(1, Ordering::SeqCst);
        })),
        on_error: None,
    });
    let control = watcher.control();
    let handle = thread::spawn(move || watcher.run_blocking().unwrap());

    // Initial commit captures root.txt only.
    wait_for_commits(&commits, 1, Duration::from_secs(5));
    assert!(dst.join("root.txt").exists());
    assert!(!dst.join("libs/sub").exists());

    // Edits inside the submodule must not be mirrored or trigger commits.
    fs::write(src.join("libs/sub/a.txt"), "sub v2\n").unwrap();
    fs::write(src.join("libs/sub/b.txt"), "sub new\n").unwrap();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(commits.load(Ordering::SeqCst), 1);
    assert!(!dst.join("libs/sub").exists());

    // Create a normal directory, let it sync, then initialize a `.git` marker inside it.
    fs::create_dir_all(src.join("dynamic_sub")).unwrap();
    fs::write(src.join("dynamic_sub/file.txt"), "hello\n").unwrap();
    wait_for_commits(&commits, 2, Duration::from_secs(5));
    assert!(dst.join("dynamic_sub/file.txt").exists());

    fs::create_dir_all(src.join("dynamic_sub/.git")).unwrap();
    wait_for_commits(&commits, 3, Duration::from_secs(5));
    assert!(
        !dst.join("dynamic_sub").exists(),
        "directory that becomes a nested git repo should be pruned from mirror"
    );

    control.request_stop();
    handle.join().unwrap();
}
