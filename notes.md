

now that we have the base tool, we want convenience wrapper:

* `git watch <branch_fs_watch>` - Sets up a watcher that lives in ~/.git-watchers/ for the current branch. It pushes to the local git repo as a new branch named `<branch_fs_watch>`
* `git watch <remote> <branch_fs_watch>` - Sets up a watcher that lives in ~/.git-watchers/ for the current branch. It pushes to the remote git repo as a new branch named `<branch_fs_watch>`
* `git watch --list` - Lists all active watchers.
* `git watch --remote` - Lists all active watchers, including those on remotes.
* `git watch --off` - Kills the current watcher.
* `git watch --off --remote` - Kills the current watcher on the remote.

The daemons should be one-off (not restarted automatically) and managed as a simply nohup process with logs and pidfile also under ~/.git-watchers/ by the wrapper. 
