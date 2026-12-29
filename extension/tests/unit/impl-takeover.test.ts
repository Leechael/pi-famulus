/**
 * Taking over a session's children when it starts, by what the daemon answers
 * about each: running, ended, unknown, or no answer at all.
 */
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath, writeAgentChildRecord, type AgentChildRecord } from "../../src/subagent/agent-records";
import {
  FakeHostedManager, resetHostedFakes, settleAsync, startHostedExtension, textOf, until, wakeDetails, writeSessionFile,
} from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-takeover-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
process.env.PI_CODING_AGENT_DIR = join(home, "pi-agent");
afterAll(() => rmSync(home, { recursive: true, force: true }));

type Found = Record<string, unknown> | null;
type Ext = Awaited<ReturnType<typeof startHostedExtension>>;
type Done = { runId: string; status: string; children: { childId: string; status: string; result: string; error?: string }[] };

/** The daemon: one answer per child, or a list of answers consumed in order. */
const answers = new Map<string, Found | Error | Array<Found | Error>>();
/** What was asked of it, in order. */
let asked: string[] = [];

const running: Found = { activity: "running", residency: "warm" };
const ended = (settle: string, text: string): Found => ({ activity: "idle", residency: "parked", last_settle: settle, last_text: text });
const lost = new Error("pi-famulus request timed out: hosted_lookup");

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  vi.spyOn(FakeHostedManager.prototype, "hostedLookup").mockImplementation(async (query) => {
    const id = query.sessionId!;
    asked.push(`lookup ${id}`);
    const set = answers.get(id) ?? null;
    const next = Array.isArray(set) ? (set.length > 1 ? set.shift()! : set[0]!) : set;
    if (next instanceof Error) throw next;
    return next;
  });
  vi.spyOn(FakeHostedManager.prototype, "agentWatch").mockImplementation(async function (this: FakeHostedManager, ...args: unknown[]) {
    asked.push(`watch ${String(args[0])}`);
  });
});
afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  resetHostedFakes();
  answers.clear();
  asked = [];
});

