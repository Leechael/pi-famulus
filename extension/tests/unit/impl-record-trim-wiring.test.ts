/**
 * Trimming as the extension runs it: after the first registration and every
 * five minutes, only while it is connected and holds its session.
 */
import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath, writeAgentChildRecord } from "../../src/subagent/agent-records";
import { hostedFakeState, resetHostedFakes, settleAsync, startHostedExtension, until } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-trim-wiring-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
writeFileSync(join(home, "config.json"), JSON.stringify({
  finishedAgentRetention: "0s",
  // Advancing to the next trim must not trip a child's stall watchdog.
  subagent: { stallMs: 24 * 3_600_000 },
}));
afterAll(() => rmSync(home, { recursive: true, force: true }));
beforeEach(() => vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] }));
afterEach(() => {
  vi.useRealTimers();
  resetHostedFakes();
});

const nextTrim = async () => {
  await vi.advanceTimersByTimeAsync(5 * 60_000);
  await settleAsync();
};

function seed(sessionId: string, childId: string): void {
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name: childId, agent: "worker",
    status: "completed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000,
  });
}

const present = (sessionId: string, childId: string) => existsSync(agentRecordPath(home, sessionId, childId));

describe("record trimming in a session", () => {
  it("trims after the first registration, then every five minutes, and not once shut down", async () => {
    const sid = "sess-timer";
    seed(sid, "ch_left");
    let connect!: () => void;
    hostedFakeState().connectGate = new Promise<void>((resolve) => { connect = resolve; });
    const ext = await startHostedExtension({ sessionId: sid, cwd: home, reason: "reload" });
    try {
      await settleAsync();
      expect(present(sid, "ch_left")).toBe(true);
      expect(ext.manager.statusCalls).toBe(0);
      connect();
      await until(() => !present(sid, "ch_left"), "the first trim");
      seed(sid, "ch_later");
      await vi.advanceTimersByTimeAsync(5 * 60_000 - 1);
      await settleAsync();
      expect(present(sid, "ch_later")).toBe(true);
      // Registering again does not start a second trim.
      ext.manager.fireReconnect();
      await settleAsync();
      expect(ext.manager.statusCalls).toBe(1);
      await vi.advanceTimersByTimeAsync(1);
      await until(() => !present(sid, "ch_later"), "the next trim");
    } finally {
      connect();
      await ext.shutdown();
    }
    seed(sid, "ch_after");
    await nextTrim();
    expect(present(sid, "ch_after")).toBe(true);
    expect(ext.manager.statusCalls).toBe(2);
  });

  it("trims nothing while disconnected or after another connection took the session", async () => {
    const sid = "sess-fenced";
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      await settleAsync();
      seed(sid, "ch_kept");
      const asked = ext.manager.statusCalls;
      hostedFakeState().available = false;
      await nextTrim();
      expect(present(sid, "ch_kept")).toBe(true);
      hostedFakeState().available = true;
      ext.manager.reboundState = true;
      await nextTrim();
      expect(present(sid, "ch_kept")).toBe(true);
      expect(ext.manager.statusCalls).toBe(asked);
      ext.manager.reboundState = false;
      await nextTrim();
      expect(present(sid, "ch_kept")).toBe(false);
    } finally {
      await ext.shutdown();
    }
  });

  it("keeps the record of a run this process still holds", async () => {
    const sid = "sess-held";
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const running = ext.run({ tasks: [{ prompt: "work", name: "kid" }] });
      await until(() => ext.manager.inputs.length === 1, "the child to be prompted");
      const childId = ext.manager.spawns[0]!.childId;
      ext.manager.finish(childId, { content: [{ type: "text", text: "done" }], stopReason: "stop" });
      await running;
      seed(sid, "ch_control");
      await nextTrim();
      expect([present(sid, "ch_control"), present(sid, childId)]).toEqual([false, true]);
    } finally {
      await ext.shutdown();
    }
  });
});
