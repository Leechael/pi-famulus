/**
 * Every spawn and input says what its text assumes of the child: `fresh` only
 * where the text was just composed with the child's task, `required` otherwise.
 * The daemon here enforces that against the process that receives the text, so
 * a wrong value fails the test.
 */
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, symlinkSync, mkdirSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ManagerClient, ManagerError } from "../../src/manager-client";
import { agentRecordPath, writeAgentChildRecord, type AgentChildRecord } from "../../src/subagent/agent-records";
import type { Conversation } from "../../src/subagent/types";
import {
  FakeHostedManager,
  resetHostedFakes,
  settleAsync,
  startHostedExtension,
  textOf,
  until,
  writeSessionFile,
  type SpawnInput,
} from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-intent-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));

const archive = () => join(home, "agents", "sessions");
const sessionFiles = (childId: string): string[] =>
  existsSync(archive()) ? readdirSync(archive()).filter((name) => name.endsWith(`_${childId}.jsonl`)).map((name) => join(archive(), name)) : [];
const hasHistory = (childId: string): boolean => sessionFiles(childId).some((file) => statSync(file).size > 0);
const removeFiles = (childId: string): void => sessionFiles(childId).forEach((file) => rmSync(file));

/** A child as the daemon knows it. `holds`: its process has a conversation. */
interface Hosted {
  running: boolean;
  holds: boolean;
  hadTurn: boolean;
}

interface Request {
  childId: string;
  op: string;
  text: string;
  conversation: Conversation;
}

class Daemon {
  readonly children = new Map<string, Hosted>();
  readonly delivered: Request[] = [];
  readonly asked: Request[] = [];
  readonly spawned: Array<{ childId: string; conversation: Conversation; named: boolean }> = [];
  /** Run once, between what the extension saw and the daemon's own check. */
  beforeSpawn: ((childId: string) => void) | undefined;
  beforeInput: ((childId: string) => void) | undefined;
  /** Run once, when the extension starts watching what it spawned. */
  onWatch: ((childId: string) => void) | undefined;

  install(): void {
    const daemon = this;
    const spawn = FakeHostedManager.prototype.agentSpawn;
    vi.spyOn(FakeHostedManager.prototype, "agentSpawn").mockImplementation(async function (this: FakeHostedManager, input: SpawnInput) {
      const before = daemon.beforeSpawn;
      daemon.beforeSpawn = undefined;
      before?.(input.childId);
      const flag = input.argv.indexOf("--session");
      const named = flag === -1 ? input.sessionFile : input.argv[flag + 1];
      daemon.start(input.childId, input.conversation, named);
      const reply = await spawn.call(this, input);
      // pi writes its session file at the first reply, not at launch.
      if (named === undefined && !daemon.children.get(input.childId)!.hadTurn) removeFiles(input.childId);
      return reply;
    });
    const send = FakeHostedManager.prototype.agentInput;
    vi.spyOn(FakeHostedManager.prototype, "agentInput").mockImplementation(async function (this: FakeHostedManager, childId, op, text, source, conversation) {
      if (op === "abort") return {};
      const before = daemon.beforeInput;
      daemon.beforeInput = undefined;
      before?.(childId);
      daemon.input({ childId, op, text, conversation });
      return send.call(this, childId, op, text, source, conversation);
    });
    vi.spyOn(FakeHostedManager.prototype, "agentWatch").mockImplementation((async (childId: string) => {
      const watch = daemon.onWatch;
      daemon.onWatch = undefined;
      watch?.(childId);
    }) as never);
    vi.spyOn(FakeHostedManager.prototype, "hostedLookup").mockImplementation(async (query) => {
      const child = daemon.children.get(query.sessionId ?? "");
      return child
        ? { child_id: query.sessionId, residency: child.running ? "warm" : "parked", activity: "idle", had_turn: child.hadTurn }
        : null;
    });
  }

