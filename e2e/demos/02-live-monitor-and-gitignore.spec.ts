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
  startMonitor:
    "Start git-fs-watcher monitor with a short debounce timer so rapid edits coalesce into clean automatic commits.",
  editFiles:
    "Edit a tracked source file and write a temporary artifact covered by .gitignore. Only the tracked change is mirrored.",
  inspectHistory:
    "Stop the watcher cleanly with SIGTERM to flush pending changes, then inspect the mirror commit history.",
} as const;

defineEpisode(
  test,
  {
    slug: "02-live-monitor-and-gitignore",
    title: "Episode 2 — Live inotify Monitor & .gitignore Hygiene",
    testTitle: "Episode 2: Live filesystem monitoring, batched commits, and gitignore filtering",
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
        badge: "Episode 2",
        title: "Live Monitor & .gitignore Hygiene",
        subtitle:
          "Watch edits in real time via Linux inotify, batch commits, and automatically skip ignored files.",
        commands: ["git-fs-watcher monitor", "edit + .gitignore", "git -C mirror log"],
      });

      await openTtyd(page, ttyd.url);

      await narrator.speakDuring(page, NARRATION.startMonitor, async () => {
        await runTerminalCommand(
          page,
          "git-fs-watcher monitor --source ./project --mirror ./mirror --debounce 300ms --max-wait 1s --min-interval 200ms > watcher.log 2>&1 & WPID=$!; sleep 1; echo \"Watcher PID: $WPID\"",
          {
            paced,
            waitFor: /Watcher PID: \d+/,
          },
        );
      });
      demo.logCommand(
        "git-fs-watcher monitor --source ./project --mirror ./mirror --debounce 300ms --max-wait 1s &",
      );
      await demo.capture(page, "monitor-started", "Background inotify monitor running.");

      await narrator.speakDuring(page, NARRATION.editFiles, async () => {
        await runTerminalCommand(
          page,
          "echo '// telemetry enabled' >> project/src/main.rs && echo 'scratch' > project/debug.tmp && sleep 1.2 && ls -la mirror/",
          {
            paced,
            waitFor: /src/,
          },
        );
      });
      demo.logCommand(
        "echo '// telemetry enabled' >> project/src/main.rs && echo 'scratch' > project/debug.tmp",
      );
      timeline.mark("edits-mirrored");
      await demo.capture(
        page,
        "gitignore-filtering",
        "Tracked edit mirrored while debug.tmp is excluded by .gitignore.",
      );

      await narrator.speakDuring(page, NARRATION.inspectHistory, async () => {
        await runTerminalCommand(
          page,
          "kill -TERM $WPID && wait $WPID 2>/dev/null || true; git -C mirror log --oneline --stat -n 3",
          {
            paced,
            waitFor: /src\/main\.rs/,
          },
        );
      });
      demo.logCommand("kill -TERM $WPID && git -C mirror log --oneline --stat -n 3");
      await demo.capture(
        page,
        "mirror-history",
        "Auto-committed snapshot history in the independent mirror repository.",
      );

      await showOutroSplash(page, narrator);
    } finally {
      await ttyd.stop();
    }
  },
);
