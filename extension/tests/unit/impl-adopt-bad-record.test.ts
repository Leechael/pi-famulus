/**
 * One child record that cannot be written costs that record only: the other
 * children and runs are adopted and reported as if it were not there. And no
 * state of a child that cannot be reattached reaches disk but its last one.
 */
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath, writeAgentChildRecord } from "../../src/subagent/agent-records";
import {
  FakeHostedManager,
  hostedFakeState,
  resetHostedFakes,
  settleAsync,
  startHostedExtension,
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

/** While set, no record of this child can be replaced. */
const broken = vi.hoisted(() => ({ childId: "" }));
/** Every child record put in place, as written. */
const writes = vi.hoisted(() => [] as Array<{ child_id: string; status: string; conversation_gone?: boolean }>);
vi.mock("node:fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:fs")>();
  return {
    ...actual,
    renameSync: ((from: string, to: string) => {
      if (broken.childId && String(to).endsWith(`${broken.childId}.json`)) throw new Error("disk refused the write");
      if (/ch_[0-9a-f]{8}\.json$/.test(String(to))) writes.push(JSON.parse(actual.readFileSync(from, "utf8") as string));
      actual.renameSync(from, to);
    }) as typeof actual.renameSync,
  };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-bad-record-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => {
  broken.childId = "";
  vi.restoreAllMocks();
  resetHostedFakes();
});

const BAD = "ch_0000000a";
const GOOD = "ch_0000000b";

type Done = { runId: string; children: { childId: string; status: string }[] };

interface Seeded {
  id: string;
  run: string;
  /** What the daemon says of it; a "done" child finished with no parent. */
  daemon: "running" | "done";
}

/** Records in the order given, the first the oldest; then `BAD` breaks. */
async function adoptWithBadRecord(sessionId: string, children: Seeded[]) {
  for (const [index, child] of children.entries()) {
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: child.id, run_id: child.run, session_id: sessionId, name: child.id, agent: "worker",
      status: "running", started_at: Date.now() - 10_000 + index, prompt_head: "work",
    });
    writeSessionFile(join(home, "agents", "sessions"), child.id, home);
    hostedFakeState().lookups.set(child.id, child.daemon === "running"
      ? { activity: "running", residency: "warm", last_text: "so far" }
      : { activity: "idle", residency: "parked", last_settle: "completed", last_text: "finished alone" });
  }
  broken.childId = BAD;
  const ext = await startHostedExtension({ sessionId, cwd: home, reason: "resume" });
  await settleAsync(30);
  return ext;
}

const reports = (ext: Awaited<ReturnType<typeof adoptWithBadRecord>>) =>
  wakeDetails(ext.pi.sent, "subagent-done") as unknown as Done[];
const listed = (done: Done | undefined) => Object.fromEntries((done?.children ?? []).map((c) => [c.childId, c.status]));
const finish = (ext: Awaited<ReturnType<typeof adoptWithBadRecord>>, childId: string) =>
  ext.manager.finish(childId, { content: [{ type: "text", text: `${childId} answered` }], stopReason: "stop" });
const statusOnDisk = (sessionId: string, childId: string): string =>
  JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8")).status;

describe("adopting children when one record cannot be written", () => {
  it("still adopts and reports another run", async () => {
    const ext = await adoptWithBadRecord("sess-bad-other-run", [
      { id: BAD, run: "run_bad", daemon: "running" },
      { id: GOOD, run: "run_good", daemon: "done" },
    ]);
    try {
      await until(() => reports(ext).some((done) => done.runId === "run_good"), "the other run's report");
      expect(listed(reports(ext).find((done) => done.runId === "run_good"))).toEqual({ [GOOD]: "completed" });
      finish(ext, BAD);
      await until(() => reports(ext).some((done) => done.runId === "run_bad"), "the bad record's run");
    } finally {
      await ext.shutdown();
    }
  });

  it.each([
    ["had finished alone", "done" as const, false],
    ["cannot be reattached", "running" as const, true],
    ["is reattached", "running" as const, false],
  ])("still reattaches the live sibling of a child that %s", async (kind, daemon, refuse) => {
    const sessionId = `sess-bad-sibling-${kind.replaceAll(" ", "-")}`;
    if (refuse) {
      vi.spyOn(FakeHostedManager.prototype, "agentWatch").mockImplementation((async (childId: string) => {
        if (childId === BAD) throw new Error("watch refused");
      }) as never);
    }
    const ext = await adoptWithBadRecord(sessionId, [
      { id: BAD, run: "run_one", daemon },
      { id: GOOD, run: "run_one", daemon: "running" },
    ]);
    try {
      finish(ext, GOOD);
      if (kind === "is reattached") finish(ext, BAD);
      await until(() => reports(ext).length === 1, "the run's report");
      expect(listed(reports(ext)[0])).toEqual({ [BAD]: refuse ? "interrupted" : "completed", [GOOD]: "completed" });
      expect(statusOnDisk(sessionId, GOOD)).toBe("completed");
    } finally {
      await ext.shutdown();
    }
  });
});

describe("adopting a running child whose conversation is gone", () => {
  // An id of its own: an earlier test's session file would let it reattach.
  const LOST = "ch_0000000c";

  it("never records it as running and gone at once", async () => {
    const sessionId = "sess-gone-running";
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: LOST, run_id: "run_gone", session_id: sessionId, name: "w", agent: "worker",
      status: "running", started_at: Date.now() - 2000, prompt_head: "work", had_turn: true,
    });
    // Running by the daemon's account, with no process to watch and no file.
    hostedFakeState().lookups.set(LOST, { activity: "running", residency: "parked" });
    writes.length = 0;
    const ext = await startHostedExtension({ sessionId, cwd: home, reason: "resume" });
    try {
      await until(() => reports(ext).length === 1, "the run's report");
      const seen = writes.filter((write) => write.child_id === LOST);
      expect(seen.filter((write) => write.status === "running" && write.conversation_gone)).toEqual([]);
      expect(seen.at(-1)).toMatchObject({ status: "interrupted", conversation_gone: true });
    } finally {
      await ext.shutdown();
    }
  });
});