  private start(childId: string, conversation: Conversation, named: string | undefined): void {
    if (conversation !== "required" && conversation !== "fresh") throw new Error("no conversation value");
    this.spawned.push({ childId, conversation, named: named !== undefined });
    const known = this.children.get(childId);
    if (known?.running) return;
    const usable = named !== undefined && existsSync(named) && statSync(named).size > 0;
    if (named !== undefined) {
      if (conversation === "fresh") throw new ManagerError("E_BAD_REQUEST", "fresh with a session file");
      if (!usable) throw new ManagerError("E_NO_SESSION", "the session file is gone");
    } else if (conversation === "fresh") {
      if (known?.hadTurn || hasHistory(childId)) throw new ManagerError("E_SESSION_EXISTS", "it has a conversation");
    } else if (!hasHistory(childId)) {
      throw new ManagerError("E_NO_SESSION", "there is no session file");
    }
    this.children.set(childId, { running: true, holds: conversation === "required", hadTurn: known?.hadTurn ?? false });
  }

  private input(request: Request): void {
    this.asked.push(request);
    const child = this.children.get(request.childId);
    if (!child) throw new ManagerError("E_NOT_FOUND", "unknown child");
    const fresh = request.conversation === "fresh";
    const holds = child.running ? child.holds : hasHistory(request.childId);
    if (fresh && (holds || child.hadTurn)) throw new ManagerError("E_SESSION_EXISTS", "it has a conversation");
    if (!fresh && !holds) throw new ManagerError("E_NO_SESSION", "there is no conversation to continue");
    child.running = true;
    child.holds = true;
    this.delivered.push(request);
  }

  /** The process goes away; what it held in memory goes with it. */
  park(childId: string): void {
    const child = this.children.get(childId)!;
    child.running = false;
    child.holds = false;
  }
}

let daemon: Daemon;
beforeEach(() => {
  daemon = new Daemon();
  daemon.install();
});
afterEach(() => {
  vi.restoreAllMocks();
  resetHostedFakes();
  rmSync(join(home, "config.json"), { force: true });
});

type Ext = Awaited<ReturnType<typeof startHostedExtension>>;

const record = (sessionId: string, childId: string): AgentChildRecord =>
  JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8"));
const delivered = (since = 0) => daemon.delivered.slice(since);

async function withExtension(sessionId: string, run: (ext: Ext) => Promise<void>): Promise<void> {
  const ext = await startHostedExtension({ sessionId, cwd: home });
  try {
    await run(ext);
  } finally {
    await ext.shutdown();
  }
}

/** A launched child that never replied: interrupted, then its process parked. */
async function parkedBeforeReply(ext: Ext, sessionId: string, task = "the-task"): Promise<string> {
  const childId = await ext.spawnChild(task);
  await ext.run({ action: "interrupt", child_id: childId });
  await until(() => record(sessionId, childId).status === "interrupted", "the interrupt");
  daemon.park(childId);
  return childId;
}

const RESUMES = [
  ["resume", (ext: Ext, childId: string, message: string) => ext.run({ action: "resume", child_id: childId, message })],
  ["agent_message", (ext: Ext, childId: string, message: string) =>
    ext.pi.tool("agent_message").execute("m", { action: "send", to: childId, message }, undefined, undefined, ext.ctx)],
] as const;

function expectTaskAndMessage(request: Request, task: string, message: string): void {
  expect(request.conversation).toBe("fresh");
  expect(request.text).toContain(task);
  expect(request.text.endsWith(`\n\n${message}`)).toBe(true);
}

