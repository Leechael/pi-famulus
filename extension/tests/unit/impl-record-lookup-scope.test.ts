/**
 * A child id or name resolves only among this session's records: another parent
 * session's child must never be reported or resumed here.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { writeAgentChildRecord } from "../../src/subagent/agent-records";
import { resetHostedFakes, startHostedExtension, textOf, until, writeSessionFile } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-scope-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

function seed(sessionId: string, childId: string, name: string, runId = `run_${childId}`, { sessionFile = true } = {}): void {
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: runId, session_id: sessionId, name, agent: "worker",
    status: "completed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000, result_tail: `result of ${childId}`,
  });
  if (sessionFile) writeSessionFile(join(home, "agents", "sessions"), childId, home);
}

type Extension = Awaited<ReturnType<typeof startHostedExtension>>;

/** Two completed children of one run that only the records hold. */
async function withRecordedRun(
  key: string,
  [first, second]: [string, string],
  body: (ext: Extension, ids: { runId: string; a: string; b: string }) => Promise<void>,
  options: { sessionFile?: boolean } = {},
): Promise<void> {
  const sessionId = `sess-${key}`;
  const runId = `run_${key}`;
  const a = `ch_${key}01`.padEnd(11, "0");
  const b = `ch_${key}02`.padEnd(11, "0");
  seed(sessionId, a, first, runId, options);
  seed(sessionId, b, second, runId, options);
  const ext = await startHostedExtension({ sessionId, cwd: home });
  try {
    await body(ext, { runId, a, b });
  } finally {
    await ext.shutdown();
  }
}

const spawnedIds = (ext: Extension) => ext.manager.spawns.map((spawn) => spawn.childId);
const prompted = (ext: Extension, text: string) =>
  until(() => ext.manager.inputs.some((input) => input.text === text), `the message "${text}"`);

/** The daemon refuses the next spawn, as it does while the user has the session open. */
const refuseNextSpawn = (ext: Extension) =>
  vi.spyOn(ext.manager, "agentSpawn").mockImplementationOnce(async () => {
    throw new Error("file is open in pi, close it first");
  });

