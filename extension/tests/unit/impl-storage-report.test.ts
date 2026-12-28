import { chmodSync, existsSync, lstatSync, mkdirSync, mkdtempSync, renameSync, rmSync, symlinkSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { afterEach, beforeEach, expect, it } from "vitest";
import { collectStorageReport, type StorageReport } from "../../src/storage-report";
import { loadPiTui } from "../../src/tui/pi-tui-load";
import { formatStorageReport, storagePage } from "../../src/tui/storage-page";

let root: string;
let home: string;
/** Disk use of each file written, by its path under the home. */
let disk: Map<string, number>;

beforeEach(() => {
  root = mkdtempSync(join(tmpdir(), "pi-famulus-storage-"));
  home = join(root, "home");
  disk = new Map();
});
afterEach(() => rmSync(root, { recursive: true, force: true }));

function put(path: string, bytes = 1, ageDays?: number): void {
  const full = join(home, path);
  mkdirSync(dirname(full), { recursive: true });
  writeFileSync(full, "x".repeat(bytes));
  if (ageDays !== undefined) utimesSync(full, daysAgo(ageDays), daysAgo(ageDays));
  const info = lstatSync(full);
  disk.set(path, info.blocks ? info.blocks * 512 : info.size);
}

const NOW = Date.now();
const daysAgo = (days: number) => new Date(NOW - days * 86_400_000);
const sum = (...paths: string[]) => paths.reduce((total, path) => total + disk.get(path)!, 0);
const bytesAndCounts = (report: StorageReport) =>
  Object.fromEntries(
    (["emptySessions", "sessions", "tasks", "agentRecords", "controlRecords", "prompts", "archive", "trash"] as const)
      .map((key) => [key, [report[key].count, report[key].bytes]]),
  );

/** Sizes differ by whole blocks, so that a file counted into the wrong store shows. */
function populate(): void {
  put("agents/sessions/a_ch_00000001.jsonl", 9000, 10);
  put("agents/sessions/b_ch_00000002.jsonl", 1, 2);
  put("agents/ch_00000001.json", 17_000);
  put("agents/prompts/ch_00000001.md", 25_000);
  put("sessions/s1/events.jsonl", 33_000);
  put("sessions/s1/tasks/sh_1.json", 1);
  put("sessions/s1/tasks/sh_1.output", 41_000);
  put("sessions/s1/agents/ch_00000001.json", 1);
  put("sessions/s1/agents/ch_00000001.jsonl", 49_000);
  put("sessions/s2/tasks/sh_2.json", 1);
  put("sessions/empty/events.jsonl", 57_000);
  mkdirSync(join(home, "sessions/bare"));
  put("trash/old-session/tasks/sh_9.output", 65_000);
  put("trash/stray", 1);
  put("manager.log", 73_000);
}

it("counts each store of a known layout and the disk it uses", async () => {
  populate();
  const report = await collectStorageReport(home);

  const task1 = ["sessions/s1/tasks/sh_1.json", "sessions/s1/tasks/sh_1.output"];
  const records1 = ["sessions/s1/agents/ch_00000001.json", "sessions/s1/agents/ch_00000001.jsonl"];
  expect(bytesAndCounts(report)).toEqual({
    emptySessions: [2, sum("sessions/empty/events.jsonl")],
    sessions: [2, sum("sessions/s1/events.jsonl", ...task1, ...records1, "sessions/s2/tasks/sh_2.json")],
    tasks: [2, sum(...task1, "sessions/s2/tasks/sh_2.json")],
    agentRecords: [1, sum(...records1)],
    controlRecords: [1, sum("agents/ch_00000001.json")],
    prompts: [1, sum("agents/prompts/ch_00000001.md")],
    archive: [2, sum("agents/sessions/a_ch_00000001.jsonl", "agents/sessions/b_ch_00000002.jsonl")],
    trash: [2, sum("trash/old-session/tasks/sh_9.output", "trash/stray")],
  });
  expect(report.sessionDirs).toEqual({ count: 4, complete: true });
  expect(report.total.bytes).toBe(sum(...disk.keys()));
  expect(report.archive.oldestMs).toBeCloseTo(daysAgo(10).getTime(), -1);
  expect(report.archive.newestMs).toBeCloseTo(daysAgo(2).getTime(), -1);
  expect(report).toMatchObject({ unreadable: [], total: { complete: true } });
  expect(report.stopped).toBeUndefined();
});

it("reports a home that does not exist as empty, and creates nothing", async () => {
  const report = await collectStorageReport(home);
  expect(report).toMatchObject({ sessionDirs: { count: 0, complete: true }, total: { bytes: 0, complete: true }, unreadable: [] });
  expect(existsSync(home)).toBe(false);
});

// chmod does not take the read right from root, and means nothing on Windows.
it.skipIf(process.platform === "win32" || process.getuid?.() === 0)("names an unreadable directory and still reports the rest", async () => {
  populate();
  const closed = [join(home, "agents/sessions"), join(home, "sessions/s2")];
  for (const dir of closed) chmodSync(dir, 0o000);
  try {
    const report = await collectStorageReport(home);

    expect(report.unreadable.sort()).toEqual(["agents/sessions", "sessions/s2"]);
    expect(report.archive).toMatchObject({ count: 0, complete: false });
    // s2 is in neither: what it holds is unknown.
    expect([report.emptySessions.count, report.sessions.count]).toEqual([2, 1]);
    expect(report.sessions.complete).toBe(false);
    expect(report.sessionDirs).toEqual({ count: 4, complete: true });
    expect(report.prompts).toMatchObject({ count: 1, complete: true });
    expect(report.total.complete).toBe(false);
    expect(formatStorageReport(report).join("\n")).toContain("Not read: ");
  } finally {
    for (const dir of closed) chmodSync(dir, 0o755);
  }
});

it.skipIf(process.platform === "win32")("sizes a store that is a link, and follows no other link", async () => {
  populate();
  const archived = sum("agents/sessions/a_ch_00000001.jsonl", "agents/sessions/b_ch_00000002.jsonl");
  const before = await collectStorageReport(home);
  const elsewhere = join(root, "elsewhere");
  renameSync(join(home, "agents/sessions"), elsewhere);
  symlinkSync(elsewhere, join(home, "agents/sessions"));
  const outside = join(root, "outside");
  mkdirSync(outside);
  writeFileSync(join(outside, "big"), "x".repeat(100_000));
  symlinkSync(outside, join(home, "sessions/s1/link"));
  symlinkSync(outside, join(home, "agents/prompts/link"));

  const report = await collectStorageReport(home);

  expect(report.archive).toMatchObject({ count: 2, bytes: archived, complete: true });
  expect(bytesAndCounts(report)).toEqual(bytesAndCounts(before));
  expect(report.total.bytes).toBe(before.total.bytes);
});

it("cuts a very large number of entries off at the bound, keeping the small stores whole", async () => {
  populate();
  for (let i = 0; i < 300; i++) put(`sessions/n${i}/events.jsonl`);

  const report = await collectStorageReport(home, { maxEntries: 100 });

  expect(report.stopped).toBe("entries");
  expect(report.sessionDirs).toEqual({ count: 304, complete: true });
  expect(report.emptySessions.count + report.sessions.count).toBeLessThan(100);
  expect(report.sessions.complete).toBe(false);
  expect(report.total.complete).toBe(false);
  expect(report.archive).toMatchObject({ count: 2, complete: true });
  expect(report.trash).toMatchObject({ count: 2, complete: true });
  const text = formatStorageReport(report).join("\n");
  expect(text).toContain("Partial: the scan stopped early (too many entries)");
  expect(text).toMatch(/with content +≥/);
});

it("stops when its time is up", async () => {
  populate();
  let clock = 0;
  const report = await collectStorageReport(home, { budgetMs: 10, now: () => (clock += 3) });
  expect(report.stopped).toBe("time");
  expect(report.total.complete).toBe(false);
});

it("renders one row per store on the page, rescans on r, and closes on esc", async () => {
  populate();
  const tui = loadPiTui()!;
  let closed = false;
  let rendered = () => {};
  const next = () => new Promise<void>((resolve) => (rendered = resolve));
  let done = next();
  const page = storagePage(
    { tui, theme: { fg: (_color, text) => text }, requestRender: () => rendered() },
    home,
    () => (closed = true),
  );
  expect(page.render(100).join("\n")).toContain("Scanning…");
  await done;

  const text = () => page.render(100).join("\n");
  for (const label of ["Session directories", "empty", "with content", "of which tasks", "of which agent records", "Control records", "Prompts", "Trash", "Total"]) {
    expect(text()).toContain(label);
  }
  expect(text()).toMatch(/Conversation archive +2 +[\d.]+ KB +10d \/ 2d/);
  expect(text()).not.toContain("Partial");

  put("agents/sessions/c_ch_00000003.jsonl");
  done = next();
  page.handleInput("r");
  await done;
  expect(text()).toMatch(/Conversation archive +3 /);

  page.handleInput("\x1b");
  expect(closed).toBe(true);
});
