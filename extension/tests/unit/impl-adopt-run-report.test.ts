/**
 * A run adopted after a restart is reported once, when its last child ends,
 * whatever happened to each child: reattached, not reattachable, or finished
 * while no parent was watching.
 */
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { agentRecordPath, writeAgentChildRecord, type AgentChildRecord } from "../../src/subagent/agent-records";
import {
  FakeHostedManager,
  hostedFakeState,
  resetHostedFakes,
  settleAsync,
  startHostedExtension,
  textOf,
  until,
  wakeDetails,
  writeSessionFile,
} from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-adopt-run-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => {
  vi.restoreAllMocks();
  resetHostedFakes();
});

type Ext = Awaited<ReturnType<typeof startHostedExtension>>;
type Done = { status: string; children: { childId: string; status: string; result: string; error?: string }[] };

function parentFile(): string {
  const dir = mkdtempSync(join(home, "parent-"));
  const session = SessionManager.create(dir, join(dir, "sessions"));
  session.appendMessage({ role: "user", content: "seed", timestamp: Date.now() });
  return session.getSessionFile()!;
}

const record = (sessionId: string, childId: string): AgentChildRecord =>
  JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8"));
const reports = (ext: Ext) => wakeDetails(ext.pi.sent, "subagent-done") as unknown as Done[];
const listed = (done: Done) => Object.fromEntries(done.children.map((c) => [c.childId, c.status]));

interface Seeded {
  id: string;
  /** What the daemon says of it; "gone" children finished with no parent. */
  daemon: "running" | "done" | "unasked";
  extra?: Partial<AgentChildRecord>;
}

function seed(sessionId: string, children: Seeded[]): void {
  for (const [index, child] of children.entries()) {
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: child.id, run_id: `run_${sessionId}`, session_id: sessionId, name: child.id, agent: "worker",
      status: "running", started_at: Date.now() - 10_000 + index, prompt_head: "work", ...child.extra,
    });
    if (child.daemon === "unasked") continue;
    writeSessionFile(join(home, "agents", "sessions"), child.id, home);
    hostedFakeState().lookups.set(child.id, child.daemon === "running"
      ? { activity: "running", residency: "warm" }
      : { activity: "idle", residency: "parked", last_settle: "completed", last_text: `${child.id} finished alone` });
  }
}

function refuseWatch(...ids: string[]): void {
  vi.spyOn(FakeHostedManager.prototype, "agentWatch").mockImplementation((async (childId: string) => {
    if (ids.includes(childId)) throw new Error("watch refused");
  }) as never);
}

async function adopt(sessionId: string): Promise<Ext> {
  const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: parentFile(), reason: "resume" });
  await settleAsync(30);
  return ext;
}

const finish = (ext: Ext, childId: string) =>
  ext.manager.finish(childId, { content: [{ type: "text", text: `${childId} answered` }], stopReason: "stop" });

const A = "ch_0000000a";
const B = "ch_0000000b";
const C = "ch_0000000c";

