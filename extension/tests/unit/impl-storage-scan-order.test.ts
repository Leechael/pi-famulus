/**
 * The home's own stores are counted before the external legacy directory can
 * spend the time budget, and nothing is listed more often than needed.
 */
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, beforeEach, describe, expect, it, vi } from "vitest";
import { collectStorageReport } from "../../src/storage-report";

const listed: string[] = [];
vi.mock("node:fs/promises", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:fs/promises")>();
  return {
    ...actual,
    readdir: (...args: Parameters<typeof actual.readdir>) => {
      listed.push(String(args[0]));
      return actual.readdir(...args);
    },
  };
});

const root = mkdtempSync(join(tmpdir(), "pi-famulus-scan-"));
const home = join(root, "home");
const legacy = join(root, "pi-sessions");
for (const dir of [join(home, "agents", "sessions"), join(home, "sessions", "s1", "tasks"), join(home, "trash", "s0"), join(home, "other"), join(legacy, "--w--")]) {
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "f"), "x");
}
afterAll(() => rmSync(root, { recursive: true, force: true }));
beforeEach(() => { listed.length = 0; });

describe("storage scan", () => {
  it("lists the legacy directory only after every store of the home", async () => {
    await collectStorageReport(home, legacy);
    const firstLegacy = listed.findIndex((dir) => dir.startsWith(legacy));
    expect(firstLegacy).toBeGreaterThan(0);
    expect(listed.slice(firstLegacy).every((dir) => dir.startsWith(legacy))).toBe(true);
  });

  it("lists the trash once, still counting what is in it", async () => {
    const report = await collectStorageReport(home, legacy);
    expect(listed.filter((dir) => dir === join(home, "trash"))).toHaveLength(1);
    expect(report.trash).toEqual({ entries: 2 - 1, complete: true });
    expect(report.total.files).toBe(4);
  });

  it("reads nothing when already aborted", async () => {
    const report = await collectStorageReport(home, legacy, { signal: AbortSignal.abort() });
    expect(listed).toEqual([]);
    expect(report.sessionDirs).toBeNull();
    for (const store of [report.archive, report.control, report.agentFiles, report.taskFiles, report.logs, report.trash, report.legacy, report.total]) {
      expect(store.complete).toBe(false);
    }
  });
});