describe("the first prompt of a launch", () => {
  it("is fresh", async () => {
    await withExtension("sess-launch", async (ext) => {
      await ext.spawnChild("the-task");
      expect(daemon.spawned).toMatchObject([{ conversation: "fresh", named: false }]);
      expect(delivered()).toMatchObject([{ conversation: "fresh" }]);
    });
  });

  it("is fresh and delivered when the child was parked before it went out", async () => {
    await withExtension("sess-launch-parked", async (ext) => {
      daemon.onWatch = (childId) => daemon.park(childId);
      await ext.spawnChild("the-task");
      expect(delivered()).toMatchObject([{ conversation: "fresh" }]);
      expect(delivered()[0]!.text).toContain("the-task");
    });
  });

  it("is fresh again when the daemon dropped the child before it went out", async () => {
    await withExtension("sess-launch-dropped", async (ext) => {
      daemon.onWatch = (childId) => daemon.children.delete(childId);
      await ext.run({ async: true, tasks: [{ prompt: "the-task", name: "worker" }] });
      await until(() => daemon.delivered.length === 1, "the prompt to the second process");
      expect(daemon.spawned.map((s) => s.conversation)).toEqual(["fresh", "fresh"]);
      expect(delivered()[0]!.text).toContain("the-task");
    });
  });
});

describe("a held child parked before its first reply", () => {
  it.each(RESUMES.flatMap(([via, send]) => [[via, "no file", send], [via, "an empty file", send]] as const))(
    "%s with %s hands it its task again as fresh",
    async (via, file, send) => {
      const sid = `sess-held-${via}-${file.length}`;
      await withExtension(sid, async (ext) => {
        const childId = await parkedBeforeReply(ext, sid);
        if (file === "an empty file") writeSessionFileEmpty(childId);
        const before = daemon.delivered.length;
        await send(ext, childId, "carry on");
        await until(() => daemon.delivered.length > before, "the resumed prompt");
        expect(delivered(before)).toHaveLength(1);
        expectTaskAndMessage(delivered(before)[0]!, "the-task", "carry on");
      });
    },
  );

  it("sends the whole of a task longer than the record keeps", async () => {
    await withExtension("sess-long", async (ext) => {
      const task = `start ${"x".repeat(3000)} finish`;
      const childId = await parkedBeforeReply(ext, "sess-long", task);
      expect(record("sess-long", childId).prompt_head!.length).toBeLessThan(task.length);
      await ext.run({ action: "resume", child_id: childId, message: "carry on" });
      await until(() => daemon.delivered.length === 2, "the resumed prompt");
      expectTaskAndMessage(delivered()[1]!, task, "carry on");
    });
  });

  it("refuses a plain steer and delivers nothing", async () => {
    await withExtension("sess-steer", async (ext) => {
      const childId = await ext.spawnChild("the-task");
      daemon.park(childId);
      await expect(ext.run({ action: "steer", child_id: childId, message: "hurry" })).rejects.toThrow(/nothing was delivered/);
      expect(daemon.asked.at(-1)).toMatchObject({ op: "prompt_steer", conversation: "required" });
      expect(delivered()).toHaveLength(1);
    });
  });

  const stallSoon = () =>
    writeFileSync(join(home, "config.json"), JSON.stringify({ subagent: { stallMs: 40, stallRetries: 1, stallRetryDelayMs: 5 } }));

  it("gets a stall retry as required: refused, and nothing is delivered", async () => {
    stallSoon();
    await withExtension("sess-stall-parked", async (ext) => {
      const childId = await ext.spawnChild("the-task");
      daemon.park(childId);
      await until(() => record("sess-stall-parked", childId).status === "failed", "the refused retry");
      expect(daemon.asked.at(-1)).toMatchObject({ conversation: "required" });
      expect(delivered()).toHaveLength(1);
      expect(record("sess-stall-parked", childId).error).toContain("nothing was delivered");
    });
  });

  it("gets the retry of a stalled first prompt while its process still has the task", async () => {
    stallSoon();
    await withExtension("sess-stall-live", async (ext) => {
      await ext.spawnChild("the-task");
      await until(() => daemon.delivered.length === 2, "the retry");
      expect(delivered()[1]).toMatchObject({ conversation: "required" });
      expect(delivered()[1]!.text).not.toContain("the-task");
    });
  });
});

