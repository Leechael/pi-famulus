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
describe("wake_due", () => {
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
