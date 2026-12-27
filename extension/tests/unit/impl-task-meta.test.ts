import { describe, expect, it } from "vitest";
import { pruneTaskMeta, TASK_META_CAP } from "../../src/task-meta";

type Meta = { command: string; ended?: boolean };

/** Start a task and let it exit, the way the extension records it. */
function startAndExit(meta: Map<string, Meta>, awaitingExit: Set<string>, id: string): void {
  meta.set(id, { command: id });
  meta.get(id)!.ended = true;
  pruneTaskMeta(meta, awaitingExit);
}

describe("task metadata cap", () => {
  it("stays bounded behind a background task that is still awaiting its exit", () => {
    const meta = new Map<string, Meta>([["sh_long", { command: "npm run dev" }]]);
    const awaitingExit = new Set(["sh_long"]);
    for (let i = 0; i < 600; i++) startAndExit(meta, awaitingExit, `sh_${i}`);
    expect(meta.size).toBeLessThanOrEqual(TASK_META_CAP);
    expect(meta.get("sh_long")?.command).toBe("npm run dev");
    // Oldest finished entries go first; the newest stay for a late notify mark.
    expect(meta.has("sh_0")).toBe(false);
    expect(meta.has("sh_599")).toBe(true);
  });

  it("keeps a running monitor or foreground task through any number of other exits", () => {
    const meta = new Map<string, Meta>([["mon_1", { command: "tail -f log" }]]);
    for (let i = 0; i < 2000; i++) startAndExit(meta, new Set(), `sh_${i}`);
    expect(meta.get("mon_1")?.command).toBe("tail -f log");
    expect(meta.size).toBeLessThanOrEqual(TASK_META_CAP);
  });

  it("removes nothing when every entry is live", () => {
    const meta = new Map<string, Meta>();
    for (let i = 0; i < TASK_META_CAP + 5; i++) meta.set(`sh_${i}`, { command: "sleep 100" });
    pruneTaskMeta(meta, new Set());
    expect(meta.size).toBe(TASK_META_CAP + 5);
  });
});
