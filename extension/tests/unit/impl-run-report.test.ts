/** One completion notice per run, owed on disk until it is in the session. */
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath, writeAgentChildRecord, type AgentChildRecord } from "../../src/subagent/agent-records";
import { fakeHostCtx, hostedFakeState, resetHostedFakes, settleAsync, startHostedExtension, until, wakeDetails, type SentMessage } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-report-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
beforeEach(() => vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] }));
afterEach(() => {
  vi.useRealTimers();
  resetHostedFakes();
});

type Ext = Awaited<ReturnType<typeof startHostedExtension>>;
const record = (sessionId: string, childId: string): AgentChildRecord =>
  JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8"));
const done = (ext: Ext) => ext.pi.sent.filter((sent) => (sent.message.details as { kind?: string })?.kind === "subagent-done");
const answer = (ext: Ext, childId: string) =>
  ext.manager.finish(childId, { content: [{ type: "text", text: "answer" }], stopReason: "stop" });
/** pi's message_end for a sent wake, and the event after it, by when pi has appended it. */
async function inject(ext: Ext, sent: SentMessage): Promise<void> {
  await ext.pi.emit("message_end", { message: { role: "custom", ...sent.message } }, ext.ctx);
  await ext.pi.emit("agent_settled", {}, ext.ctx);
}

describe("reporting a run", () => {
  it("is marked owed before the send and cleared only once the notice is in the session", async () => {
    const ext = await startHostedExtension({ sessionId: "s-order", cwd: home });
    try {
      const childId = await ext.spawnChild();
      let atSend: boolean | undefined;
      const send = ext.pi.api.sendMessage.bind(ext.pi.api);
      ext.pi.api.sendMessage = ((message, options) => {
        atSend = record("s-order", childId).wake_due;
        send(message, options);
      }) as typeof ext.pi.api.sendMessage;
      answer(ext, childId);
      await until(() => done(ext).length === 1, "the notice");
      expect(atSend).toBe(true);
      await ext.pi.emit("message_end", { message: { role: "custom", ...done(ext)[0]!.message } }, ext.ctx);
      expect(record("s-order", childId).wake_due).toBe(true);
      await ext.pi.emit("agent_settled", {}, ext.ctx);
      expect(record("s-order", childId).wake_due).toBe(false);
    } finally {
      await ext.shutdown();
    }
  });

  it("is tried five times a second apart, stays owed, and is sent once at the next session start", async () => {
    const sessionId = "s-failing";
    const ext = await startHostedExtension({ sessionId, cwd: home });
    let childId = "";
    let sends = 0;
    try {
      childId = await ext.spawnChild();
      ext.pi.api.sendMessage = (() => {
        sends++;
        throw new Error("no session to send into");
      }) as typeof ext.pi.api.sendMessage;
      answer(ext, childId);
      await until(() => sends === 1, "the first send");
      for (let attempt = 2; attempt <= 5; attempt++) {
        await vi.advanceTimersByTimeAsync(999);
        await settleAsync(10);
        expect(sends).toBe(attempt - 1);
        await vi.advanceTimersByTimeAsync(1);
        await settleAsync(10);
        expect(sends).toBe(attempt);
      }
      await vi.advanceTimersByTimeAsync(60_000);
      await settleAsync(10);
      expect(sends).toBe(5);
      expect(record(sessionId, childId).wake_due).toBe(true);
    } finally {
      await ext.shutdown();
    }
    const next = await startHostedExtension({ sessionId, cwd: home, reason: "resume" });
    try {
      await settleAsync(30);
      expect(done(next)).toHaveLength(1);
      expect(JSON.stringify(done(next)[0]!.message.details)).toContain("answer");
      await inject(next, done(next)[0]!);
      expect(record(sessionId, childId).wake_due).toBe(false);
    } finally {
      await next.shutdown();
    }
    const third = await startHostedExtension({ sessionId, cwd: home, reason: "resume" });
    try {
      await settleAsync(30);
      expect(third.pi.sent).toHaveLength(0);
    } finally {
      await third.shutdown();
    }
  });

  it("says the same outcome once, however often the daemon is asked again", async () => {
    const sessionId = "s-once";
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: "ch_once", run_id: "run_once", session_id: sessionId, name: "w", agent: "worker",
      status: "completed", started_at: Date.now() - 100, result_tail: "r", wake_due: true,
    });
    const ext = await startHostedExtension({ sessionId, cwd: home, reason: "resume" });
    try {
      await settleAsync(30);
      ext.manager.fireReconnect();
      ext.manager.fireReconnect();
      await vi.advanceTimersByTimeAsync(60_000);
      await settleAsync(30);
      expect(done(ext)).toHaveLength(1);
    } finally {
      await ext.shutdown();
    }
  });

  it("is sent again to a session that was left before the notice got in, in the same process", async () => {
    const sessionId = "s-switch";
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: "ch_switch", run_id: "run_switch", session_id: sessionId, name: "w", agent: "worker",
      status: "completed", started_at: Date.now() - 100, result_tail: "r", wake_due: true,
    });
    const ext = await startHostedExtension({ sessionId, cwd: home, reason: "resume" });
    try {
      await settleAsync(30);
      expect(done(ext)).toHaveLength(1);
      await ext.pi.emit("session_shutdown", { reason: "new" }, ext.ctx);
      await ext.pi.emit("session_start", { reason: "new" }, fakeHostCtx("s-other", home));
      await ext.pi.emit("session_start", { reason: "resume" }, ext.ctx);
      await settleAsync(30);
      expect(done(ext)).toHaveLength(2);
      expect(hostedFakeState().instances.every((m) => m.spawns.length === 0)).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("lists a sibling that finished before the restart, with its turn and usage kept on disk", async () => {
    const sessionId = "s-sibling";
    const base = { v: 1 as const, kind: "agent" as const, run_id: "run_sib", session_id: sessionId, agent: "worker" };
    writeAgentChildRecord(home, {
      ...base, child_id: "ch_first", name: "first", status: "completed", turn: 3, tokens_input: 7,
      started_at: Date.now() - 200, ended_at: Date.now() - 100, result_tail: "first result",
    });
    writeAgentChildRecord(home, { ...base, child_id: "ch_second", name: "second", status: "running", started_at: Date.now() - 150 });
    hostedFakeState().lookups.set("ch_second", { activity: "idle", residency: "parked", last_settle: "completed", last_text: "second result" });
    const ext = await startHostedExtension({ sessionId, cwd: home, reason: "resume" });
    try {
      await settleAsync(30);
      expect(done(ext)).toHaveLength(1);
      expect(wakeDetails(ext.pi.sent, "subagent-done")[0]).toMatchObject({
        children: [{ childId: "ch_first", turn: 3, result: "first result" }, { childId: "ch_second", result: "second result" }],
      });
      expect(record(sessionId, "ch_first")).toMatchObject({ turn: 3, tokens_input: 7, result_tail: "first result" });
    } finally {
      await ext.shutdown();
    }
  });
});
