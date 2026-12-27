/**
 * `writer_pid` is the ownership proof trimming rests on. Rewriting another
 * process's record must not take it over; adopting the child does.
 */
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath, updateAgentChildMetrics } from "../../src/subagent/agent-records";
import { FAMULUS_WAKE_CUSTOM_TYPE } from "../../src/wake";
import { hostedFakeState, resetHostedFakes, settleAsync, startHostedExtension, until, writeSessionFile } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-stamp-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
writeFileSync(join(home, "config.json"), JSON.stringify({ finishedAgentRetention: "0s", subagent: { stallMs: 24 * 3_600_000 } }));
afterAll(() => rmSync(home, { recursive: true, force: true }));
beforeEach(() => vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] }));
afterEach(() => {
  vi.useRealTimers();
  resetHostedFakes();
});

/** Instance A: another process that is still alive. */
const A = process.ppid;

function seedOfA(sessionId: string, childId: string, extra: Record<string, unknown>): void {
  const path = agentRecordPath(home, sessionId, childId);
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, JSON.stringify({
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name: childId, agent: "worker",
    status: "completed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000, writer_pid: A, ...extra,
  }));
}
const record = (sessionId: string, childId: string) => JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8"));
const nextTrim = async () => {
  await vi.advanceTimersByTimeAsync(5 * 60_000);
  await settleAsync();
};

describe("the writer stamp", () => {
  it("stays A's when B clears a wake it finds delivered, so B does not trim the record", async () => {
    const sid = "sess-stamp-replay";
    const childId = "ch_0000e001";
    const dir = mkdtempSync(join(home, "parent-"));
    const session = SessionManager.create(dir, join(dir, "sessions"));
    session.appendMessage({ role: "user", content: "seed", timestamp: Date.now() });
    session.appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, "done", true, {
      kind: "subagent-done", runId: `run_${childId}`, children: [{ childId, turn: 1 }],
    });
    seedOfA(sid, childId, { wake_due: true });
    const ext = await startHostedExtension({ sessionId: sid, cwd: home, sessionFile: session.getSessionFile()!, reason: "resume" });
    try {
      await until(() => record(sid, childId).wake_due === false, "the flag to be cleared");
      expect(record(sid, childId).writer_pid).toBe(A);
      await nextTrim();
      expect(existsSync(agentRecordPath(home, sid, childId))).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("stays A's through B's warning and recovery rewrites, and becomes B's on resume", async () => {
    const sid = "sess-stamp-warn";
    const childId = "ch_0000e002";
    seedOfA(sid, childId, { status: "running", ended_at: undefined });
    let looks = 0;
    hostedFakeState().lookups.set(childId, {
      get activity() {
        if (looks++ === 0) throw new Error("lookup exploded");
        return "idle";
      },
    });
    const ext = await startHostedExtension({ sessionId: sid, cwd: home, reason: "resume" });
    try {
      await until(() => record(sid, childId).status === "interrupted", "crash recovery to settle it");
      expect(record(sid, childId)).toMatchObject({ reconcile_error: expect.stringContaining("lookup exploded"), writer_pid: A });
      await nextTrim();
      expect(existsSync(agentRecordPath(home, sid, childId))).toBe(true);

      hostedFakeState().lookups.delete(childId);
      writeSessionFile(join(home, "agents", "sessions"), childId, home);
      await ext.run({ action: "resume", child_id: childId, message: "more" });
      expect(record(sid, childId).writer_pid).toBe(process.pid);
    } finally {
      await ext.shutdown();
    }
  });

  it.each([["another process's", A], ["a missing", undefined]])("keeps %s stamp on a metrics refresh", (_label, stamp) => {
    const childId = `ch_metrics_${stamp ?? "none"}`;
    seedOfA("sess-stamp-metrics", childId, { writer_pid: stamp });
    updateAgentChildMetrics(home, "sess-stamp-metrics", childId, { tokens_input: 7 });
    expect(record("sess-stamp-metrics", childId).tokens_input).toBe(7);
    expect(record("sess-stamp-metrics", childId).writer_pid).toBe(stamp);
  });
});
