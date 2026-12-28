/**
 * The local bash (no daemon; the only bash of a one-shot run): a timeout or an
 * abort takes the whole process group down and does not wait for a pipe a
 * surviving descendant still holds.
 */
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import type { ExtensionToolContext } from "@earendil-works/pi-coding-agent";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createBashOverride } from "../../src/bash-override";

let dir: string;
beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "pf-kill-"));
});
afterEach(() => {
  // Only what these tests started: a pid one recorded, still running our script.
  for (const name of ["pid", "a", "b"]) {
    const pid = recordedPid(name);
    if (!pid || !alive(pid)) continue;
    // It can exit at any point from here: ps then fails, and kill finds no process.
    const ps = spawnSync("ps", ["-o", "command=", "-p", String(pid)], { encoding: "utf8" });
    if (ps.status !== 0 || !ps.stdout.includes(dir)) continue;
    try {
      process.kill(pid, "SIGKILL");
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ESRCH") throw error;
    }
  }
  rmSync(dir, { recursive: true, force: true });
});

const pidFile = (name = "pid") => join(dir, name);
const recordedPid = (name = "pid") => (existsSync(pidFile(name)) ? Number(readFileSync(pidFile(name), "utf8")) : 0);
function alive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

/** A shell command whose grandchild records its pid and lives for 8 s. */
function command({ leavesGroup = false } = {}): string {
  const script = join(dir, "grandchild.cjs");
  writeFileSync(script, `require("node:fs").writeFileSync(${JSON.stringify(pidFile())}, String(process.pid));
setTimeout(() => {}, 8000);`);
  if (!leavesGroup) return `'${process.execPath}' '${script}'; echo end`;
  const launcher = join(dir, "launcher.cjs");
  writeFileSync(launcher, `require("node:child_process").spawn(process.execPath, [${JSON.stringify(script)}], { detached: true, stdio: "inherit" }).unref();`);
  return `'${process.execPath}' '${launcher}'; sleep 8`;
}

function run(input: { command: string; timeout?: number }, signal?: AbortSignal) {
  const tool = createBashOverride({
    getClient: () => null,
    config: { foregroundBudgetMs: 20_000 },
    home: dir,
    sessionEnv: () => ({}),
  } as never);
  return tool.execute("call", input, signal, undefined, { cwd: dir } as ExtensionToolContext);
}

describe.skipIf(process.platform === "win32")("local bash: timeout and abort", () => {
  it("returns at the timeout and leaves no grandchild", async () => {
    const started = Date.now();
    await expect(run({ command: command(), timeout: 1 })).rejects.toThrow("Command timed out after 1 seconds");
    expect(Date.now() - started).toBeLessThan(3000);
    await vi.waitFor(() => expect(alive(recordedPid())).toBe(false));
  }, 20_000);

  it("returns on abort and leaves no grandchild", async () => {
    const abort = new AbortController();
    const call = run({ command: command() }, abort.signal);
    call.catch(() => {});
    await vi.waitFor(() => expect(recordedPid()).toBeGreaterThan(0), { timeout: 5000 });
    const aborted = Date.now();
    abort.abort();
    await expect(call).rejects.toThrow("Command aborted");
    expect(Date.now() - aborted).toBeLessThan(2000);
    await vi.waitFor(() => expect(alive(recordedPid())).toBe(false));
  }, 20_000);

  it("does not wait for a descendant that left the group and holds the pipes", async () => {
    const started = Date.now();
    await expect(run({ command: command({ leavesGroup: true }), timeout: 2 })).rejects.toThrow("Command timed out");
    expect(Date.now() - started).toBeLessThan(4000);
  }, 20_000);

  it("passes a SIGINT on to every running command and still dies of it", async () => {
    const script = join(dir, "grandchild.cjs");
    writeFileSync(script, `require("node:fs").writeFileSync(process.argv[2], String(process.pid));
setTimeout(() => {}, 8000);`);
    // $$ is the shell, the pid the tool spawned; the script is its child.
    const shellCommand = (name: string) =>
      `echo $$ > '${pidFile(`shell-${name}`)}'; '${process.execPath}' '${script}' '${pidFile(name)}'; echo end`;
    const runner = spawn(
      process.execPath,
      [resolve("node_modules/vite-node/vite-node.mjs"), resolve("tests/fixtures/run-local-bash.ts"),
        JSON.stringify({ cwd: dir, commands: [shellCommand("a"), shellCommand("b")] })],
      { stdio: ["ignore", "ignore", "inherit"] },
    );
    const ended = new Promise<NodeJS.Signals | null>((done) => runner.on("exit", (_code, signal) => done(signal)));
    try {
      await vi.waitFor(() => expect(recordedPid("a") && recordedPid("b")).toBeGreaterThan(0), { timeout: 15_000 });
      runner.kill("SIGINT");
      expect(await ended).toBe("SIGINT");
      await vi.waitFor(() => {
        const running = ["a", "b", "shell-a", "shell-b"].filter((name) => alive(recordedPid(name)));
        expect(running).toEqual([]);
      });
    } finally {
      if (runner.exitCode === null && runner.signalCode === null) runner.kill("SIGKILL");
    }
  }, 30_000);

  it("listens for SIGINT only while a local command runs", async () => {
    const before = process.listenerCount("SIGINT");
    const first = run({ command: command(), timeout: 1 });
    const second = run({ command: "echo quick" });
    expect(process.listenerCount("SIGINT")).toBe(before + 1);
    await second;
    expect(process.listenerCount("SIGINT")).toBe(before + 1);
    await expect(first).rejects.toThrow("Command timed out");
    expect(process.listenerCount("SIGINT")).toBe(before);
  }, 20_000);
});
