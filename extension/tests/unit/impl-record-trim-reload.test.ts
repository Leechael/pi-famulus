/**
 * Between a `/reload` shutting the old instance down and the new one taking
 * the session, nothing is trimmed.
 */
import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath, writeAgentChildRecord } from "../../src/subagent/agent-records";
import { fakeHostPi, hostedFakeState, resetHostedFakes, settleAsync, startHostedExtension } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-trim-reload-"));
process.env.PI_FAMULUS_HOME = home;
writeFileSync(join(home, "config.json"), JSON.stringify({ finishedAgentRetention: "0s" }));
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

function seed(sessionId: string): () => boolean {
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: "ch_reload", run_id: "run_reload", session_id: sessionId, name: "worker", agent: "worker",
    status: "completed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000,
  }, { owned: true });
  return () => existsSync(agentRecordPath(home, sessionId, "ch_reload"));
}

/** The new extension instance picking up the parked runtime. */
async function reloaded(ctx: unknown) {
  const pi = fakeHostPi();
  const { default: extension } = await import("../../src/index");
  extension(pi.api);
  await pi.emit("session_start", { reason: "reload" }, ctx);
  return pi;
}

// The parked runtime is torn down after 60s, so the window is shorter than that.
describe("record trimming across /reload", () => {
  it("skips a trim that falls due while the runtime is parked", async () => {
    const sid = "sess-trim-reload";
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    let pi = ext.pi;
    try {
      await settleAsync();
      await vi.advanceTimersByTimeAsync(5 * 60_000 - 10_000);
      await ext.pi.emit("session_shutdown", { reason: "reload" }, ext.ctx);
      const present = seed(sid);
      await vi.advanceTimersByTimeAsync(20_000);
      await settleAsync();
      expect(present()).toBe(true);
      pi = await reloaded(ext.ctx);
      await nextTrim();
      expect(present()).toBe(false);
    } finally {
      await pi.emit("session_shutdown", { reason: "quit" }, ext.ctx);
    }
  });

  it("does not trim on a Hello that lands while the runtime is parked", async () => {
    const sid = "sess-trim-reload-hello";
    let connect!: () => void;
    hostedFakeState().connectGate = new Promise<void>((resolve) => { connect = resolve; });
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    let pi = ext.pi;
    try {
      await ext.pi.emit("session_shutdown", { reason: "reload" }, ext.ctx);
      const present = seed(sid);
      connect();
      await settleAsync(20);
      expect(present()).toBe(true);
      pi = await reloaded(ext.ctx);
      await nextTrim();
      expect(present()).toBe(false);
    } finally {
      connect();
      await pi.emit("session_shutdown", { reason: "quit" }, ext.ctx);
    }
  });
});