function writeSessionFileEmpty(childId: string): void {
  mkdirSync(archive(), { recursive: true });
  writeFileSync(join(archive(), `2026-12-01T00-00-00-000Z_${childId}.jsonl`), "");
}

describe("a text that happens to hold the task", () => {
  it("is required when the user sends it to a running child", async () => {
    await withExtension("sess-quote-running", async (ext) => {
      const childId = await ext.spawnChild("the-task");
      await ext.run({ action: "steer", child_id: childId, message: "remember: the-task" });
      await RESUMES[1][1](ext, childId, "again: the-task");
      expect(delivered().slice(1).map((r) => r.conversation)).toEqual(["required", "required"]);
    });
  });

  it.each(RESUMES)("is required when %s sends it to a child that replied", async (via, send) => {
    const sid = `sess-quote-${via}`;
    await withExtension(sid, async (ext) => {
      const childId = await ext.spawnChild("the-task");
      daemon.children.get(childId)!.hadTurn = true;
      writeSessionFile(archive(), childId, home);
      ext.manager.finish(childId, { content: [{ type: "text", text: "done" }], stopReason: "stop" });
      await until(() => record(sid, childId).status === "completed", "the reply");
      await send(ext, childId, "once more: the-task");
      await until(() => daemon.delivered.length === 2, "the follow-up");
      expect(delivered()[1]).toMatchObject({ conversation: "required", text: "once more: the-task" });
    });
  });
});

/** A record a parent that went away left behind: the next one holds no handle. */
function recorded(sessionId: string, childId: string, extra: Partial<AgentChildRecord> = {}): void {
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name: "worker", agent: "worker",
    status: "interrupted", started_at: Date.now() - 2000, ended_at: Date.now() - 1000, prompt_head: "the-task", ...extra,
  });
}

describe("a session file that is gone by the time the daemon looks", () => {
  it.each(RESUMES)("%s of a recorded child is refused, and the next one plans again", async (via, send) => {
    const sid = `sess-gone-recorded-${via}`;
    const childId = `ch_0000e00${via.length % 10}`;
    recorded(sid, childId);
    writeSessionFile(archive(), childId, home);
    await withExtension(sid, async (ext) => {
      daemon.beforeSpawn = removeFiles;
      const first = await send(ext, childId, "carry on").then(textOf, (err: Error) => err.message);
      expect(first).toContain("nothing was delivered");
      expect(daemon.spawned).toEqual([{ childId, conversation: "required", named: true }]);
      expect(delivered()).toEqual([]);

      await send(ext, childId, "carry on");
      await until(() => daemon.delivered.length === 1, "the new plan's prompt");
      expect(daemon.spawned.at(-1)).toEqual({ childId, conversation: "fresh", named: false });
      expectTaskAndMessage(delivered()[0]!, "the-task", "carry on");
    });
  });

  it.each(RESUMES)("%s of a held parked child is refused, and the next one plans again", async (via, send) => {
    const sid = `sess-gone-held-${via}`;
    await withExtension(sid, async (ext) => {
      const childId = await parkedBeforeReply(ext, sid);
      writeSessionFile(archive(), childId, home);
      daemon.beforeInput = removeFiles;
      await send(ext, childId, "carry on");
      await until(() => record(sid, childId).status === "failed", "the refused turn");
      expect(record(sid, childId).error).toContain("nothing was delivered");
      expect(daemon.asked.at(-1)).toMatchObject({ conversation: "required", text: "carry on" });
      expect(delivered()).toHaveLength(1);

      await send(ext, childId, "carry on");
      await until(() => daemon.delivered.length === 2, "the new plan's prompt");
      expectTaskAndMessage(delivered()[1]!, "the-task", "carry on");
    });
  });
});