function seed(sessionId: string, childId: string, extra: Partial<AgentChildRecord> = {}): void {
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${sessionId}`, session_id: sessionId, name: childId, agent: "worker",
    status: "running", started_at: Date.now() - 2000, prompt_head: "work", ...extra,
  });
}
const stored = (sessionId: string, childId: string): AgentChildRecord =>
  JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8"));
const bytes = (sessionId: string, childId: string): string => readFileSync(agentRecordPath(home, sessionId, childId), "utf8");
const reports = (ext: Ext) => wakeDetails(ext.pi.sent, "subagent-done") as unknown as Done[];
const lookups = (childId: string) => asked.filter((line) => line === `lookup ${childId}`).length;

async function start(sessionId: string): Promise<Ext> {
  const ext = await startHostedExtension({ sessionId, cwd: home, reason: "resume" });
  await settleAsync(30);
  return ext;
}
const advance = async (ms: number) => {
  await vi.advanceTimersByTimeAsync(ms);
  await settleAsync(30);
};

describe("taking over a child", () => {
  it("running: watches it, asks once more, then waits for it to end", async () => {
    seed("s-run", "ch_run");
    answers.set("ch_run", running);
    const ext = await start("s-run");
    try {
      expect(asked.filter((line) => line.endsWith(" ch_run"))).toEqual(["lookup ch_run", "watch ch_run", "lookup ch_run"]);
      expect([ext.manager.spawns.length, ext.manager.inputs.length, reports(ext).length]).toEqual([0, 0, 0]);
      answers.set("ch_run", ended("completed", "the answer"));
      ext.manager.finish("ch_run", { content: [{ type: "text", text: "the answer" }], stopReason: "stop" });
      await settleAsync(30);
      expect(reports(ext)).toMatchObject([{ status: "completed", children: [{ childId: "ch_run", result: "the answer" }] }]);
      expect(stored("s-run", "ch_run")).toMatchObject({ status: "completed", result_tail: "the answer" });
    } finally {
      await ext.shutdown();
    }
  });

  it.each([
    ["completed", "completed"],
    ["failed", "failed"],
    ["aborted", "interrupted"],
  ])("ended (%s): takes the daemon's status and last text", async (settle, status) => {
    const session = `s-ended-${settle}`;
    seed(session, "ch_ended");
    answers.set("ch_ended", ended(settle, `text of ${settle}`));
    const ext = await start(session);
    try {
      expect(reports(ext)).toMatchObject([{ children: [{ childId: "ch_ended", status, result: `text of ${settle}` }] }]);
      expect(stored(session, "ch_ended")).toMatchObject({ status, result_tail: `text of ${settle}`, wake_due: true });
      expect(ext.manager.spawns).toHaveLength(0);
    } finally {
      await ext.shutdown();
    }
  });

  it.each([
    ["completed", "completed"],
    ["failed", "failed"],
    ["aborted", "interrupted"],
  ])("ended between the watch and the second lookup (%s): keeps its real status and text", async (settle, status) => {
    const session = `s-between-${settle}`;
    seed(session, "ch_between");
    answers.set("ch_between", [running, ended(settle, `text of ${settle}`)]);
    const ext = await start(session);
    try {
      expect(reports(ext)).toMatchObject([{ children: [{ status, result: `text of ${settle}` }] }]);
      expect(reports(ext)).toHaveLength(1);
      expect(stored(session, "ch_between")).toMatchObject({ status, result_tail: `text of ${settle}` });
    } finally {
      await ext.shutdown();
    }
  });

  it.each([
    ["completed", "completed", "stop"],
    ["failed", "failed", "error"],
    ["aborted", "interrupted", "aborted"],
  ])("ending after the takeover (%s) is reported as that", async (settle, status, stopReason) => {
    const session = `s-after-${settle}`;
    seed(session, "ch_after");
    answers.set("ch_after", running);
    const ext = await start(session);
    try {
      answers.set("ch_after", ended(settle, "partial"));
      ext.manager.finish("ch_after", { content: [{ type: "text", text: "partial" }], stopReason });
      await settleAsync(30);
      expect(reports(ext)).toMatchObject([{ children: [{ status, result: "partial" }] }]);
      expect(reports(ext)).toHaveLength(1);
    } finally {
      await ext.shutdown();
    }
  });

  it("a run that ends during the takeover lookup, after the watch, is still heard", async () => {
    seed("s-race", "ch_race");
    let looks = 0;
    let managerRef: FakeHostedManager | undefined;
    vi.mocked(FakeHostedManager.prototype.hostedLookup).mockImplementation(async function (this: FakeHostedManager) {
      managerRef = this;
      if (++looks !== 2) return running;
      // The reply says running; the run settles before the reply is acted on.
      managerRef.finish("ch_race", { content: [{ type: "text", text: "just in time" }], stopReason: "stop" });
      return running;
    });
    const ext = await start("s-race");
    try {
      expect(reports(ext)).toMatchObject([{ children: [{ status: "completed", result: "just in time" }] }]);
    } finally {
      await ext.shutdown();
    }
  });

  it("a child that ends while the connection is down is found over at the reconnect", async () => {
    seed("s-outage", "ch_outage");
    answers.set("ch_outage", running);
    const ext = await start("s-outage");
    try {
      answers.set("ch_outage", ended("completed", "done in the dark"));
      ext.manager.fireReconnect();
      await settleAsync(30);
      expect(reports(ext)).toMatchObject([{ children: [{ status: "completed", result: "done in the dark" }] }]);
      expect(reports(ext)).toHaveLength(1);
    } finally {
      await ext.shutdown();
    }
  });

  it("a reconnect whose lookup fails does not take a live child for gone", async () => {
    seed("s-blip", "ch_blip");
    answers.set("ch_blip", running);
    const ext = await start("s-blip");
    try {
      answers.set("ch_blip", lost);
      ext.manager.fireReconnect();
      await settleAsync(30);
      expect(ext.pi.sent).toHaveLength(0);
      expect(stored("s-blip", "ch_blip").status).toBe("running");
    } finally {
      await ext.shutdown();
    }
  });

  it("unknown to the daemon: interrupted, in its run's notice", async () => {
    seed("s-unknown", "ch_unknown");
    const ext = await start("s-unknown");
    try {
      expect(reports(ext)).toMatchObject([{ children: [{ childId: "ch_unknown", status: "interrupted" }] }]);
      expect(ext.pi.sent).toHaveLength(1);
      expect(stored("s-unknown", "ch_unknown").status).toBe("interrupted");
    } finally {
      await ext.shutdown();
    }
  });

  it("no answer: writes and says nothing, asks again after 1, 5 and 30 seconds", async () => {
    seed("s-mute", "ch_mute");
    seed("s-mute", "ch_done", { status: "completed", wake_due: true, result_tail: "sibling" });
    answers.set("ch_mute", lost);
    const before = [bytes("s-mute", "ch_mute"), bytes("s-mute", "ch_done")];
    const ext = await start("s-mute");
    try {
      expect(lookups("ch_mute")).toBe(1);
      for (const [delay, count] of [[1_000, 2], [5_000, 3], [30_000, 4]] as const) {
        await advance(delay - 1);
        expect(lookups("ch_mute")).toBe(count - 1);
        await advance(1);
        expect(lookups("ch_mute")).toBe(count);
      }
      await advance(600_000);
      expect(lookups("ch_mute")).toBe(4);
      expect(ext.pi.sent).toHaveLength(0);
      expect([bytes("s-mute", "ch_mute"), bytes("s-mute", "ch_done")]).toEqual(before);

      answers.set("ch_mute", ended("completed", "heard at last"));
      ext.manager.fireReconnect();
      await settleAsync(30);
      expect(reports(ext)).toHaveLength(1);
      expect(Object.fromEntries(reports(ext)[0]!.children.map((c) => [c.childId, c.result]))).toEqual({ ch_done: "sibling", ch_mute: "heard at last" });
      expect(ext.pi.sent).toHaveLength(1);
    } finally {
      await ext.shutdown();
    }
  });

  it("no answer to the second lookup: the same", async () => {
    seed("s-half", "ch_half");
    answers.set("ch_half", [running, lost, ended("completed", "later")]);
    const before = bytes("s-half", "ch_half");
    const ext = await start("s-half");
    try {
      expect(ext.pi.sent).toHaveLength(0);
      expect(bytes("s-half", "ch_half")).toBe(before);
      await advance(1_000);
      expect(reports(ext)).toMatchObject([{ children: [{ status: "completed", result: "later" }] }]);
    } finally {
      await ext.shutdown();
    }
  });

  it("two children, one unknown and one live: one notice, after the live one ends", async () => {
    seed("s-pair", "ch_live", { started_at: Date.now() - 3000 });
    seed("s-pair", "ch_gone");
    answers.set("ch_live", running);
    const ext = await start("s-pair");
    try {
      expect(ext.pi.sent).toHaveLength(0);
      answers.set("ch_live", ended("completed", "live one"));
      ext.manager.finish("ch_live", { content: [{ type: "text", text: "live one" }], stopReason: "stop" });
      await settleAsync(30);
      expect(ext.pi.sent).toHaveLength(1);
      expect(reports(ext)[0]!.children.map((c) => [c.childId, c.status])).toEqual([["ch_live", "completed"], ["ch_gone", "interrupted"]]);
    } finally {
      await ext.shutdown();
    }
  });
});

describe("naming a child that is known but not attached", () => {
  /** A finished child as its record left it, conversation included. */
  const finished = (sessionId: string, childId: string, extra: Partial<AgentChildRecord> = {}): void => {
    seed(sessionId, childId, { status: "completed", had_conversation: true, result_tail: `result of ${childId}`, ...extra });
    writeSessionFile(childId);
  };
  const requests = (ext: Ext) => ({
    spawns: ext.manager.spawns.map((s) => [s.childId, s.runId, s.conversation]),
    inputs: ext.manager.inputs.map((i) => [i.childId, i.op, i.text, i.conversation]),
  });
  const prompted = (ext: Ext, count = 1) => until(() => ext.manager.inputs.length >= count, "the input");

  it.each([
    ["run_id and child_id", true],
    ["child_id alone", false],
  ])("resumes a finished child taken over with its notice owed, by %s", async (_how, withRun) => {
    const session = `s-owed-${withRun}`;
    const childId = `ch_owed_${withRun}`;
    finished(session, childId, { wake_due: true });
    const ext = await start(session);
    try {
      expect(reports(ext)).toHaveLength(1);
      await ext.run({ action: "resume", ...(withRun ? { run_id: `run_${session}` } : {}), child_id: childId, message: "again" });
      await prompted(ext);
      expect(requests(ext)).toEqual({
        spawns: [[childId, `run_${session}`, "required"]],
        inputs: [[childId, "prompt", expect.stringContaining("again"), "required"]],
      });
    } finally {
      await ext.shutdown();
    }
  });

  it.each(["resume", "steer"])("takes %s of a one-child run by run_id alone", async (action) => {
    const session = `s-only-${action}`;
    const childId = `ch_only_${action}`;
    finished(session, childId, { wake_due: true });
    const ext = await start(session);
    try {
      await ext.run({ action, run_id: `run_${session}`, message: "again" });
      await prompted(ext);
      expect(requests(ext)).toEqual({
        spawns: [[childId, `run_${session}`, "required"]],
        inputs: [[childId, "prompt", expect.stringContaining("again"), "required"]],
      });
    } finally {
      await ext.shutdown();
    }
  });

  it("starts nothing for a run of several children named by run_id alone", async () => {
    finished("s-many", "ch_one", { wake_due: true });
    finished("s-many", "ch_other", { wake_due: true });
    const ext = await start("s-many");
    try {
      const call = (action: string) => ext.run({ action, run_id: "run_s-many", message: "again" });
      await expect(call("resume")).rejects.toThrow("resume requires child_id");
      await expect(call("steer")).rejects.toThrow("has 0 running subagents; specify child_id");
      expect(requests(ext)).toEqual({ spawns: [], inputs: [] });
    } finally {
      await ext.shutdown();
    }
  });

  it("keeps the rest of a run in view, and resumable, after one child of it was resumed", async () => {
    finished("s-two", "ch_first", { started_at: Date.now() - 3000 });
    finished("s-two", "ch_second");
    const ext = await start("s-two");
    try {
      await ext.run({ action: "resume", run_id: "run_s-two", child_id: "ch_first", message: "one" });
      await prompted(ext);
      for (const action of ["get", "status"]) {
        const text = textOf(await ext.run({ action, run_id: "run_s-two" }));
        expect(text).toContain("ch_first");
        expect(text).toContain("ch_second");
      }
      await ext.run({ action: "resume", run_id: "run_s-two", child_id: "ch_second", message: "two" });
      await prompted(ext, 2);
      expect(ext.manager.inputs.map((i) => i.childId)).toEqual(["ch_first", "ch_second"]);
    } finally {
      await ext.shutdown();
    }
  });

  it("sends agent_message to a finished child taken over with its notice owed", async () => {
    finished("s-msg", "ch_msg", { wake_due: true });
    const ext = await start("s-msg");
    try {
      const sent = await ext.pi.tool("agent_message").execute(
        "call", { action: "send", to: "ch_msg", message: "more" }, undefined, undefined, ext.ctx,
      );
      expect(textOf(sent)).not.toContain("Unknown child");
      await prompted(ext);
      expect(ext.manager.inputs.map((i) => i.childId)).toEqual(["ch_msg"]);
    } finally {
      await ext.shutdown();
    }
  });
});

// What a daemon returns for a child that ended while nobody listened. A turn that
// pi closed with a bare `agent_settled` is `unknown` unless the daemon could tell
// from the last message; `aborted` is its word for an interrupted turn.
describe("the report of a child that ended while this session was away", () => {
  const UNRECORDED = "turn ended while this session was away; how it ended was not recorded";
  const idle = { activity: "idle", residency: "parked" };
  const cases: [string, Found, { status: string; result: string; error?: string }][] = [
    ["unknown, with a last text", ended("unknown", "done"), { status: "interrupted", result: "done", error: UNRECORDED }],
    ["completed", ended("completed", "done"), { status: "completed", result: "done" }],
    ["failed", ended("failed", "half"), { status: "failed", result: "half", error: "hosted child process failed" }],
    ["interrupted", ended("aborted", "half"), { status: "interrupted", result: "half", error: "parent session ended" }],
    ["unknown, without a text", { ...idle, last_settle: "unknown" }, { status: "interrupted", result: "", error: "parent session ended" }],
    ["no answer about the child", null, { status: "interrupted", result: "", error: "parent session ended" }],
  ];

  it.each(cases)("%s", async (name, found, expected) => {
    const session = `s-report-${name.replace(/\W+/g, "-")}`;
    const childId = `ch_${session}`;
    seed(session, childId);
    answers.set(childId, found);
    const ext = await start(session);
    try {
      const [child] = reports(ext)[0]!.children;
      expect({ status: child!.status, result: child!.result, error: child!.error }).toEqual(expected);
      expect(String(ext.pi.sent[0]!.message.content)).toContain(expected.error ?? expected.result);
    } finally {
      await ext.shutdown();
    }
  });

  it("unknown, found at a reconnect, says the same", async () => {
    seed("s-report-outage", "ch_report_outage");
    answers.set("ch_report_outage", running);
    const ext = await start("s-report-outage");
    try {
      answers.set("ch_report_outage", ended("unknown", "done"));
      ext.manager.fireReconnect();
      await settleAsync(30);
      expect(reports(ext)).toMatchObject([{ children: [{ status: "interrupted", result: "done", error: UNRECORDED }] }]);
    } finally {
      await ext.shutdown();
    }
  });
});
