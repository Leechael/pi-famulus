import { mkdirSync, mkdtempSync, rmSync, symlinkSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { collectStorageReport, type StorageReport } from "../../src/storage-report";
import { loadPiTui } from "../../src/tui/pi-tui-load";
import { formatStorageRows, sessionRetentionText, storagePage } from "../../src/tui/storage-page";

let root: string;
let home: string;
let legacy: string;

beforeEach(() => {
  root = mkdtempSync(join(tmpdir(), "pi-famulus-storage-"));
  home = join(root, "home");
  legacy = join(root, "pi-sessions");
});
afterEach(() => rmSync(root, { recursive: true, force: true }));

function put(base: string, path: string, bytes: number): string {
  const full = join(base, path);
  mkdirSync(dirname(full), { recursive: true });
  writeFileSync(full, "x".repeat(bytes));
  return full;
}

const NOW = Date.UTC(2026, 11, 28);
const usage = (files: number, bytes: number, complete = true) => ({ files, bytes, complete });

function populate(): void {
  const old = put(home, "agents/sessions/2026-11-01T00-00-00-000Z_ch_00000001.jsonl", 100);
  utimesSync(old, new Date(NOW - 10 * 86_400_000), new Date(NOW - 10 * 86_400_000));
  const fresh = put(home, "agents/sessions/2026-12-01T00-00-00-000Z_ch_00000002.jsonl", 50);
  utimesSync(fresh, new Date(NOW - 3_600_000), new Date(NOW - 3_600_000));
  put(home, "agents/ch_00000001.json", 10);
  put(home, "agents/ch_00000002.json", 11);
  put(home, "agents/prompts/ch_00000001.md", 7);
  put(home, "sessions/s1/agents/ch_00000001.json", 20);
  put(home, "sessions/s1/agents/ch_00000001.jsonl", 30);
  put(home, "sessions/s1/tasks/sh_1.output", 40);
  put(home, "sessions/s2/tasks/sh_2.output", 2);
  put(home, "sessions/s2/health.json", 1);
  put(home, "manager.log", 5);
  put(home, "manager.log.1", 6);
  put(home, "events.jsonl", 3);
  put(home, "config.json", 4);
  put(home, "trash/s0/tasks/sh_0.output", 9);
  put(home, "trash/s9/x", 1);
}

const scan = (opts = {}) => collectStorageReport(home, legacy, { now: () => NOW, ...opts });

describe("storage report", () => {
  it("counts and sizes every store", async () => {
    populate();
    // Legacy files sit in pi's per-cwd directories, or flat when sessionDir is configured.
    put(legacy, "--work-a--/2026-10-01T00-00-00-000Z_ch_0a1b2c3d.jsonl", 200);
    put(legacy, "2026-10-01T00-00-00-000Z_ch_ffffffff.jsonl", 1);
    expect(await scan()).toEqual({
      archive: { ...usage(2, 150), oldestAgeMs: 10 * 86_400_000 },
      control: usage(2, 28),
      sessionDirs: 2,
      sessionsSkipped: false,
      agentFiles: usage(2, 50),
      taskFiles: usage(2, 42),
      logs: usage(3, 14),
      trash: { entries: 2, complete: true },
      legacy: usage(2, 201),
      total: usage(16, 299),
    });
  });

  it("reports missing directories as empty stores", async () => {
    expect(await scan()).toEqual({
      archive: usage(0, 0),
      control: usage(0, 0),
      sessionDirs: 0,
      sessionsSkipped: false,
      agentFiles: usage(0, 0),
      taskFiles: usage(0, 0),
      logs: usage(0, 0),
      trash: { entries: 0, complete: true },
      legacy: usage(0, 0),
      total: usage(0, 0),
    });
  });

  it("counts only files named for a hosted child as legacy", async () => {
    put(legacy, "--w--/2026-10-01T00-00-00-000Z_ch_0a1b2c3d.jsonl", 8);
    put(legacy, "--w--/2026-10-01T00-00-00-000Z_7f3e9a10-1111-2222-3333-444455556666.jsonl", 100);
    put(legacy, "--w--/ch_0a1b2c3d.jsonl", 100);
    put(legacy, "--w--/2026-10-01T00-00-00-000Z_ch_0a1b2c3d.jsonl.bak", 100);
    put(legacy, "--w--/deeper/2026-10-01T00-00-00-000Z_ch_0a1b2c3d.jsonl", 100);
    expect((await scan()).legacy).toEqual(usage(1, 8));
  });

  it("still counts session directories but does not size more than the limit", async () => {
    populate();
    const report = await scan({ sessionLimit: 1 });
    expect(report.sessionDirs).toBe(2);
    expect(report.sessionsSkipped).toBe(true);
    expect(report.agentFiles).toEqual(usage(0, 0, false));
    expect(report.taskFiles).toEqual(usage(0, 0, false));
    expect(report.total.complete).toBe(false);
    expect(report.archive).toMatchObject(usage(2, 150));
  });

  it("marks what it could not finish as lower bounds when the budget runs out", async () => {
    populate();
    let ticks = 0;
    // Every look at the clock takes a second.
    const report = await scan({ now: () => NOW + ticks++ * 1000, budgetMs: 3000 });
    expect(report.sessionDirs).toBe(2);
    expect(report.total.complete).toBe(false);
    expect(report.total.bytes).toBeLessThan(299);
    expect(report.taskFiles.complete).toBe(false);
  });

  it("stops when the signal is aborted", async () => {
    populate();
    const report = await scan({ signal: AbortSignal.abort() });
    expect(report.total).toEqual(usage(0, 0, false));
    expect(report.archive.complete).toBe(false);
  });

  it.skipIf(process.platform === "win32")("does not follow symlinks", async () => {
    put(root, "outside/big", 1000);
    mkdirSync(home, { recursive: true });
    symlinkSync(join(root, "outside"), join(home, "linked"));
    expect((await scan()).total).toEqual(usage(0, 0));
  });
});

describe("storage page", () => {
  const store = (files: number, bytes: number, complete = true) => ({ files, bytes, complete });
  const report: StorageReport = {
    archive: { ...store(1240, 3 * 1024 ** 3 + 200 * 1024 ** 2), oldestAgeMs: 41 * 86_400_000 },
    control: store(64, 1_572_864),
    sessionDirs: 112_340,
    sessionsSkipped: true,
    agentFiles: store(0, 0, false),
    taskFiles: store(0, 0, false),
    logs: store(5, 20 * 1024 ** 2),
    trash: { entries: 1, complete: true },
    legacy: store(12, 4096, false),
    total: store(9000, 5 * 1024 ** 3, false),
  };

  it("shows the numbers with their units, bounds and what was not sized", () => {
    expect(formatStorageRows(report, "60d (default)")).toEqual([
      ["Subagent session archive", "1,240 files · 3.2 GB · oldest 41d · retention 60d (default)"],
      ["Hosted control records", "64 records · 1.5 MB · cap 256"],
      ["Session directories", "112,340"],
      ["Agent records, transcripts", "not sized (112,340 session directories)"],
      ["Task artifacts", "not sized (112,340 session directories)"],
      ["Logs", "20.0 MB"],
      ["Pending deletion", "1 entry"],
      ["Legacy child sessions", "at least 12 files · 4.0 KB"],
      ["Home total", "at least 5.0 GB"],
    ]);
  });

  it("shows the configured retention, else the labelled default", () => {
    mkdirSync(home, { recursive: true });
    const config = join(home, "config.json");
    expect(sessionRetentionText(config)).toBe("60d (default)");
    writeFileSync(config, '{"subagentSessionRetention":"14d"}');
    expect(sessionRetentionText(config)).toBe("14d");
  });

  it.each([
    ["an empty string", '""'],
    ["not a duration", '"soon"'],
    ["a number", "14"],
    ["an object", "{}"],
    ["an unknown unit", '"2w"'],
  ])("shows the default the daemon falls back to for %s", (_label, value) => {
    mkdirSync(home, { recursive: true });
    const config = join(home, "config.json");
    writeFileSync(config, `{"subagentSessionRetention":${value}}`);
    expect(sessionRetentionText(config)).toBe("60d (default)");
  });

  it("aborts the scan when closed", () => {
    let signal: AbortSignal | undefined;
    let closed = false;
    const page = storagePage(
      { tui: loadPiTui()!, theme: { fg: (_c, text) => text }, requestRender: () => {} },
      { home, legacyDir: legacy, retention: "60d", collect: (s) => ((signal = s), new Promise(() => {})) },
      () => (closed = true),
    );
    expect(page.render(80).join("\n")).toContain("Scanning");
    page.handleInput("\x1b");
    expect([signal?.aborted, closed]).toEqual([true, true]);
  });
});
