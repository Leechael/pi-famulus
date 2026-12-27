/**
 * Trimming as the extension runs it: after Hello and on a timer, fenced to a
 * connected owner, never ahead of a run's completion wake; and the session
 * owner marker the daemon reads.
 */
import { existsSync, mkdtempSync, readFileSync, rmSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath, writeAgentChildRecord } from "../../src/subagent/agent-records";
import { transcriptPath } from "../../src/subagent/transcript";
import { EXTENSION_VERSION } from "../../src/manager-client";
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
  // Advancing to the next trim must not trip the children's stall watchdog.
  subagent: { stallMs: 24 * 3_600_000 },
}));
afterAll(() => rmSync(home, { recursive: true, force: true }));
beforeEach(() => vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] }));
afterEach(() => {
  vi.useRealTimers();
  resetHostedFakes();
});

/** Past the trim interval. */
const nextTrim = async () => {
  await vi.advanceTimersByTimeAsync(5 * 60_000);
  await settleAsync();
};

function seedOld(sessionId: string, childId: string): void {
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name: childId, agent: "worker",
    status: "completed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000,
  }, { owned: true });
}

const present = (sessionId: string, childId: string) => existsSync(agentRecordPath(home, sessionId, childId));
const ownerPath = (sessionId: string) => join(home, "sessions", sessionId, "owner.json");
const owner = (sessionId: string) => JSON.parse(readFileSync(ownerPath(sessionId), "utf8"));

describe("record trimming in a session", () => {
  it("never trims a settled child ahead of its run's wake", async () => {
    const sid = "sess-slow-sibling";
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      await settleAsync();
      for (let i = 0; i < 205; i++) seedOld(sid, `ch_old${i}`);
      await ext.run({ async: true, tasks: [{ prompt: "a", name: "fast" }, { prompt: "b", name: "slow" }] });
      await until(() => ext.manager.inputs.length === 2, "both children to be prompted");
      const [fast, slow] = ["fast", "slow"].map((name) => ext.manager.spawns.find((spawn) => spawn.name === name)!.childId);
      ext.manager.finish(fast, { content: [{ type: "text", text: "FAST" }], stopReason: "stop" });
      await until(() => JSON.parse(readFileSync(agentRecordPath(home, sid, fast), "utf8")).status === "completed", "fast to settle");
      await nextTrim();
      expect(present(sid, "ch_old0"), "the trim ran").toBe(false);
      expect(present(sid, fast)).toBe(true);
      expect(existsSync(transcriptPath(home, sid, fast))).toBe(true);

      ext.manager.finish(slow, { content: [{ type: "text", text: "SLOW" }], stopReason: "stop" });
      await until(() => ext.pi.sent.some((sent) => (sent.message.details as { kind?: string })?.kind === "subagent-done"), "the run wake");
      await nextTrim();
      for (const child of [fast, slow]) {
        expect(JSON.parse(readFileSync(agentRecordPath(home, sid, child), "utf8")).wake_due).toBe(true);
        expect(existsSync(transcriptPath(home, sid, child))).toBe(true);
      }
    } finally {
      await ext.shutdown();
    }
  });

  it("trims nothing while disconnected or after the session is rebound", async () => {
    const sid = "sess-fenced";
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      await settleAsync();
      seedOld(sid, "ch_kept");
      hostedFakeState().available = false;
      await nextTrim();
      expect(present(sid, "ch_kept")).toBe(true);
      hostedFakeState().available = true;
      ext.manager.reboundState = true;
      await nextTrim();
      expect(present(sid, "ch_kept")).toBe(true);
      ext.manager.reboundState = false;
      await nextTrim();
      expect(present(sid, "ch_kept")).toBe(false);
    } finally {
      await ext.shutdown();
    }
  });

  it("keeps a child the daemon's status reports warm, and trims nothing without that list", async () => {
    const sid = "sess-warm-elsewhere";
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      await settleAsync();
      // A child of a run this registry does not hold, warmed again by /attach.
      seedOld(sid, "ch_attached");
      seedOld(sid, "ch_gone");
      hostedFakeState().warmAgents = null;
      await nextTrim();
      expect([present(sid, "ch_attached"), present(sid, "ch_gone")]).toEqual([true, true]);
      hostedFakeState().warmAgents = ["ch_attached"];
      await nextTrim();
      expect([present(sid, "ch_attached"), present(sid, "ch_gone")]).toEqual([true, false]);
    } finally {
      await ext.shutdown();
    }
  });

  it("trims at session start only after Hello, and not once shut down", async () => {
    const sid = "sess-after-hello";
    seedOld(sid, "ch_left");
    let connect!: () => void;
    hostedFakeState().connectGate = new Promise<void>((resolve) => { connect = resolve; });
    const ext = await startHostedExtension({ sessionId: sid, cwd: home, reason: "reload" });
    try {
      await settleAsync();
      expect(present(sid, "ch_left")).toBe(true);
      expect(existsSync(ownerPath(sid))).toBe(false);
      connect();
      await until(() => !present(sid, "ch_left"), "the first trim");
    } finally {
      connect();
      await ext.shutdown();
    }
    seedOld(sid, "ch_after");
    await nextTrim();
    expect(present(sid, "ch_after")).toBe(true);
  });
});

describe("session owner marker", () => {
  it("is written after Hello, rewritten after a reconnect, and removed at teardown", async () => {
    const sid = "sess-owner";
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      await until(() => existsSync(ownerPath(sid)), "the owner marker");
      expect(owner(sid)).toEqual({ pid: process.pid, started_at: expect.any(Number), extension_version: EXTENSION_VERSION });
      unlinkSync(ownerPath(sid));
      ext.manager.fireReconnect();
      await settleAsync();
      expect(owner(sid).pid).toBe(process.pid);
    } finally {
      await ext.shutdown();
    }
    expect(existsSync(ownerPath(sid))).toBe(false);
  });

  it("is left in place at teardown when another process owns it", async () => {
    const sid = "sess-taken";
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    await until(() => existsSync(ownerPath(sid)), "the owner marker");
    writeFileSync(ownerPath(sid), JSON.stringify({ pid: process.pid + 1, started_at: 1, extension_version: "0" }));
    await ext.shutdown();
    expect(owner(sid).pid).toBe(process.pid + 1);
  });
});
