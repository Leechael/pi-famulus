/**
 * The daemon drops old parked child records without a notice, so a child the
 * extension still holds can answer `unknown child`. It is re-created cold,
 * once, under the same id.
 */
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { ManagerError } from "../../src/manager-client";
import { agentRecordPath } from "../../src/subagent/agent-records";
import { resetHostedFakes, settleAsync, startHostedExtension, textOf, until } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-evicted-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

/** A finished, parked child whose daemon record is then gone until it is spawned again. */
async function evictedChild(sessionId: string) {
  const ext = await startHostedExtension({ sessionId, cwd: home });
  const childId = await ext.spawnChild("first task");
  const record = () => JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8"));
  ext.manager.finish(childId, { content: [{ type: "text", text: "FIRST" }], stopReason: "stop" });
  ext.manager.state(childId, "idle", "parked");
  await until(() => record().status === "completed", "the first result");

  let known = false;
  const input = ext.manager.agentInput.bind(ext.manager);
  vi.spyOn(ext.manager, "agentInput").mockImplementation(async (id, op, text, source, conversation) => {
    if (!known) throw new ManagerError("E_NOT_FOUND", "unknown child");
    return input(id, op, text, source, conversation);
  });
  const realSpawn = ext.manager.agentSpawn.bind(ext.manager);
  const spawn = vi.spyOn(ext.manager, "agentSpawn").mockImplementation(async (call) => {
    const spawned = await realSpawn(call);
    known = true;
    return spawned;
  });
  return { ext, childId, record, spawn };
}

describe("resuming a child the daemon evicted", () => {
  it("re-creates it under the same id and completes the retried turn", async () => {
    const { ext, childId, record, spawn } = await evictedChild("sess-evicted-ok");
    try {
      await ext.run({ action: "resume", child_id: childId, message: "continue" });
      await until(() => ext.manager.inputs.some((input) => input.text === "continue"), "the retried prompt");
      expect(spawn).toHaveBeenCalledTimes(1);
      expect(spawn.mock.calls[0][0].childId).toBe(childId);
      ext.manager.finish(childId, { content: [{ type: "text", text: "SECOND" }], stopReason: "stop" });
      await until(() => record().status !== "running" && record().status !== "pending", "the resumed result");
      expect(record()).toMatchObject({ status: "completed", result_tail: "SECOND" });
      expect(record().error).toBeUndefined();
    } finally {
      await ext.shutdown();
    }
  });

  it("tries once, says why, and stops offering the child as resumable", async () => {
    const { ext, childId, record, spawn } = await evictedChild("sess-evicted-fail");
    try {
      spawn.mockRejectedValue(new Error("spawn refused"));
      await ext.run({ action: "resume", child_id: childId, message: "continue" });
      await until(() => record().status === "failed", "the failed turn");
      expect(record().error).toContain("cannot be resumed");
      expect(record().error).toContain("spawn refused");
      for (const action of ["list", "status"]) {
        const text = textOf(await ext.run({ action, ...(action === "status" ? { child_id: childId } : {}) }));
        expect(text).toContain("not resumable");
        expect(text).not.toContain("resumable by name");
      }
      await ext.run({ action: "interrupt", child_id: childId }).catch(() => {});
      await settleAsync();
      expect(spawn).toHaveBeenCalledTimes(1);
      // Asking again is one more attempt, not a loop.
      await ext.run({ action: "resume", child_id: childId, message: "again" });
      await until(() => spawn.mock.calls.length === 2 && record().status === "failed", "the second attempt");
      await settleAsync();
      expect(spawn).toHaveBeenCalledTimes(2);
    } finally {
      await ext.shutdown();
    }
  });

  it("interrupts an evicted child without failing or re-creating it", async () => {
    const { ext, childId, spawn } = await evictedChild("sess-evicted-park");
    try {
      vi.spyOn(ext.manager, "agentPark").mockRejectedValue(new ManagerError("E_NOT_FOUND", "unknown child"));
      await expect(ext.run({ action: "interrupt", child_id: childId })).resolves.toBeDefined();
      expect(spawn).not.toHaveBeenCalled();
    } finally {
      await ext.shutdown();
    }
  });
});
