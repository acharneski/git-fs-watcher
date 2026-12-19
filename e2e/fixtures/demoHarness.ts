import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import path from "node:path";
import { createDemoHarness } from "@cognotik/e2e-demo-kit";

export const REPO_ROOT = path.resolve(import.meta.dirname, "..", "..");

export function resolveWatcherBinDir(): string {
  const releaseDir = path.join(REPO_ROOT, "target", "release");
  if (existsSync(path.join(releaseDir, "git-fs-watcher"))) return releaseDir;
  const debugDir = path.join(REPO_ROOT, "target", "debug");
  if (existsSync(path.join(debugDir, "git-fs-watcher"))) return debugDir;
  throw new Error(
    `git-fs-watcher binary not found in ${releaseDir} or ${debugDir}. Run \`cargo build\` first.`,
  );
}

export const harness = createDemoHarness({
  projectName: "git-fs-watcher",
  brandLabel: "git-fs-watcher · Hardlink Git Mirror",
  repoRoot: REPO_ROOT,
  repoUrl: "https://github.com/acharneski/git-fs-watcher",
  installCmd:
    "curl -fsSL https://raw.githubusercontent.com/acharneski/git-fs-watcher/main/install.sh | sh",
  defaultTheme: "dark",
  startServer: async () => ({
    url: "about:blank",
    port: 0,
    stop: async () => {},
  }),
});

export const {
  DEMO_ROOT,
  SERIES_DIR,
  setupEpisode,
  defineEpisode,
  showIntroSplash,
  showOutroSplash,
  buildSeriesIndex,
} = harness;

export function seedSampleProject(dir: string): void {
  mkdirSync(path.join(dir, "src"), { recursive: true });
  writeFileSync(path.join(dir, ".gitignore"), "build/\n*.tmp\n", "utf8");
  writeFileSync(
    path.join(dir, "README.md"),
    "# Sensor Service\nLive filesystem mirror demo.\n",
    "utf8",
  );
  writeFileSync(
    path.join(dir, "src", "main.rs"),
    "fn main() {\n    println!(\"sensor online\");\n}\n",
    "utf8",
  );
}

export function seedGitRepo(dir: string): void {
  seedSampleProject(dir);
  const env = {
    ...process.env,
    GIT_AUTHOR_NAME: "Demo Developer",
    GIT_AUTHOR_EMAIL: "dev@example.com",
    GIT_COMMITTER_NAME: "Demo Developer",
    GIT_COMMITTER_EMAIL: "dev@example.com",
  };
  execFileSync("git", ["-C", dir, "init", "-b", "main"], { env, stdio: "ignore" });
  execFileSync("git", ["-C", dir, "add", "."], { env, stdio: "ignore" });
  execFileSync("git", ["-C", dir, "commit", "-m", "Initial project commit"], {
    env,
    stdio: "ignore",
  });
}
