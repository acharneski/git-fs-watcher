import { spawn, type ChildProcess } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync } from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import type { Page } from "@playwright/test";

export interface TtydSessionOptions {
  cwd?: string;
  binDirs?: string[];
  env?: Record<string, string>;
  fontSize?: number;
  theme?: Record<string, string>;
  command?: string[];
  prompt?: string;
}

export interface RunningTtyd {
  url: string;
  port: number;
  tempRoot: string;
  workDir: string;
  homeDir: string;
  stop: () => Promise<void>;
}

async function getFreePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      if (!addr || typeof addr === "string") {
        reject(new Error("Failed to allocate ephemeral port"));
        return;
      }
      const { port } = addr;
      srv.close(() => resolve(port));
    });
  });
}

async function waitForHttpReady(url: string, timeoutMs = 10_000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(url);
      if (res.ok) return;
    } catch {
      // Retry until ttyd binds
    }
    await new Promise((r) => setTimeout(r, 100));
  }
  throw new Error(`ttyd did not become ready at ${url} within ${timeoutMs}ms`);
}

export async function startTtydTerminal(
  options: TtydSessionOptions = {},
): Promise<RunningTtyd> {
  const port = await getFreePort();
  const tempRoot = mkdtempSync(path.join(os.tmpdir(), "cognotik-ttyd-"));
  const homeDir = path.join(tempRoot, "home");
  const workDir = options.cwd ?? path.join(tempRoot, "work");
  mkdirSync(homeDir, { recursive: true });
  mkdirSync(workDir, { recursive: true });

  const fontSize = options.fontSize ?? 19;
  const xtermTheme = options.theme ?? {
    background: "#0d1117",
    foreground: "#e6edf3",
    cursor: "#58a6ff",
    selectionBackground: "#264f78",
  };

  const ttydArgs = [
    "-i",
    "127.0.0.1",
    "-p",
    String(port),
    "-W",
    "-t",
    `fontSize=${fontSize}`,
    "-t",
    "fontFamily=JetBrains Mono, Fira Code, ui-monospace, SFMono-Regular, monospace",
    "-t",
    `theme=${JSON.stringify(xtermTheme)}`,
    "-t",
    "disableLeaveAlert=true",
    "-t",
    "cursorBlink=true",
    "--",
    ...(options.command ?? ["bash", "--norc", "--noprofile"]),
  ];

  const pathParts = [
    ...(options.binDirs ?? []),
    path.join(homeDir, ".local", "bin"),
    process.env.PATH ?? "/usr/local/bin:/usr/bin:/bin",
  ];

  const child: ChildProcess = spawn("ttyd", ttydArgs, {
    cwd: workDir,
    detached: true,
    stdio: "ignore",
    env: {
      HOME: homeDir,
      PATH: pathParts.join(path.delimiter),
      TERM: "xterm-256color",
      LANG: "C.UTF-8",
      PS1: options.prompt ?? "\\[\\e[32m\\]$\\[\\e[0m\\] ",
      ...options.env,
    },
  });

  const url = `http://127.0.0.1:${port}/`;
  await waitForHttpReady(url);

  const stop = async (): Promise<void> => {
    if (child.pid && !child.killed) {
      try {
        process.kill(-child.pid, "SIGTERM");
      } catch {
        child.kill("SIGTERM");
      }
      await new Promise((r) => setTimeout(r, 250));
      try {
        process.kill(-child.pid, "SIGKILL");
      } catch {
        // Already exited
      }
    }
    rmSync(tempRoot, { recursive: true, force: true });
  };

  return { url, port, tempRoot, workDir, homeDir, stop };
}

export async function readTerminalText(page: Page): Promise<string> {
  return page.evaluate(() => {
    const term = (
      window as unknown as {
        term?: {
          buffer?: {
            active?: {
              length: number;
              getLine: (
                i: number,
              ) => { translateToString: (trimRight?: boolean) => string } | undefined;
            };
          };
        };
      }
    ).term;
    if (term?.buffer?.active) {
      const buf = term.buffer.active;
      const lines: string[] = [];
      for (let i = 0; i < buf.length; i++) {
        const line = buf.getLine(i);
        if (line) lines.push(line.translateToString(true));
      }
      return lines.join("\n").trimEnd();
    }
    return document.querySelector(".xterm-rows")?.textContent ?? "";
  });
}

export async function waitForTerminalMatch(
  page: Page,
  matcher: string | RegExp,
  timeoutMs = 15_000,
): Promise<string> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const text = await readTerminalText(page);
    const matched =
      typeof matcher === "string" ? text.includes(matcher) : matcher.test(text);
    if (matched) return text;
    await page.waitForTimeout(100);
  }
  const finalText = await readTerminalText(page);
  throw new Error(
    `Timed out waiting for terminal output matching ${String(matcher)}.\nLast buffer:\n${finalText}`,
  );
}

export async function openTtyd(
  page: Page,
  ttydUrl: string,
  promptMatcher: string | RegExp = /\$\s*$/,
): Promise<void> {
  await page.goto(ttydUrl);
  await page.locator(".xterm-screen").waitFor({ state: "visible" });
  await waitForTerminalMatch(page, promptMatcher);
  await page.locator(".xterm-screen").click();
}

export async function runTerminalCommand(
  page: Page,
  command: string,
  options: {
    paced: boolean;
    waitFor?: string | RegExp;
    timeoutMs?: number;
    charDelayMs?: number;
  },
): Promise<string> {
  const delay = options.paced ? (options.charDelayMs ?? 45) : 0;
  await page.keyboard.type(command, { delay });
  if (options.paced) await page.waitForTimeout(200);
  await page.keyboard.press("Enter");
  if (options.waitFor) {
    return waitForTerminalMatch(page, options.waitFor, options.timeoutMs);
  }
  return readTerminalText(page);
}
