/**
 * A child still held in memory whose conversation is gone is refused when it
 * is asked for, like one only the records hold: no "resumed" answer, and
 * nothing sent to the daemon.
 */
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { ManagerError } from "../../src/manager-client";
import { agentRecordPath, writeAgentChildRecord } from "../../src/subagent/agent-records";
import {
  hostedFakeState,
  resetHostedFakes,
  settleAsync,
  startHostedExtension,
  textOf,
  until,
  writeSessionFile,
} from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-held-gone-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => {
  vi.restoreAllMocks();
  resetHostedFakes();
});

const archive = () => join(home, "agents", "sessions");
const record = (sessionId: string, childId: string) =>
  JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8"));

type Ext = Awaited<ReturnType<typeof startHostedExtension>>;

const SENDS = [
  ["resume", (ext: Ext, childId: string) => ext.run({ action: "resume", child_id: childId, message: "more" })],
  ["steer", (ext: Ext, childId: string) => ext.run({ action: "steer", child_id: childId, message: "more" })],
  ["agent_message", (ext: Ext, childId: string) =>
    ext.pi.tool("agent_message").execute("m", { action: "send", to: childId, message: "more" }, undefined, undefined, ext.ctx)],
] as const;

async function finishedChild(ext: Ext, sessionId: string): Promise<string> {
  const childId = await ext.spawnChild("work");
  ext.manager.finish(childId, { content: [{ type: "text", text: "done" }], stopReason: "stop" });
  await until(() => record(sessionId, childId).status === "completed", "the first result");
  return childId;
}

describe("a held child", () => {
  it.each(SENDS)("is refused to %s once its conversation is gone", async (via, send) => {
    const sid = `sess-held-gone-${via}`;
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await finishedChild(ext, sid);
      for (const name of readdirSync(archive())) if (name.endsWith(`_${childId}.jsonl`)) rmSync(join(archive(), name));
      // The daemon dropped the child; re-creating it finds the conversation gone.
      const input = vi.spyOn(ext.manager, "agentInput").mockRejectedValue(new ManagerError("E_NOT_FOUND", "unknown child"));
      await ext.run({ action: "resume", child_id: childId, message: "first" });
      await until(() => record(sid, childId).conversation_gone === true && record(sid, childId).status === "failed", "the lost conversation");
      const asked = input.mock.calls.length;
      const spawned = ext.manager.spawns.length;

      const reply = await send(ext, childId).then(textOf, (error: Error) => error.message);

      expect(reply).toContain("conversation is gone");
      await settleAsync(10);
      expect(input.mock.calls).toHaveLength(asked);
      expect(ext.manager.spawns).toHaveLength(spawned);
      expect(record(sid, childId)).toMatchObject({ status: "failed", conversation_gone: true });
    } finally {
      await ext.shutdown();
    }
  });

  it.each(SENDS)("still takes a %s while its conversation is there", async (via, send) => {
    const sid = `sess-held-there-${via}`;
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await finishedChild(ext, sid);
      await send(ext, childId);
      await until(() => ext.manager.inputs.some((input) => input.childId === childId && input.text === "more"), "the message");
    } finally {
      await ext.shutdown();
    }
  });

  it("takes a resume after being reattached while its record still said gone", async () => {
    const sid = "sess-held-reattached";
    const childId = "ch_0000aaaa";
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: childId, run_id: "run_reattached", session_id: sid, name: "w", agent: "worker",
      status: "running", started_at: Date.now() - 2000, prompt_head: "work", conversation_gone: true,
    });
    writeSessionFile(archive(), childId, home);
    hostedFakeState().lookups.set(childId, { activity: "running", residency: "warm" });
    const ext = await startHostedExtension({ sessionId: sid, cwd: home, reason: "resume" });
    try {
      await settleAsync(30);
      ext.manager.finish(childId, { content: [{ type: "text", text: "done" }], stopReason: "stop" });
      await until(() => record(sid, childId).status === "completed", "the reattached result");
      expect(record(sid, childId).conversation_gone).toBeUndefined();
      await ext.run({ action: "resume", child_id: childId, message: "more" });
      await until(() => ext.manager.inputs.some((input) => input.text === "more"), "the message");
    } finally {
      await ext.shutdown();
    }
  });
});
