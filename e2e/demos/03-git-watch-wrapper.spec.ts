import path from "node:path";
import { test } from "@playwright/test";
import {
  defineEpisode,
  resolveWatcherBinDir,
  seedGitRepo,
  showIntroSplash,
  showOutroSplash,
} from "../fixtures/demoHarness";
import {
  openTtyd,
  runTerminalCommand,
  startTtydTerminal,
} from "../fixtures/ttydHelper";

const NARRATION = {
  startWatch:
    "Inside any Git repository, git watch starts a background watcher that pushes automatic snapshots to a dedicated branch without touching your working branch.",
  listWatch:
    "Use git watch --list to inspect active watchers, and edit a file to trigger an automatic snapshot push.",
  inspectAndStop:
    "Verify the new snapshot commits on the auto-snapshot branch, then stop the background watcher cleanly with git watch --off.",
} as const;

defineEpisode(
  test,
  {
    slug: "03-git-watch-wrapper",
    title: "Episode 3 — git watch Convenience Wrapper",
    testTitle: "Episode 3: Start, list, inspect, and stop a background watcher with git watch",
    narrationLines: Object.values(NARRATION),
    autoCursor: false,
  },
  async ({ page, demo, narrator, timeline, paced }) => {
    const ttyd = await startTtydTerminal({
      binDirs: [resolveWatcherBinDir()],
    });
    const repoDir = path.join(ttyd.workDir, "repo");
    const watchersDir = path.join(ttyd.tempRoot, "git-watchers");
    seedGitRepo(repoDir);

    try {
      await showIntroSplash(page, narrator, {
        badge: "Episode 3",
        title: "The git watch Subcommand",
        subtitle:
          "Manage background filesystem watchers directly from Git with automatic branch snapshots.",
        commands: ["git watch auto-snapshot", "git watch --list", "git watch --off"],
      });

      await openTtyd(page, ttyd.url);
      await runTerminalCommand(
        page,
        `export GIT_WATCHERS_DIR="${watchersDir}" && cd "${repoDir}" && clear`,
        {
          paced: false,
          waitFor: /\$\s*$/,
        },
      );

      await narrator.speakDuring(page, NARRATION.startWatch, async () => {
        await runTerminalCommand(
          page,
          "git watch auto-snapshot --debounce 300ms --max-wait 1s --min-interval 200ms",
          {
            paced,
            waitFor: /\$\s*$/,
          },
        );
      });
      demo.logCommand("git watch auto-snapshot --debounce 300ms --max-wait 1s");
      await demo.capture(page, "git-watch-start", "Starting a background watcher via git watch.");

      await narrator.speakDuring(page, NARRATION.listWatch, async () => {
        await runTerminalCommand(
          page,
          "git watch --list && echo 'pub fn tick() {}' >> src/main.rs && sleep 1.5",
          {
            paced,
            waitFor: /auto-snapshot/,
          },
        );
      });
      demo.logCommand("git watch --list && echo 'pub fn tick() {}' >> src/main.rs");
      timeline.mark("git-watch-list");
      await demo.capture(page, "git-watch-list", "Active watcher listed by git watch --list.");

      await narrator.speakDuring(page, NARRATION.inspectAndStop, async () => {
        await runTerminalCommand(
          page,
          "git watch --off && git log --oneline auto-snapshot -n 3",
          {
            paced,
            waitFor: /auto-snapshot|watcher|sync|snapshot|Initial|[0-9a-f]{7}/i,
          },
        );
      });
      demo.logCommand("git watch --off && git log --oneline auto-snapshot -n 3");
      await demo.capture(
        page,
        "git-watch-off",
        "Watcher stopped cleanly and auto-snapshot branch history verified.",
      );

      await showOutroSplash(page, narrator);
    } finally {
      await ttyd.stop();
    }
  },
);
