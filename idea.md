idea: run a daemon that mirrors a file tree to another file tree using hardlinks so that we can make it content identical but git it its own git repo. we monitor inotify fs events, with a configurable collection timing, and when files change/add/delete we trigger an autocommit on the repo. the idea is to cature the data change over time in a backup store at reasonable storage cost and user attention. 


architecture: c-linkable rust with a cli for linux systems
