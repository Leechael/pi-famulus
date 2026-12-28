/**
 * `had_turn` is what keeps a child that has spoken from being started blank, so
 * every sign of an answer has to reach its record.
 */
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath, writeAgentChildRecord } from "../../src/subagent/agent-records";
import { FakeHostedManager, hostedFakeState, resetHostedFakes, settleAsync, startHostedExtension, until, writeSessionFile, type SpawnInput } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

/** How many of the next record writes fail. */
const failing = vi.hoisted(() => ({ recordWrites: 0 }));
vi.mock("node:fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:fs")>();
  return {
    ...actual,
    writeFileSync: ((path, data, options) => {
      if (failing.recordWrites > 0 && String(path).includes("agents") && String(path).endsWith(".tmp")) {
        failing.recordWrites--;
        throw new Error("disk full");
      }
      actual.writeFileSync(path, data, options);
    }) as typeof actual.writeFileSync,
  };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-had-turn-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => {
  vi.restoreAllMocks();
  failing.recordWrites = 0;
  resetHostedFakes();
});

async function runningChild(sessionId: string) {
  const ext = await startHostedExtension({ sessionId, cwd: home });
  const childId = await ext.spawnChild("work");
  ext.manager.rpc(childId, { type: "agent_start" });
  const hadTurn = (): boolean => JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8")).had_turn === true;
  return { ext, childId, hadTurn };
}

describe("had_turn on a hosted child's record", () => {
  it("is recorded from an assistant message the daemon truncated to nothing", async () => {
    const { ext, childId, hadTurn } = await runningChild("sess-truncated");
    try {
      ext.manager.rpc(childId, { type: "message_end", payload_truncated: true, message: { role: "assistant", content: [] } });
      expect(hadTurn()).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("is not recorded from a truncated message that is not the assistant's", async () => {
    const { ext, childId, hadTurn } = await runningChild("sess-truncated-user");
    try {
      ext.manager.rpc(childId, { type: "message_end", payload_truncated: true, message: { role: "user", content: [] } });
      expect(hadTurn()).toBe(false);
    } finally {
      await ext.shutdown();
    }
  });

  it("is recorded from the end of a tool call whose start was not seen", async () => {
    const { ext, childId, hadTurn } = await runningChild("sess-tool-end");
    try {
      ext.manager.rpc(childId, { type: "tool_execution_end", toolCallId: "call_1", toolName: "bash" });
      expect(hadTurn()).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("is recorded from a tool end an older daemon replaced whole", async () => {
    const { ext, childId, hadTurn } = await runningChild("sess-tool-end-old");
    try {
      ext.manager.rpc(childId, { type: "truncated", original_type: "tool_execution_end", original_bytes: 5_000_000 });
      expect(hadTurn()).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("is recorded by a later event when the first write failed", async () => {
    const { ext, childId, hadTurn } = await runningChild("sess-write-failed");
    try {
      failing.recordWrites = 1;
      ext.manager.rpc(childId, { type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "hi" }] } });
      expect(failing.recordWrites).toBe(0);
      expect(hadTurn()).toBe(false);
      // Not an answer itself: the one already seen is still owed to the record.
      ext.manager.rpc(childId, { type: "turn_end" });
      expect(hadTurn()).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  const stateEvent = (childId: string, activity: string) =>
    ({ event: "agent_state", child_id: childId, residency: "warm", activity, driver: "parent", pid: 4242, had_turn: true });
  const stored = (sessionId: string, childId: string): boolean =>
    JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8")).had_turn === true;

  it.each(["idle", "running", "failed"])("is recorded from a state event alone (%s)", async (activity) => {
    const { ext, childId, hadTurn } = await runningChild(`sess-state-${activity}`);
    try {
      ext.manager.emit(stateEvent(childId, activity));
      expect(hadTurn()).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("is recorded by a later state event when the first write failed", async () => {
    const { ext, childId, hadTurn } = await runningChild("sess-state-failed");
    try {
      failing.recordWrites = 1;
      ext.manager.emit(stateEvent(childId, "running"));
      expect(failing.recordWrites).toBe(0);
      expect(hadTurn()).toBe(false);
      ext.manager.emit(stateEvent(childId, "failed"));
      expect(hadTurn()).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  /** The fake's reply to the spawn says the child has answered. */
  function spawnReplyHadTurn(): void {
    const spawn = FakeHostedManager.prototype.agentSpawn;
    vi.spyOn(FakeHostedManager.prototype, "agentSpawn").mockImplementation(async function (this: FakeHostedManager, input: SpawnInput) {
      return { ...(await spawn.call(this, input)), had_turn: true };
    });
  }

  it("is recorded from the reply to the spawn", async () => {
    spawnReplyHadTurn();
    const { ext, hadTurn } = await runningChild("sess-spawn-reply");
    try {
      expect(hadTurn()).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("is recorded from the reply that re-creates an evicted child", async () => {
    const { ext, childId, hadTurn } = await runningChild("sess-recreate-reply");
    try {
      expect(hadTurn()).toBe(false);
      spawnReplyHadTurn();
      vi.spyOn(FakeHostedManager.prototype, "agentInput").mockImplementationOnce(async () => {
        throw Object.assign(new Error("unknown child"), { code: "E_NOT_FOUND" });
      });
      await ext.run({ action: "steer", child_id: childId, message: "look again" }).catch(() => {});
      await until(() => ext.manager.spawns.length === 2, "the re-creation");
      await settleAsync(10);
      expect(hadTurn()).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  const finished = (sessionId: string, childId: string, status: "completed" | "running") => {
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: childId, run_id: "run_had", session_id: sessionId, name: "worker", agent: "worker",
      status, started_at: Date.now() - 2000, prompt_head: "work",
    });
    writeSessionFile(join(home, "agents", "sessions"), childId, home);
  };

  it("is recorded from the lookup that plans a resume", async () => {
    finished("sess-lookup-resume", "ch_0000d001", "completed");
    hostedFakeState().lookups.set("ch_0000d001", { activity: "idle", residency: "parked", had_turn: true });
    const ext = await startHostedExtension({ sessionId: "sess-lookup-resume", cwd: home });
    try {
      // A record that says completed_turn is not yet one that says had_turn.
      expect(stored("sess-lookup-resume", "ch_0000d001")).toBe(false);
      await ext.run({ action: "resume", child_id: "ch_0000d001", message: "more" });
      await until(() => ext.manager.inputs.length > 0, "the resumed prompt");
      expect(stored("sess-lookup-resume", "ch_0000d001")).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("is recorded from the lookup that adopts a child", async () => {
    finished("sess-lookup-adopt", "ch_0000d002", "running");
    hostedFakeState().lookups.set("ch_0000d002", { activity: "idle", residency: "parked", last_settle: "failed", had_turn: true });
    const ext = await startHostedExtension({ sessionId: "sess-lookup-adopt", cwd: home, reason: "resume" });
    try {
      await settleAsync(20);
      expect(stored("sess-lookup-adopt", "ch_0000d002")).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });
});
