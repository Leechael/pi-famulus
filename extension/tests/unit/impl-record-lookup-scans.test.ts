/**
 * Resolving a `child_id` or name over held and recorded children: an exact id
 * wins over a name, the records directory is read through once, and a child
 * known by id costs one file.
 */
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath, agentRecordsDir, findAgentChildRecord, writeAgentChildRecord } from "../../src/subagent/agent-records";
import { resetHostedFakes, settleAsync, startHostedExtension, textOf, until, wakeDetails, writeSessionFile } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const listed = vi.hoisted(() => ({ dirs: [] as string[], files: [] as string[] }));
vi.mock("node:fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:fs")>();
  return {
    ...actual,
    readdirSync: ((...args: Parameters<typeof actual.readdirSync>) => {
      listed.dirs.push(String(args[0]));
      return actual.readdirSync(...args);
    }) as typeof actual.readdirSync,
    readFileSync: ((...args: Parameters<typeof actual.readFileSync>) => {
      listed.files.push(String(args[0]));
      return actual.readFileSync(...args);
    }) as typeof actual.readFileSync,
  };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-scans-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

/** A finished child this process holds only on disk. */
function seed(sessionId: string, childId: string, name: string): void {
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name, agent: "worker",
    status: "completed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000, prompt_head: "work",
  });
}

describe("looking up a child", () => {
  it.each([
    ["id", "ch_0000aaaa"],
    ["name", "archivist"],
  ])("reads the records directory once for a recorded child asked by %s", async (by, value) => {
    const sessionId = `sess-scan-${by}`;
    seed(sessionId, "ch_0000aaaa", "archivist");
    const ext = await startHostedExtension({ sessionId, cwd: home });
    try {
      listed.dirs.length = 0;
      expect(textOf(await ext.run({ action: "status", child_id: value }))).toContain("ch_0000aaaa");
      expect(listed.dirs.filter((dir) => dir === agentRecordsDir(home, sessionId))).toHaveLength(1);
    } finally {
      await ext.shutdown();
    }
  });

  // An id of the registry's own shape is never looked up as a name, so only
  // another shape reaches the check for a recorded id.
  it("takes a recorded child's id over a held child named like it", async () => {
    const sessionId = "sess-scan-shadow";
    seed(sessionId, "ch_oldstyle", "archivist");
    const ext = await startHostedExtension({ sessionId, cwd: home });
    try {
      const namesake = await ext.spawnChild("work", "ch_oldstyle");
      const status = textOf(await ext.run({ action: "status", child_id: "ch_oldstyle" }));
      expect(status).toContain("run_ch_oldstyle");
      expect(status).not.toContain(namesake);
    } finally {
      await ext.shutdown();
    }
  });
});

const counted = (sessionId: string) => {
  const dir = agentRecordsDir(home, sessionId);
  return {
    listings: () => listed.dirs.filter((path) => path === dir).length,
    reads: () => listed.files.filter((path) => path.startsWith(dir)),
  };
};
const forget = (): void => {
  listed.dirs.length = 0;
  listed.files.length = 0;
};

/** Finished records of other runs, which a lookup by id has no use for. */
function seedOthers(sessionId: string, count: number): string[] {
  const ids = Array.from({ length: count }, (_, i) => `ch_0000b${String(i).padStart(3, "0")}`);
  for (const id of ids) seed(sessionId, id, `other-${id}`);
  return ids;
}

describe("looking up one record by child id", () => {
  it("reads that record alone and lists no directory", () => {
    const sessionId = "sess-by-id";
    seed(sessionId, "ch_0000aaaa", "archivist");
    seedOthers(sessionId, 5);
    forget();
    expect(findAgentChildRecord(home, "ch_0000aaaa", sessionId)).toMatchObject({ child_id: "ch_0000aaaa", name: "archivist" });
    expect(counted(sessionId).listings()).toBe(0);
    expect(counted(sessionId).reads()).toEqual([agentRecordPath(home, sessionId, "ch_0000aaaa")]);
  });

  it("still finds a child by name", () => {
    const sessionId = "sess-by-name";
    seed(sessionId, "ch_0000aaaa", "archivist");
    seedOthers(sessionId, 2);
    expect(findAgentChildRecord(home, "archivist", sessionId)?.child_id).toBe("ch_0000aaaa");
  });

  it.each([
    ["is missing", undefined],
    ["cannot be parsed", "{"],
    ["is not a child record", JSON.stringify({ v: 1, kind: "task" })],
    ["is another child's", JSON.stringify({
      v: 1, kind: "agent", child_id: "ch_0000ffff", run_id: "r", session_id: "sess-bad", name: "x", agent: "worker",
      status: "completed", started_at: 1,
    })],
  ])("answers nothing for an id whose file %s", (_case, content) => {
    mkdirSync(agentRecordsDir(home, "sess-bad"), { recursive: true });
    const path = agentRecordPath(home, "sess-bad", "ch_0000dddd");
    rmSync(path, { force: true });
    if (content !== undefined) writeFileSync(path, content);
    expect(findAgentChildRecord(home, "ch_0000dddd", "sess-bad")).toBeUndefined();
  });
});

describe("what reviving and waking cost in records read", () => {
  it.each([
    // The resolver reads the directory once; everything after it goes by id.
    ["resume", 1],
    // Its list of children and its child lookup each read the directory too.
    ["agent_message", 3],
  ])("%s of a recorded child lists the directory %i time(s)", async (via, bound) => {
    const sessionId = `sess-revive-${via}`;
    const others = seedOthers(sessionId, 4);
    seed(sessionId, "ch_0000aaaa", "archivist");
    writeSessionFile(join(home, "agents", "sessions"), "ch_0000aaaa", home);
    const ext = await startHostedExtension({ sessionId, cwd: home });
    try {
      await settleAsync(20);
      forget();
      if (via === "resume") await ext.run({ action: "resume", child_id: "ch_0000aaaa", message: "more" });
      else await ext.pi.tool("agent_message").execute("m", { action: "send", to: "ch_0000aaaa", message: "more" }, undefined, undefined, ext.ctx);
      await until(() => ext.manager.inputs.some((input) => input.text === "more"), "the prompt");
      expect(counted(sessionId).listings()).toBe(bound);
      for (const id of others) {
        const path = agentRecordPath(home, sessionId, id);
        expect(counted(sessionId).reads().filter((read) => read === path)).toHaveLength(bound);
      }
    } finally {
      await ext.shutdown();
    }
  });

  it("reports a run of several children without reading any other record", async () => {
    const sessionId = "sess-wake";
    const others = seedOthers(sessionId, 4);
    const ext = await startHostedExtension({ sessionId, cwd: home });
    try {
      await ext.run({ async: true, tasks: [{ prompt: "a" }, { prompt: "b" }, { prompt: "c" }] });
      await until(() => ext.manager.inputs.length === 3, "three prompts");
      const ids = ext.manager.spawns.map((spawn) => spawn.childId);
      forget();
      for (const id of ids) ext.manager.finish(id, { content: [{ type: "text", text: "done" }], stopReason: "stop" });
      await until(() => wakeDetails(ext.pi.sent, "subagent-done").length === 1, "the run's report");
      expect(counted(sessionId).listings()).toBe(0);
      const unrelated = new Set(others.map((id) => agentRecordPath(home, sessionId, id)));
      expect(counted(sessionId).reads().filter((read) => unrelated.has(read))).toEqual([]);
    } finally {
      await ext.shutdown();
    }
  });
});