describe("record lookup scope", () => {
  it("never reports or resumes another session's child, by name or id", async () => {
    seed("sess-other", "ch_0000a001", "reviewer");
    const ext = await startHostedExtension({ sessionId: "sess-mine", cwd: home });
    try {
      for (const child_id of ["reviewer", "ch_0000a001"]) {
        for (const action of ["get", "status", "resume"]) {
          await expect(ext.run({ action, child_id, ...(action === "resume" ? { message: "more" } : {}) })).rejects.toThrow(/unknown child/);
        }
      }
      expect(ext.manager.spawns).toEqual([]);
    } finally {
      await ext.shutdown();
    }
  });

  it("asks which child a duplicated name means, and still resolves an id", async () => {
    seed("sess-dup", "ch_0000a002", "twin");
    seed("sess-dup", "ch_0000a003", "twin");
    const ext = await startHostedExtension({ sessionId: "sess-dup", cwd: home });
    try {
      for (const action of ["get", "status", "resume"]) {
        await expect(ext.run({ action, child_id: "twin", ...(action === "resume" ? { message: "more" } : {}) }))
          .rejects.toThrow(/ambiguous.*ch_0000a002.*ch_0000a003/);
      }
      expect(ext.manager.spawns).toEqual([]);
      expect(textOf(await ext.run({ action: "get", child_id: "ch_0000a003" }))).toContain("result of ch_0000a003");
    } finally {
      await ext.shutdown();
    }
  });

  it("counts a child only on disk against a same-named child in memory", async () => {
    // A child of a run that has left the registry: only its record names it.
    seed("sess-evicted-twin", "ch_0000a004", "pair");
    const ext = await startHostedExtension({ sessionId: "sess-evicted-twin", cwd: home });
    try {
      const childId = await ext.spawnChild("work", "pair");
      const ambiguous = new RegExp(`ambiguous.*(ch_0000a004.*${childId}|${childId}.*ch_0000a004)`);
      for (const action of ["get", "status", "resume", "steer", "interrupt"]) {
        await expect(ext.run({ action, child_id: "pair", message: "more" })).rejects.toThrow(ambiguous);
      }
      expect(ext.manager.inputs.filter((input) => input.text === "more" || input.op === "abort")).toEqual([]);
      expect(textOf(await ext.run({ action: "status", child_id: childId }))).toContain(childId);
      expect(textOf(await ext.run({ action: "get", child_id: "ch_0000a004" }))).toContain("result of ch_0000a004");
    } finally {
      await ext.shutdown();
    }
  });

  it("takes an id-shaped child_id as the recorded id, not as a live child's name", async () => {
    seed("sess-shaped", "ch_12345678", "orig");
    const ext = await startHostedExtension({ sessionId: "sess-shaped", cwd: home });
    try {
      const live = await ext.spawnChild("work", "ch_12345678");
      for (const action of ["get", "status"]) {
        const text = textOf(await ext.run({ action, child_id: "ch_12345678" }));
        expect(text).toContain("orig");
        expect(text).not.toContain(live);
      }
      await ext.run({ action: "steer", child_id: "ch_12345678", message: "more" });
      await until(() => ext.manager.inputs.some((input) => input.text === "more"), "the message");
      expect(ext.manager.inputs.filter((input) => input.text === "more").map((input) => input.childId)).toEqual(["ch_12345678"]);
    } finally {
      await ext.shutdown();
    }
  });

  it("reports an unknown id instead of redirecting to a child named like it", async () => {
    const ext = await startHostedExtension({ sessionId: "sess-unknown-id", cwd: home });
    try {
      const live = await ext.spawnChild("work", "ch_0000beef");
      for (const action of ["get", "status", "resume", "steer", "interrupt", "extend"]) {
        await expect(ext.run({ action, child_id: "ch_0000beef", message: "more" })).rejects.toThrow(/unknown child/);
      }
      const runId = /run_[0-9a-f]{8}/.exec(textOf(await ext.run({ action: "status", child_id: live })))![0];
      await expect(ext.run({ action: "steer", run_id: runId, child_id: "ch_0000beef", message: "more" })).rejects.toThrow(/no child "ch_0000beef"/);
      const sent = await ext.pi.tool("agent_message").execute("call", { action: "send", to: "ch_0000beef", message: "more" }, undefined, undefined, ext.ctx);
      expect(textOf(sent)).toContain(`Unknown child "ch_0000beef"`);
      expect(ext.manager.inputs.filter((input) => input.text.includes("more") || input.op === "abort")).toEqual([]);
    } finally {
      await ext.shutdown();
    }
  });

  it("still finds a live child by its name", async () => {
    const ext = await startHostedExtension({ sessionId: "sess-named", cwd: home });
    try {
      const childId = await ext.spawnChild("work", "helper");
      expect(textOf(await ext.run({ action: "status", child_id: "helper" }))).toContain(childId);
    } finally {
      await ext.shutdown();
    }
  });

  it("resolves a run_id that only the session's records hold", async () => {
    seed("sess-run-on-disk", "ch_0000a005", "gone-run");
    const ext = await startHostedExtension({ sessionId: "sess-run-on-disk", cwd: home });
    try {
      for (const action of ["get", "status"]) {
        expect(textOf(await ext.run({ action, run_id: "run_ch_0000a005" }))).toContain("gone-run");
      }
      await expect(ext.run({ action: "get", run_id: "run_nowhere" })).rejects.toThrow(/unknown run_id/);
      await ext.run({ action: "resume", run_id: "run_ch_0000a005", message: "more" });
      await until(() => ext.manager.inputs.some((input) => input.text === "more"), "the message");
      expect(ext.manager.inputs.find((input) => input.text === "more")!.childId).toBe("ch_0000a005");
    } finally {
      await ext.shutdown();
    }
  });
});

