/**
 * A child id or name resolves only among this session's records: another parent
 * session's child must never be reported or resumed here.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { writeAgentChildRecord } from "../../src/subagent/agent-records";
import { resetHostedFakes, startHostedExtension, textOf, writeSessionFile } from "./hosted-fakes";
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

function seed(sessionId: string, childId: string, name: string): void {
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name, agent: "worker",
    status: "completed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000, result_tail: `result of ${childId}`,
  });
  writeSessionFile(join(home, "agents", "sessions"), childId, home);
}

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
});
