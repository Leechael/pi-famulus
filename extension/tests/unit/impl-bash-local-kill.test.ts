/**
 * The local bash (no daemon; the only bash of a one-shot run): a timeout or an
 * abort takes the whole process group down and does not wait for a pipe a
 * surviving descendant still holds.
 */
import { execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { ExtensionToolContext } from "@earendil-works/pi-coding-agent";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createBashOverride } from "../../src/bash-override";

let dir: string;
beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "pf-kill-"));
});
afterEach(() => {
  // Only what these tests started: the pid it recorded, still running our script.
  const pid = recordedPid();
  if (pid && alive(pid) && execFileSync("ps", ["-o", "command=", "-p", String(pid)]).toString().includes(dir)) {
    process.kill(pid, "SIGKILL");
  }
  rmSync(dir, { recursive: true, force: true });
});

const pidFile = () => join(dir, "pid");
const recordedPid = () => (existsSync(pidFile()) ? Number(readFileSync(pidFile(), "utf8")) : 0);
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
});
