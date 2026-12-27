import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, describe, expect, it, vi } from "vitest";
import { pruneTaskMeta, TASK_META_CAP } from "../../src/task-meta";
import { WORK_RETAIN_MS } from "../../src/work-index";
import { resetHostedFakes, settleAsync, startHostedExtension } from "./hosted-fakes";
import "../../src/index";

/** The extension's own metadata map, as the prune is given it. */
let pruned: ReadonlyMap<string, { endedAt?: number }> | undefined;
vi.mock("../../src/task-meta", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/task-meta")>();
  return {
    ...actual,
    pruneTaskMeta: (...args: Parameters<typeof actual.pruneTaskMeta>) => {
      pruned = args[0];
      actual.pruneTaskMeta(...args);
    },
  };
});

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-task-meta-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));

type Meta = { command: string; endedAt?: number };

/** Start a task and let it exit at `now`, the way the extension records it. */
function startAndExit(meta: Map<string, Meta>, awaitingExit: Set<string>, id: string, now: number): void {
  meta.set(id, { command: id });
  meta.get(id)!.endedAt = now;
  pruneTaskMeta(meta, awaitingExit, now);
}

const LATER = WORK_RETAIN_MS + 1;

describe("task metadata cap", () => {
  it("stays bounded behind a background task that is still awaiting its exit", () => {
    const meta = new Map<string, Meta>([["sh_long", { command: "npm run dev" }]]);
    const awaitingExit = new Set(["sh_long"]);
    for (let i = 0; i < 600; i++) startAndExit(meta, awaitingExit, `sh_${i}`, 0);
    startAndExit(meta, awaitingExit, "sh_later", LATER);
    expect(meta.size).toBeLessThanOrEqual(TASK_META_CAP);
    expect(meta.get("sh_long")?.command).toBe("npm run dev");
    // Oldest finished entries go first.
    expect(meta.has("sh_0")).toBe(false);
    expect(meta.has("sh_599")).toBe(true);
  });

  it("keeps a running monitor or foreground task through any number of other exits", () => {
    const meta = new Map<string, Meta>([["mon_1", { command: "tail -f log" }]]);
    for (let i = 0; i < 2000; i++) startAndExit(meta, new Set(), `sh_${i}`, i * WORK_RETAIN_MS);
    expect(meta.get("mon_1")?.command).toBe("tail -f log");
    expect(meta.size).toBeLessThanOrEqual(TASK_META_CAP);
  });

  it("exceeds the cap rather than forget a task task_list can still report", () => {
    const meta = new Map<string, Meta>();
    for (let i = 0; i < 600; i++) startAndExit(meta, new Set(), `sh_${i}`, 1000);
    startAndExit(meta, new Set(), "sh_edge", 1000 + WORK_RETAIN_MS);
    expect(meta.size).toBe(601);
    startAndExit(meta, new Set(), "sh_after", 1000 + LATER);
    expect(meta.size).toBe(TASK_META_CAP);
  });

  it("removes nothing when every entry is live", () => {
    const meta = new Map<string, Meta>();
    for (let i = 0; i < TASK_META_CAP + 5; i++) meta.set(`sh_${i}`, { command: "sleep 100" });
    pruneTaskMeta(meta, new Set(), LATER);
    expect(meta.size).toBe(TASK_META_CAP + 5);
  });
});

describe("finished foreground commands and task_list", () => {
  it("raises no completion wake for an early one after more than the cap have finished", async () => {
    const ext = await startHostedExtension({ sessionId: "sess-meta", cwd: home });
    try {
      await settleAsync();
      for (let i = 0; i < TASK_META_CAP + 88; i++) {
        ext.manager.emit({ event: "task_started", task_id: `sh_${i}`, kind: "shell", command: `cmd-${i}`, ts: Date.now() });
        ext.manager.emit({ event: "task_exited", task_id: `sh_${i}`, exit_code: 0, ts: Date.now() });
      }
      const record = (id: string) => ({
        task_id: id, session_id: "sess-meta", kind: "shell", command: `listed ${id}`, status: "completed",
        exit_code: 0, started_at: Date.now() - 5, ended_at: Date.now(),
      });
      // sh_unseen shows that the listing was adopted at all.
      ext.manager.list = async () => [record("sh_0"), record("sh_unseen")];
      await ext.pi.tool("task_list").execute("list", {}, undefined, undefined, ext.ctx);
      const wakes = () => ext.pi.sent.map((sent) => sent.message.content ?? "").join("\n");
      await vi.waitFor(() => expect(wakes()).toContain("listed sh_unseen"));
      expect(wakes()).not.toContain("listed sh_0");
    } finally {
      await ext.shutdown();
      resetHostedFakes();
    }
  });
});

describe("finished commands the parent will not be woken for", () => {
  it("leave no metadata the prune cannot drop", async () => {
    const ext = await startHostedExtension({ sessionId: "sess-skipped", cwd: home });
    try {
      await settleAsync();
      const skipped = {
        task_id: "sh_skipped", session_id: "sess-skipped", kind: "shell", command: "old", status: "killed",
        end_reason: "manager-shutdown", started_at: Date.now() - 5, ended_at: Date.now(),
      };
      ext.manager.list = async () => [skipped];
      await ext.pi.tool("task_list").execute("list", {}, undefined, undefined, ext.ctx);
      await settleAsync();
      // Any unwaited exit runs the prune.
      ext.manager.emit({ event: "task_exited", task_id: "sh_other", exit_code: 0 });
      expect(pruned).toBeDefined();
      const entry = pruned!.get("sh_skipped");
      expect(entry === undefined || entry.endedAt !== undefined).toBe(true);
      expect(ext.pi.sent.map((sent) => sent.message.content ?? "").join("\n")).not.toContain("sh_skipped");
    } finally {
      await ext.shutdown();
      resetHostedFakes();
    }
  });
});