describe("one resolver over held and recorded children", () => {
  it("reports a name two recorded children of a run share, and spawns neither", async () => {
    await withRecordedRun("aaaa", ["twin", "twin"], async (ext, { runId, a, b }) => {
      for (const action of ["resume", "get", "status", "steer", "interrupt", "extend"]) {
        await expect(ext.run({ action, run_id: runId, child_id: "twin", message: "wrong?" }))
          .rejects.toThrow(new RegExp(`ambiguous.*${a}.*${b}`));
      }
      expect(spawnedIds(ext)).toEqual([]);
    });
  });

  it("counts a recorded sibling against a held child of the same name", async () => {
    await withRecordedRun("abab", ["twin", "twin"], async (ext, { runId, a, b }) => {
      await ext.run({ action: "resume", run_id: runId, child_id: a, message: "more" });
      await prompted(ext, "more");
      for (const action of ["get", "status", "resume", "steer", "interrupt", "extend"]) {
        await expect(ext.run({ action, run_id: runId, child_id: "twin", message: "wrong?" }))
          .rejects.toThrow(new RegExp(`ambiguous.*${a}.*${b}`));
      }
      expect(spawnedIds(ext)).toEqual([a]);
      expect(ext.manager.inputs.filter((input) => input.text === "wrong?" || input.op === "abort")).toEqual([]);
    });
  });

  it("keeps reporting a sibling after only one child of the run is resumed", async () => {
    await withRecordedRun("bbbb", ["first", "second"], async (ext, { runId, a, b }) => {
      expect(textOf(await ext.run({ action: "get", run_id: runId }))).toContain(`result of ${b}`);
      await ext.run({ action: "resume", run_id: runId, child_id: a, message: "more" });
      await prompted(ext, "more");
      const got = textOf(await ext.run({ action: "get", run_id: runId }));
      expect(got).toContain("running — 1/2");
      expect(got).toContain(`result of ${b}`);
      for (const params of [{ run_id: runId }, { child_id: a }]) {
        const status = textOf(await ext.run({ action: "status", ...params }));
        expect(status).toContain(`first (${a}): running`);
        expect(status).toContain(`second (${b}): completed`);
      }
      expect(spawnedIds(ext)).toEqual([a]);
    });
  });

  it("does not take a run for single-child because one child is held", async () => {
    await withRecordedRun("bcbc", ["first", "second"], async (ext, { runId, a }) => {
      await ext.run({ action: "resume", run_id: runId, child_id: a, message: "more" });
      await prompted(ext, "more");
      ext.manager.finish(a, { content: [{ type: "text", text: "DONE" }], stopReason: "stop" });
      await until(() => ext.pi.sent.length > 0, "the wake");
      await expect(ext.run({ action: "resume", run_id: runId, message: "again" })).rejects.toThrow(/resume requires child_id.*second/);
      await expect(ext.run({ action: "steer", run_id: runId, message: "again" })).rejects.toThrow(/specify child_id.*second/);
      expect(spawnedIds(ext)).toEqual([a]);
      expect(ext.manager.inputs.filter((input) => input.text === "again")).toEqual([]);
    });
  });

  it("spawns again on the retry after a refused spawn", async () => {
    await withRecordedRun("cccc", ["first", "second"], async (ext, { runId, a, b }) => {
      const spawn = refuseNextSpawn(ext);
      const resume = () => ext.run({ action: "resume", run_id: runId, child_id: a, message: "again" });
      await expect(resume()).rejects.toThrow(/file is open in pi/);
      await resume();
      await prompted(ext, "again");
      expect(spawn.mock.calls.map(([input]) => input.childId)).toEqual([a, a]);
      expect(textOf(await ext.run({ action: "status", run_id: runId }))).toContain(`second (${b}): completed`);
    });
  });

  it("spawns again for a child whose launch was refused", async () => {
    const ext = await startHostedExtension({ sessionId: "sess-refused-launch", cwd: home });
    try {
      const spawn = refuseNextSpawn(ext);
      await ext.run({ async: true, tasks: [{ prompt: "work", name: "solo" }] });
      await until(() => ext.pi.sent.length > 0, "the failure wake");
      await ext.run({ action: "resume", child_id: "solo", message: "again" });
      await until(() => ext.manager.inputs.some((input) => input.text.endsWith("work\n\nagain")), "the task and message");
      const [launch, retry] = spawn.mock.calls.map(([input]) => input.childId);
      expect(retry).toBe(launch);
    } finally {
      await ext.shutdown();
    }
  });

  it("keeps refusing a child whose conversation is gone, with no spawn", async () => {
    await withRecordedRun("dddd", ["first", "second"], async (ext, { runId, a }) => {
      const spawn = vi.spyOn(ext.manager, "agentSpawn");
      for (const action of ["resume", "resume", "steer"]) {
        await expect(ext.run({ action, run_id: runId, child_id: a, message: "more" })).rejects.toThrow(/conversation is gone/);
      }
      expect(spawn).not.toHaveBeenCalled();
    }, { sessionFile: false });
  });

  it("takes an exact id over a sibling named like it", async () => {
    await withRecordedRun("eeee", ["orig", "ch_eeee0100"], async (ext, { runId, a }) => {
      await ext.run({ action: "resume", run_id: runId, child_id: a, message: "more" });
      await prompted(ext, "more");
      expect(spawnedIds(ext)).toEqual([a]);
    });
  });

  it("resolves a unique name in a run and spawns that child only", async () => {
    await withRecordedRun("ffff", ["first", "second"], async (ext, { runId, b }) => {
      await ext.run({ action: "resume", run_id: runId, child_id: "second", message: "more" });
      await prompted(ext, "more");
      expect(spawnedIds(ext)).toEqual([b]);
    });
  });

  it("rejects an id the run does not have, for reads as well", async () => {
    await withRecordedRun("abcd", ["first", "second"], async (ext, { runId }) => {
      for (const action of ["get", "status", "resume", "steer", "interrupt", "extend"]) {
        await expect(ext.run({ action, run_id: runId, child_id: "ch_0000dead", message: "more" }))
          .rejects.toThrow(/no child "ch_0000dead"/);
      }
      expect(spawnedIds(ext)).toEqual([]);
    });
  });
});