describe("a fresh plan the daemon refuses", () => {
  it("is planned again as a resume once the conversation shows", async () => {
    const sid = "sess-exists";
    await withExtension(sid, async (ext) => {
      const childId = await parkedBeforeReply(ext, sid);
      daemon.beforeInput = (id) => writeSessionFile(archive(), id, home);
      await ext.run({ action: "resume", child_id: childId, message: "carry on" });
      await until(() => record(sid, childId).status === "failed", "the refused turn");
      expect(record(sid, childId).error).toContain("already has a conversation");
      expect(delivered()).toHaveLength(1);

      await ext.run({ action: "resume", child_id: childId, message: "carry on" });
      await until(() => daemon.delivered.length === 2, "the resumed prompt");
      expect(delivered()[1]).toMatchObject({ conversation: "required", text: "carry on" });
    });
  });

  it("delivers no second task to a first turn that is still running", async () => {
    const sid = "sess-first-turn";
    await withExtension(sid, async (ext) => {
      const childId = await ext.spawnChild("the-task");
      await ext.run({ action: "interrupt", child_id: childId });
      await until(() => record(sid, childId).status === "interrupted", "the interrupt");
      // Not parked: the process still has the task.
      await ext.run({ action: "resume", child_id: childId, message: "carry on" });
      await until(() => record(sid, childId).status === "failed", "the refused turn");
      expect(delivered()).toHaveLength(1);
    });
  });
});

describe.skipIf(process.platform === "win32")("a recorded file that cannot be looked at", () => {
  const loop = (file: string) => symlinkSync(file, file);
  const directory = (file: string) => mkdirSync(file);

  it.each([["a link to itself", loop], ["a directory", directory]] as const)(
    "is no ground for a fresh start (%s)",
    async (kind, make) => {
      const sid = `sess-unreadable-${kind.length}`;
      const childId = `ch_0000f0${String(kind.length).padStart(2, "0")}`;
      mkdirSync(archive(), { recursive: true });
      const file = join(archive(), `2026-12-01T00-00-00-000Z_${childId}.jsonl`);
      make(file);
      recorded(sid, childId, { session_file: file });
      await withExtension(sid, async (ext) => {
        for (const [, send] of RESUMES) {
          const reply = await send(ext, childId, "carry on").then(textOf, (err: Error) => err.message);
          expect(reply).toContain("cannot be told from");
        }
        await settleAsync(10);
        expect(daemon.spawned).toEqual([]);
        expect(daemon.asked).toEqual([]);
        expect(record(sid, childId).conversation_gone).toBeUndefined();
      });
    },
  );

  it.each(RESUMES)("%s of a held parked child hands it no task", async (via, send) => {
    const sid = `sess-unreadable-held-${via}`;
    await withExtension(sid, async (ext) => {
      const childId = await parkedBeforeReply(ext, sid);
      mkdirSync(archive(), { recursive: true });
      loop(join(archive(), `2026-12-01T00-00-00-000Z_${childId}.jsonl`));
      const reply = await send(ext, childId, "carry on").then(textOf, (err: Error) => err.message);
      await settleAsync(10);
      expect(reply).toContain("cannot be told from");
      expect(daemon.asked).toHaveLength(1);
    });
  });
});

describe("on the wire", () => {
  it("a spawn and an input carry the conversation value", async () => {
    const actual = await vi.importActual<typeof import("../../src/manager-client")>("../../src/manager-client");
    const sent: Record<string, unknown>[] = [];
    const wire = {
      requireHostedProtocol: () => {},
      request: async (request: Record<string, unknown>) => (sent.push(request), {}),
    } as unknown as ManagerClient;
    await actual.ManagerClient.prototype.agentSpawn.call(wire as never, {
      childId: "ch_0000abcd", runId: "r", name: "n", argv: [], cwd: home, env: {}, conversation: "fresh",
    });
    await actual.ManagerClient.prototype.agentInput.call(wire as never, "ch_0000abcd", "prompt", "hi", "parent", "required");
    expect(sent).toMatchObject([
      { type: "agent_spawn", conversation: "fresh" },
      { type: "agent_input", conversation: "required" },
    ]);
  });
});
