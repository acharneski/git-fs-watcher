#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "git_fs_watcher.h"

static atomic_int g_commit_count = 0;

static void on_commit(const char *oid, size_t files_changed, void *user_data) {
    (void)user_data;
    int count = atomic_fetch_add(&g_commit_count, 1) + 1;
    printf("[c_host] commit #%d: %.12s (%zu files)\n", count, oid, files_changed);
    fflush(stdout);
}

static void on_error(GfwStatus code, const char *message, void *user_data) {
    (void)user_data;
    fprintf(stderr, "[c_host] error (%d): %s\n", (int)code, message ? message : "(null)");
}

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr, "Usage: %s <source_dir> <mirror_dir>\n", argv[0]);
        return 2;
    }

    printf("[c_host] libgit_fs_watcher version: %s\n", gfw_version());

    const char *excludes[] = {"*.tmp"};
    GfwConfig cfg = gfw_config_default();
    cfg.source_dir = argv[1];
    cfg.mirror_dir = argv[2];
    cfg.debounce_ms = 150;
    cfg.max_wait_ms = 1000;
    cfg.min_interval_ms = 50;
    cfg.exclude_globs = excludes;
    cfg.exclude_globs_len = 1;

    GfwWatcher *watcher = NULL;
    GfwStatus st = gfw_watcher_create(&cfg, &watcher);
    if (st != GFW_OK) {
        fprintf(stderr, "gfw_watcher_create failed (%d): %s\n", (int)st, gfw_last_error());
        return 1;
    }

    st = gfw_watcher_set_callbacks(watcher, on_commit, on_error, NULL);
    if (st != GFW_OK) {
        fprintf(stderr, "gfw_watcher_set_callbacks failed (%d): %s\n", (int)st, gfw_last_error());
        gfw_watcher_destroy(watcher);
        return 1;
    }

    st = gfw_watcher_start(watcher);
    if (st != GFW_OK) {
        fprintf(stderr, "gfw_watcher_start failed (%d): %s\n", (int)st, gfw_last_error());
        gfw_watcher_destroy(watcher);
        return 1;
    }

    /* Give the watcher a moment to complete initial sync, then write a file. */
    usleep(200 * 1000);

    char path[4096];
    snprintf(path, sizeof(path), "%s/hello_from_c.txt", argv[1]);
    FILE *f = fopen(path, "w");
    if (!f) {
        perror("fopen");
        gfw_watcher_destroy(watcher);
        return 1;
    }
    fprintf(f, "hello from C host\n");
    fclose(f);

    /* Wait past debounce window for commit callback. */
    for (int i = 0; i < 30 && atomic_load(&g_commit_count) < 1; ++i) {
        usleep(100 * 1000);
    }

    st = gfw_watcher_flush(watcher);
    if (st != GFW_OK) {
        fprintf(stderr, "gfw_watcher_flush failed (%d)\n", (int)st);
    }

    st = gfw_watcher_stop(watcher);
    if (st != GFW_OK) {
        fprintf(stderr, "gfw_watcher_stop failed (%d): %s\n", (int)st, gfw_last_error());
        gfw_watcher_destroy(watcher);
        return 1;
    }

    gfw_watcher_destroy(watcher);

    int commits = atomic_load(&g_commit_count);
    printf("[c_host] total commits observed: %d\n", commits);
    return commits >= 1 ? 0 : 1;
}
