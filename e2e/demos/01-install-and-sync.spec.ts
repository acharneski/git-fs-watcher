import path from "node:path";
import { test } from "@playwright/test";
import {
  defineEpisode,
  resolveWatcherBinDir,
  seedSampleProject,
  showIntroSplash,
  showOutroSplash,
} from "../fixtures/demoHarness";
import {
  openTtyd,
  runTerminalCommand,
  startTtydTerminal,
} from "../fixtures/ttydHelper";

const NARRATION = {
  intro:
    "git-fs-watcher mirrors a source directory into an independent Git repository using hardlinks, giving you instant versioned snapshots with zero duplicate file storage.",
  versions:
    "After installing, verify both git-fs-watcher and the git-watch subcommand wrapper are on your PATH.",
  sync:
    "Run a one-shot sync to initialize the mirror repository and commit the current project tree.",
  verify:
    "Inspect mirror status and compare file inodes to confirm the source and mirror share the exact same underlying storage.",
} as const;

defineEpisode(
  test,
  {
    slug: "01-install-and-sync",
    title: "Episode 1 — Install, One-Shot Sync & Hardlink Mirror",
    testTitle: "Episode 1: Verify installation, run one-shot sync, and verify hardlinks",
    narrationLines: Object.values(NARRATION),
    autoCursor: false,
  },
  async ({ page, demo, narrator, timeline, paced }) => {
    const ttyd = await startTtydTerminal({
      binDirs: [resolveWatcherBinDir()],
    });
    const sourceDir = path.join(ttyd.workDir, "project");
    seedSampleProject(sourceDir);

    try {
      await showIntroSplash(page, narrator, {
        badge: "Episode 1",
        title: "Install & One-Shot Hardlink Sync",
        subtitle:
          "Verify git-fs-watcher and git-watch, sync a directory into a Git mirror, and confirm shared inodes.",
        commands: ["git-fs-watcher --version", "git-fs-watcher sync", "git-fs-watcher status"],
      });

      await openTtyd(page, ttyd.url);
      await narrator.say(page, NARRATION.intro);

      await narrator.speakDuring(page, NARRATION.versions, async () => {
        await runTerminalCommand(
          page,
          "git-fs-watcher --version && git-watch --version",
          {
            paced,
            waitFor: /git-watch/,
          },
        );
      });
      demo.logCommand("git-fs-watcher --version && git-watch --version");
      await demo.capture(page, "watcher-versions", "Installed git-fs-watcher and git-watch versions.");

      await narrator.speakDuring(page, NARRATION.sync, async () => {
        await runTerminalCommand(
          page,
          "git-fs-watcher sync --source ./project --mirror ./mirror",
          {
            paced,
            waitFor: /\$\s*$/,
          },
        );
      });
      demo.logCommand("git-fs-watcher sync --source ./project --mirror ./mirror");
      timeline.mark("sync-complete");
      await demo.capture(page, "one-shot-sync", "One-shot sync creates and commits the Git mirror.");

      await narrator.speakDuring(page, NARRATION.verify, async () => {
        await runTerminalCommand(
          page,
          "git-fs-watcher status --mirror ./mirror && stat -c '%i %h %n' project/src/main.rs mirror/src/main.rs",
          {
            paced,
            waitFor: /mirror\/src\/main\.rs/,
          },
        );
      });
      demo.logCommand(
        "git-fs-watcher status --mirror ./mirror && stat -c '%i %h %n' project/src/main.rs mirror/src/main.rs",
      );
      await demo.capture(
        page,
        "status-and-inodes",
        "Mirror status and matching inode numbers confirming zero-copy hardlinks.",
      );

      await showOutroSplash(page, narrator);
    } finally {
      await ttyd.stop();
    }
  },
);
