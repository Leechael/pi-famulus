/**
 * `wake_due` on a subagent record means: the completion wake for this
 * (run, child, turn) has not reached the parent session yet.
 */
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { agentRecordPath, writeAgentChildRecord, type AgentChildRecord } from "../../src/subagent/agent-records";
import { FAMULUS_WAKE_CUSTOM_TYPE } from "../../src/wake";
import { hostedFakeState, resetHostedFakes, settleAsync, startHostedExtension, until, wakeDetails } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-wake-due-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

type Ext = Awaited<ReturnType<typeof startHostedExtension>>;

const record = (sessionId: string, childId: string): AgentChildRecord =>
  JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8"));

/** A parent session file pi would really keep: it has a conversation. */
function sessionFile(): string {
  const dir = mkdtempSync(join(home, "parent-"));
  const session = SessionManager.create(dir, join(dir, "sessions"));
  session.appendMessage({ role: "user", content: "seed", timestamp: Date.now() });
  return session.getSessionFile()!;
}

function seed(sessionId: string, childId: string, extra: Partial<AgentChildRecord>): void {
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name: "worker", agent: "worker",
    status: "completed", started_at: Date.now() - 2000, prompt_head: "work", ...extra,
  });
}

const doneWakes = (ext: Ext) =>
  ext.pi.sent.filter((sent) => (sent.message.details as { kind?: string })?.kind === "subagent-done");
/** pi's message_end for a sent wake: it appends the entry only after the listeners return. */
const inject = (ext: Ext, sent: Ext["pi"]["sent"][number]) =>
  ext.pi.emit("message_end", { message: { role: "custom", ...sent.message } }, ext.ctx);
const nextEvent = (ext: Ext) => ext.pi.emit("agent_settled", {}, ext.ctx);

async function finishedChild(sessionId: string) {
  const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: sessionFile() });
  const childId = await ext.spawnChild("work");
  ext.manager.finish(childId, { content: [{ type: "text", text: "FIRST" }], stopReason: "stop" });
  await until(() => doneWakes(ext).length === 1, "the first wake");
  return { ext, childId };
}

describe("wake_due", () => {
  it("1: is cleared once the wake is in the session, not before the entry can be", async () => {
    const { ext, childId } = await finishedChild("sess-ack");
    try {
      expect(record("sess-ack", childId).wake_due).toBe(true);
      await inject(ext, doneWakes(ext)[0]);
      expect(record("sess-ack", childId).wake_due).toBe(true);
      await nextEvent(ext);
      expect(record("sess-ack", childId).wake_due).toBe(false);
    } finally {
      await ext.shutdown();
    }
  });

  it("2: a delivery for an earlier turn or another run clears nothing", async () => {
    const { ext, childId } = await finishedChild("sess-turns");
    try {
      await ext.run({ action: "resume", child_id: childId, message: "more" });
      await until(() => ext.manager.inputs.some((input) => input.text === "more"), "the resumed prompt");
      expect(record("sess-turns", childId).wake_due).toBe(false);
      ext.manager.finish(childId, { content: [{ type: "text", text: "SECOND" }], stopReason: "stop" });
      await until(() => doneWakes(ext).length === 2, "the second wake");

      await inject(ext, doneWakes(ext)[0]);
      const second = doneWakes(ext)[1];
      const details = second.message.details as { runId: string };
      await inject(ext, { ...second, message: { ...second.message, details: { ...details, runId: "run_other" } } });
      await nextEvent(ext);
      expect(record("sess-turns", childId)).toMatchObject({ turn: 2, wake_due: true });

      await inject(ext, second);
      await nextEvent(ext);
      expect(record("sess-turns", childId).wake_due).toBe(false);
    } finally {
      await ext.shutdown();
    }
  });

  it("3: is cleared when replay finds the wake already in the session file", async () => {
    const childId = "ch_0000c003";
    const file = sessionFile();
    seed("sess-skip", childId, { wake_due: true, ended_at: Date.now() - 100 });
    SessionManager.open(file).appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, "done", true, {
      kind: "subagent-done", runId: `run_${childId}`, children: [{ childId, turn: 1 }],
    });
    const ext = await startHostedExtension({ sessionId: "sess-skip", cwd: home, sessionFile: file, reason: "resume" });
    try {
      await settleAsync(10);
      expect(doneWakes(ext)).toHaveLength(0);
      expect(record("sess-skip", childId).wake_due).toBe(false);
    } finally {
      await ext.shutdown();
    }
  });

  it("4: keeps counting turns after a restart adopts a running child", async () => {
    const childId = "ch_0000c004";
    seed("sess-mono", childId, { status: "running", turn: 3 });
    hostedFakeState().lookups.set(childId, { activity: "running", residency: "warm" });
    const ext = await startHostedExtension({ sessionId: "sess-mono", cwd: home, sessionFile: sessionFile(), reason: "resume" });
    try {
      ext.manager.finish(childId, { content: [{ type: "text", text: "third turn" }] });
      await until(() => doneWakes(ext).length === 1, "the wake");
      expect(wakeDetails(ext.pi.sent, "subagent-done")[0]).toMatchObject({ children: [{ childId, turn: 3 }] });
      expect(record("sess-mono", childId)).toMatchObject({ turn: 3, status: "completed" });
    } finally {
      await ext.shutdown();
    }
  });

  it("5: a child that finished while unattached is stored finished, and is not then reported interrupted", async () => {
    const childId = "ch_0000c005";
    seed("sess-gone", childId, { status: "running" });
    // Parked, not live: the later dead-child pass would report it lost.
    hostedFakeState().lookups.set(childId, { activity: "idle", residency: "parked", last_settle: "completed", last_text: "done offline" });
    const ext = await startHostedExtension({ sessionId: "sess-gone", cwd: home, sessionFile: sessionFile(), reason: "resume" });
    try {
      await settleAsync(20);
      expect(record("sess-gone", childId)).toMatchObject({ status: "completed", wake_due: true, result_tail: "done offline" });
      expect(doneWakes(ext)).toHaveLength(1);
      expect(ext.pi.sent.filter((sent) => (sent.message.content ?? "").includes(childId))).toHaveLength(1);
    } finally {
      await ext.shutdown();
    }
  });

  it("5: is never stored on an unfinished record", () => {
    seed("sess-writer", "ch_0000c006", { wake_due: true });
    seed("sess-writer", "ch_0000c006", { status: "running" });
    expect(record("sess-writer", "ch_0000c006").wake_due).toBe(false);
    seed("sess-writer", "ch_0000c007", { status: "running", wake_due: true });
    expect(record("sess-writer", "ch_0000c007").wake_due).toBe(false);
  });
});