describe("adopting a run with more than one child", () => {
  it.each([
    ["the live child is older", [A, B], A, B],
    ["the refused child is older", [B, A], A, B],
  ])("reports nothing until the live child ends, then the whole run once (%s)", async (_case, order, live, refused) => {
    const sessionId = `sess-one-refused-${order[0]}`;
    seed(sessionId, order.map((id) => ({ id, daemon: "running" })));
    refuseWatch(refused);
    const ext = await adopt(sessionId);
    try {
      expect(reports(ext)).toHaveLength(0);
      expect(textOf(await ext.run({ action: "get", run_id: `run_${sessionId}` }))).toContain("running");
      expect(record(sessionId, refused)).toMatchObject({ status: "interrupted", wake_due: true });

      finish(ext, live);
      await until(() => reports(ext).length > 0, "the run's report");
      await settleAsync(30);
      expect(reports(ext)).toHaveLength(1);
      const [done] = reports(ext);
      expect(done.children).toHaveLength(2);
      expect(listed(done)).toEqual({ [live]: "completed", [refused]: "interrupted" });
      expect(done.children.find((c) => c.childId === refused)?.error).toContain("watch refused");
    } finally {
      await ext.shutdown();
    }
  });

  it("reports the run once when no child can be reattached", async () => {
    const sessionId = "sess-all-refused";
    seed(sessionId, [{ id: A, daemon: "running" }, { id: B, daemon: "running" }]);
    refuseWatch(A, B);
    const ext = await adopt(sessionId);
    try {
      expect(reports(ext)).toHaveLength(1);
      expect(listed(reports(ext)[0])).toEqual({ [A]: "interrupted", [B]: "interrupted" });
      expect(record(sessionId, A)).toMatchObject({ status: "interrupted", wake_due: true });
      expect(record(sessionId, B)).toMatchObject({ status: "interrupted", wake_due: true });
    } finally {
      await ext.shutdown();
    }
  });

  it("holds a child that finished alone until its live sibling ends", async () => {
    const sessionId = "sess-gone-and-live";
    seed(sessionId, [{ id: B, daemon: "done" }, { id: A, daemon: "running" }]);
    const ext = await adopt(sessionId);
    try {
      expect(reports(ext)).toHaveLength(0);
      expect(record(sessionId, B)).toMatchObject({ status: "completed", wake_due: true });
      finish(ext, A);
      await until(() => reports(ext).length > 0, "the run's report");
      await settleAsync(30);
      expect(reports(ext)).toHaveLength(1);
      expect(listed(reports(ext)[0])).toEqual({ [A]: "completed", [B]: "completed" });
      expect(reports(ext)[0].children.find((c) => c.childId === B)?.result).toBe(`${B} finished alone`);
    } finally {
      await ext.shutdown();
    }
  });

  it("reports children that all finished alone in one report", async () => {
    const sessionId = "sess-all-gone";
    seed(sessionId, [{ id: A, daemon: "done" }, { id: B, daemon: "done" }]);
    const ext = await adopt(sessionId);
    try {
      expect(reports(ext)).toHaveLength(1);
      expect(reports(ext)[0].status).toBe("completed");
      expect(reports(ext)[0].children.map((c) => c.result).sort()).toEqual([`${A} finished alone`, `${B} finished alone`]);
    } finally {
      await ext.shutdown();
    }
  });

  it("lists a sibling that had already ended, and keeps what its record says", async () => {
    const sessionId = "sess-earlier-sibling";
    seed(sessionId, [
      { id: C, daemon: "unasked", extra: { status: "completed", ended_at: Date.now(), result_tail: "earlier", model: "p/m", conversation_gone: true } },
      { id: A, daemon: "running" },
      { id: B, daemon: "running" },
    ]);
    refuseWatch(B);
    const ext = await adopt(sessionId);
    try {
      expect(reports(ext)).toHaveLength(0);
      finish(ext, A);
      await until(() => reports(ext).length > 0, "the run's report");
      await settleAsync(30);
      expect(reports(ext)).toHaveLength(1);
      expect(listed(reports(ext)[0])).toEqual({ [A]: "completed", [B]: "interrupted", [C]: "completed" });
      expect(record(sessionId, C)).toMatchObject({ status: "completed", result_tail: "earlier", model: "p/m", conversation_gone: true });
    } finally {
      await ext.shutdown();
    }
  });

  it("counts a child whose agent definition is gone as one it cannot reattach", async () => {
    const sessionId = "sess-no-definition";
    seed(sessionId, [{ id: A, daemon: "running" }, { id: B, daemon: "running", extra: { agent: "no-such-agent" } }]);
    const ext = await adopt(sessionId);
    try {
      expect(reports(ext)).toHaveLength(0);
      finish(ext, A);
      await until(() => reports(ext).length > 0, "the run's report");
      await settleAsync(30);
      expect(reports(ext)).toHaveLength(1);
      expect(listed(reports(ext)[0])).toEqual({ [A]: "completed", [B]: "interrupted" });
    } finally {
      await ext.shutdown();
    }
  });

  it("still reports the refused child after a second restart, once", async () => {
    const sessionId = "sess-restart-twice";
    seed(sessionId, [{ id: A, daemon: "running" }, { id: B, daemon: "running" }]);
    process.env.PI_FAMULUS_DETACH_ON_SHUTDOWN = "1";
    refuseWatch(B);
    try {
      const first = await adopt(sessionId);
      expect(reports(first)).toHaveLength(0);
      await first.shutdown();
    } finally {
      delete process.env.PI_FAMULUS_DETACH_ON_SHUTDOWN;
    }
    const again = await adopt(sessionId);
    try {
      expect(reports(again)).toHaveLength(0);
      finish(again, A);
      await until(() => reports(again).length > 0, "the run's report");
      await settleAsync(30);
      expect(reports(again)).toHaveLength(1);
      expect(listed(reports(again)[0])).toEqual({ [A]: "completed", [B]: "interrupted" });
    } finally {
      await again.shutdown();
    }
  });
});
