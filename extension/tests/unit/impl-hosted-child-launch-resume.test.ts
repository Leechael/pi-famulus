/**
 * Child ids must not collide with anything still on disk, and a child whose
 * conversation is gone is reported, not silently started over.
 */
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { ManagerError } from "../../src/manager-client";
import { sandboxAgentDir } from "../setup/sandbox-agent-dir";
import { agentRecordPath, writeAgentChildRecord } from "../../src/subagent/agent-records";
import { FakeHostedManager, hostedFakeState, resetHostedFakes, startHostedExtension, textOf, until } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const forcedIds: string[] = [];
vi.mock("node:crypto", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:crypto")>();
  return {
    ...actual,
    randomBytes: (size: number) => (size === 4 && forcedIds.length > 0 ? Buffer.from(forcedIds.shift()!, "hex") : actual.randomBytes(size)),
  };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-resume-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

function seed(sessionId: string, childId: string): void {
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name: childId, agent: "worker",
    status: "completed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000, prompt_head: "work",
  });
}

describe("child ids", () => {
  it("skips ids held by the archive, the legacy directory or a record of this session", async () => {
    const sid = "sess-ids";
    const cwd = mkdtempSync(join(home, "work-"));
    const put = (dir: string, id: string) => {
      mkdirSync(dir, { recursive: true });
      writeFileSync(join(dir, `2026-12-01T10-00-00-000Z_ch_${id}.jsonl`), "{}\n");
    };
    put(join(home, "agents", "sessions"), "aaaaaaaa");
    const { realpathSync } = await import("node:fs");
    put(join(sandboxAgentDir(), "sessions", `--${realpathSync(cwd).replace(/^[/\\]/, "").replace(/[/\\:]/g, "-")}--`), "bbbbbbbb");
    seed(sid, "ch_cccccccc");
    const ext = await startHostedExtension({ sessionId: sid, cwd });
    try {
      forcedIds.push("00000001", "aaaaaaaa", "bbbbbbbb", "cccccccc", "dddddddd");
      expect(await ext.spawnChild("work")).toBe("ch_dddddddd");
    } finally {
      forcedIds.length = 0;
      await ext.shutdown();
    }
  });
});

describe("resuming a child whose conversation is gone", () => {
  it("fails with the reason, spawns nothing and stops offering it", async () => {
    const sid = "sess-gone";
    seed(sid, "ch_0000f001");
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      await expect(ext.run({ action: "resume", child_id: "ch_0000f001", message: "more" })).rejects.toThrow(/conversation is gone/);
      expect(ext.manager.spawns).toEqual([]);
      const status = textOf(await ext.run({ action: "status", child_id: "ch_0000f001" }));
      expect(status).toContain("not resumable");
      expect(JSON.parse(readFileSync(agentRecordPath(home, sid, "ch_0000f001"), "utf8")).conversation_gone).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("records the session file a live child reports, and resumes that one", async () => {
    const sid = "sess-file";
    const first = await startHostedExtension({ sessionId: sid, cwd: home });
    const childId = await first.spawnChild("work");
    const file = first.manager.spawns[0] && join(home, "agents", "sessions", `reported_${childId}.jsonl`);
    writeFileSync(file, "{}\n");
    first.manager.emit({ event: "agent_state", child_id: childId, residency: "warm", activity: "running", driver: "parent", session_file: file });
    first.manager.finish(childId, { content: [{ type: "text", text: "FIRST" }], stopReason: "stop" });
    const record = () => JSON.parse(readFileSync(agentRecordPath(home, sid, childId), "utf8"));
    await until(() => record().status === "completed", "the first result");
    expect(record().session_file).toBe(file);
    await first.shutdown();
    resetHostedFakes();

    const second = await startHostedExtension({ sessionId: sid, cwd: home, reason: "resume" });
    try {
      await second.run({ action: "resume", child_id: childId, message: "more" });
      await until(() => second.manager.spawns.length === 1, "the re-spawn");
      expect(second.manager.spawns[0].argv).toContain(file);
      expect(second.manager.spawns[0].argv).not.toContain("--session-id");
      expect(existsSync(file)).toBe(true);
    } finally {
      await second.shutdown();
    }
  });
});

type Extension = Awaited<ReturnType<typeof startHostedExtension>>;

const recordOf = (sessionId: string, childId: string) => JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8"));

/** pi creates the file lazily: drop the one the fake wrote at launch. */
function dropSessionFiles(childId: string): void {
  const dir = join(home, "agents", "sessions");
  for (const name of readdirSync(dir).filter((file) => file.endsWith(`_${childId}.jsonl`))) rmSync(join(dir, name));
}

/** The daemon no longer knows the child: the next input re-creates it. */
function evictOnce(ext: Extension): void {
  const send = ext.manager.agentInput.bind(ext.manager);
  vi.spyOn(ext.manager, "agentInput").mockImplementationOnce(async () => {
    throw new ManagerError("E_NOT_FOUND", "unknown child");
  }).mockImplementation(send);
}

async function complete(ext: Extension, sessionId: string, childId: string): Promise<void> {
  ext.manager.finish(childId, { content: [{ type: "text", text: "FIRST" }], stopReason: "stop" });
  await until(() => recordOf(sessionId, childId).status === "completed", "the first result");
}

async function interrupt(ext: Extension, sessionId: string, childId: string): Promise<void> {
  await ext.run({ action: "interrupt", child_id: childId });
  await until(() => recordOf(sessionId, childId).status === "interrupted", "the interrupt");
}

async function restart(ext: Extension, sessionId: string): Promise<Extension> {
  await ext.shutdown();
  resetHostedFakes();
  return startHostedExtension({ sessionId, cwd: home, reason: "resume" });
}

/** The one spawn is a launch under the child's own id, and its turn completes. */
async function expectRelaunch(ext: Extension, sessionId: string, childId: string): Promise<void> {
  // It never answered, so the task goes with the message.
  await until(() => ext.manager.inputs.some((input) => input.op === "prompt" && input.text.endsWith("work\n\nmore")), "the resumed prompt");
  expect(ext.manager.spawns.map((spawn) => spawn.childId)).toEqual([childId]);
  const argv = ext.manager.spawns[0].argv;
  expect(argv[argv.indexOf("--session-id") + 1]).toBe(childId);
  expect(argv[argv.indexOf("--session-dir") + 1]).toBe(join(home, "agents", "sessions"));
  expect(argv).not.toContain("--session");
  ext.manager.finish(childId, { content: [{ type: "text", text: "SECOND" }], stopReason: "stop" });
  await until(() => recordOf(sessionId, childId).status === "completed", "the resumed result");
  expect(recordOf(sessionId, childId).result_tail).toBe("SECOND");
  expect(recordOf(sessionId, childId).conversation_gone).toBeUndefined();
  expect(textOf(await ext.run({ action: "status", child_id: childId }))).not.toContain("not resumable");
}

describe("re-creating a child that never completed a turn", () => {
  it("launches it again under its own id after the daemon dropped it", async () => {
    const sid = "sess-early-evicted";
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild("work");
      await interrupt(ext, sid, childId);
      dropSessionFiles(childId);
      ext.manager.spawns.length = 0;
      evictOnce(ext);
      await ext.run({ action: "resume", child_id: childId, message: "more" });
      await expectRelaunch(ext, sid, childId);
    } finally {
      await ext.shutdown();
    }
  });

  it("launches it again after an extension restart, however often it was tried", async () => {
    const sid = "sess-early-restart";
    let ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild("work");
      await interrupt(ext, sid, childId);
      // A second turn that also ends before any reply.
      await ext.run({ action: "resume", child_id: childId, message: "again" });
      await until(() => recordOf(sid, childId).status === "running", "the second turn");
      await interrupt(ext, sid, childId);
      dropSessionFiles(childId);
      ext = await restart(ext, sid);
      await ext.run({ action: "resume", child_id: childId, message: "more" });
      await expectRelaunch(ext, sid, childId);
    } finally {
      await ext.shutdown();
    }
  });
});

describe("re-creating a child that completed a turn and lost its file", () => {
  it("fails the turn without spawning after the daemon dropped it", async () => {
    const sid = "sess-done-evicted";
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild("work");
      await complete(ext, sid, childId);
      dropSessionFiles(childId);
      ext.manager.spawns.length = 0;
      evictOnce(ext);
      await ext.run({ action: "resume", child_id: childId, message: "more" });
      await until(() => recordOf(sid, childId).status === "failed", "the refused turn");
      expect(recordOf(sid, childId).error).toMatch(/conversation is gone/);
      expect(recordOf(sid, childId).conversation_gone).toBe(true);
      expect(ext.manager.spawns).toEqual([]);
    } finally {
      await ext.shutdown();
    }
  });

  it("fails after a restart, even when the latest turn was interrupted", async () => {
    const sid = "sess-done-restart";
    let ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild("work");
      await complete(ext, sid, childId);
      await ext.run({ action: "resume", child_id: childId, message: "again" });
      await until(() => recordOf(sid, childId).status === "running", "the second turn");
      await interrupt(ext, sid, childId);
      dropSessionFiles(childId);
      ext = await restart(ext, sid);
      await expect(ext.run({ action: "resume", child_id: childId, message: "more" })).rejects.toThrow(/conversation is gone/);
      expect(ext.manager.spawns).toEqual([]);
      expect(recordOf(sid, childId).conversation_gone).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("treats an older record of a later turn as having had a conversation", async () => {
    const sid = "sess-old-record";
    mkdirSync(join(home, "sessions", sid, "agents"), { recursive: true });
    writeFileSync(agentRecordPath(home, sid, "ch_0000f002"), JSON.stringify({
      v: 1, kind: "agent", child_id: "ch_0000f002", run_id: "run_old", session_id: sid, name: "old", agent: "worker",
      status: "interrupted", turn: 2, started_at: Date.now() - 2000, prompt_head: "work",
    }));
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      await expect(ext.run({ action: "resume", child_id: "ch_0000f002", message: "more" })).rejects.toThrow(/conversation is gone/);
      expect(ext.manager.spawns).toEqual([]);
    } finally {
      await ext.shutdown();
    }
  });
});

/** The child answers with a tool call; its turn never settles. */
async function callTool(ext: Extension, childId: string): Promise<void> {
  ext.manager.rpc(childId, { type: "agent_start" });
  ext.manager.rpc(childId, {
    type: "message_end",
    message: { role: "assistant", content: [{ type: "toolCall", name: "bash", arguments: { command: "ls" } }] },
  });
}

/** A resume of `childId` is refused as conversation-gone and starts nothing. */
async function expectGone(ext: Extension, sessionId: string, childId: string): Promise<void> {
  await expect(ext.run({ action: "resume", child_id: childId, message: "more" })).rejects.toThrow(/conversation is gone/);
  expect(ext.manager.spawns).toEqual([]);
  expect(recordOf(sessionId, childId).conversation_gone).toBe(true);
}

describe("a child that answered before its first turn ended", () => {
  it("is not started blank after the daemon dropped it", async () => {
    const sid = "sess-answered-evicted";
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild("work");
      await callTool(ext, childId);
      await interrupt(ext, sid, childId);
      dropSessionFiles(childId);
      ext.manager.spawns.length = 0;
      evictOnce(ext);
      await ext.run({ action: "resume", child_id: childId, message: "more" });
      await until(() => recordOf(sid, childId).status === "failed", "the refused turn");
      expect(recordOf(sid, childId).error).toMatch(/conversation is gone/);
      expect(ext.manager.spawns).toEqual([]);
    } finally {
      await ext.shutdown();
    }
  });

  it("is not started blank after a restart", async () => {
    const sid = "sess-answered-restart";
    let ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild("work");
      await callTool(ext, childId);
      await interrupt(ext, sid, childId);
      dropSessionFiles(childId);
      ext = await restart(ext, sid);
      await expectGone(ext, sid, childId);
    } finally {
      await ext.shutdown();
    }
  });

  it("is known to have answered from the daemon's last text, unobserved here", async () => {
    const sid = "sess-answered-away";
    const childId = "ch_0000f003";
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: childId, run_id: "run_away", session_id: sid, name: "away", agent: "worker",
      status: "running", started_at: Date.now() - 2000, prompt_head: "work",
    });
    hostedFakeState().lookups.set(childId, { residency: "parked", activity: "idle", last_settle: "aborted", last_text: "partial" });
    const ext = await startHostedExtension({ sessionId: sid, cwd: home, reason: "resume" });
    try {
      await until(() => recordOf(sid, childId).status !== "running", "the adoption");
      hostedFakeState().lookups.clear();
      await expectGone(ext, sid, childId);
    } finally {
      await ext.shutdown();
    }
  });

  it("launches again when the only reply carried no output", async () => {
    const sid = "sess-empty-reply";
    let ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild("work");
      ext.manager.rpc(childId, { type: "agent_start" });
      ext.manager.rpc(childId, { type: "message_end", message: { role: "assistant", content: [], stopReason: "aborted" } });
      await interrupt(ext, sid, childId);
      dropSessionFiles(childId);
      ext = await restart(ext, sid);
      await ext.run({ action: "resume", child_id: childId, message: "more" });
      await expectRelaunch(ext, sid, childId);
    } finally {
      await ext.shutdown();
    }
  });
});

describe("a session file with nothing in it", () => {
  const emptySessionFiles = (childId: string) => {
    const dir = join(home, "agents", "sessions");
    for (const name of readdirSync(dir).filter((file) => file.endsWith(`_${childId}.jsonl`))) writeFileSync(join(dir, name), "");
  };

  it("is not the conversation of a child that completed a turn", async () => {
    const sid = "sess-empty-file";
    let ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild("work");
      // The record names the file, so it is looked up by name.
      const file = join(home, "agents", "sessions", `reported_${childId}.jsonl`);
      writeFileSync(file, "{}\n");
      ext.manager.emit({ event: "agent_state", child_id: childId, residency: "warm", activity: "running", driver: "parent", session_file: file });
      await complete(ext, sid, childId);
      emptySessionFiles(childId);
      ext = await restart(ext, sid);
      await expectGone(ext, sid, childId);
    } finally {
      await ext.shutdown();
    }
  });

  it("is not a directory where that file was", async () => {
    const sid = "sess-directory-file";
    let ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild("work");
      const file = join(home, "agents", "sessions", `reported_${childId}.jsonl`);
      writeFileSync(file, "{}\n");
      ext.manager.emit({ event: "agent_state", child_id: childId, residency: "warm", activity: "running", driver: "parent", session_file: file });
      await complete(ext, sid, childId);
      dropSessionFiles(childId);
      mkdirSync(join(file, "entry"), { recursive: true });
      ext = await restart(ext, sid);
      // Not opened as the session, and not proof that there is none either.
      await expect(ext.run({ action: "resume", child_id: childId, message: "more" })).rejects.toThrow(/cannot be told from .*it is not a file/);
      expect(ext.manager.spawns).toEqual([]);
      expect(recordOf(sid, childId).conversation_gone).toBeUndefined();
    } finally {
      await ext.shutdown();
    }
  });
});

/** A record a parent that went away left running. */
function seedRunning(sessionId: string, childId: string): void {
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name: childId, agent: "worker",
    status: "running", started_at: Date.now() - 2000, prompt_head: "work",
  });
}

describe("a turn the daemon saw while the parent was away", () => {
  it("is not resumed blank after the daemon and the file are gone", async () => {
    const sid = "sess-had-turn-away";
    const childId = "ch_0000f004";
    seedRunning(sid, childId);
    // The only reply was a tool call, so there is no last text to go by.
    hostedFakeState().lookups.set(childId, { residency: "parked", activity: "idle", last_settle: "aborted", had_turn: true });
    const ext = await startHostedExtension({ sessionId: sid, cwd: home, reason: "resume" });
    try {
      await until(() => recordOf(sid, childId).status !== "running", "the adoption");
      expect(recordOf(sid, childId).had_turn).toBe(true);
      hostedFakeState().lookups.clear();
      await expectGone(ext, sid, childId);
    } finally {
      await ext.shutdown();
    }
  });

  it("is kept from a child adopted while still running", async () => {
    const sid = "sess-had-turn-live";
    const childId = "ch_0000f005";
    seedRunning(sid, childId);
    hostedFakeState().lookups.set(childId, { residency: "warm", activity: "running", had_turn: true });
    let ext = await startHostedExtension({ sessionId: sid, cwd: home, reason: "resume" });
    try {
      await until(() => recordOf(sid, childId).had_turn === true, "the persisted turn");
      await interrupt(ext, sid, childId);
      hostedFakeState().lookups.clear();
      ext = await restart(ext, sid);
      await expectGone(ext, sid, childId);
    } finally {
      await ext.shutdown();
    }
  });

  it("is not launched again by the adoption when the daemon drops the child in between", async () => {
    const sid = "sess-adopt-dropped";
    const childId = "ch_0000f009";
    seedRunning(sid, childId);
    // Running for the adoption's lookup, unknown to every later one.
    const lookup = vi.spyOn(FakeHostedManager.prototype, "hostedLookup")
      .mockResolvedValueOnce({ residency: "warm", activity: "running", had_turn: false })
      .mockResolvedValue(null);
    const ext = await startHostedExtension({ sessionId: sid, cwd: home, reason: "resume" });
    try {
      await until(() => ext.manager.spawns.length > 0 || recordOf(sid, childId).status === "interrupted", "the recovery");
      // Ids only: a whole spawn call would print the environment on failure.
      expect(ext.manager.spawns.map((spawn) => spawn.childId)).toEqual([]);
      await ext.run({ action: "resume", child_id: childId, message: "more" });
      await expectRelaunch(ext, sid, childId);
    } finally {
      lookup.mockRestore();
      await ext.shutdown();
    }
  });

  it("is kept when the daemon restarts under a parent holding the child", async () => {
    const sid = "sess-had-turn-reconnect";
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild("work");
      hostedFakeState().lookups.set(childId, { residency: "parked", activity: "idle", had_turn: true });
      ext.manager.fireReconnect();
      await until(() => recordOf(sid, childId).had_turn === true, "the persisted turn");
    } finally {
      await ext.shutdown();
    }
  });

  it("is learned from the lookup a resume makes, which then spawns nothing", async () => {
    const sid = "sess-had-turn-resume";
    const childId = "ch_0000f006";
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sid, name: "quiet", agent: "worker",
      status: "interrupted", started_at: Date.now() - 2000, ended_at: Date.now() - 1000, prompt_head: "work",
    });
    hostedFakeState().lookups.set(childId, { residency: "parked", activity: "idle", had_turn: true });
    const ext = await startHostedExtension({ sessionId: sid, cwd: home, reason: "resume" });
    try {
      await expectGone(ext, sid, childId);
      expect(recordOf(sid, childId).had_turn).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it.each([
    ["reports no turn", { had_turn: false }],
    ["is too old to report turns", {}],
  ])("leaves a child to be launched again when the daemon %s", async (label, reported) => {
    const sid = `sess-no-turn-${label.replace(/\W+/g, "-")}`;
    const childId = "had_turn" in reported ? "ch_0000f007" : "ch_0000f008";
    seedRunning(sid, childId);
    hostedFakeState().lookups.set(childId, { residency: "parked", activity: "idle", last_settle: "aborted", ...reported });
    const ext = await startHostedExtension({ sessionId: sid, cwd: home, reason: "resume" });
    try {
      await until(() => recordOf(sid, childId).status !== "running", "the adoption");
      expect(recordOf(sid, childId).had_turn).toBeUndefined();
      hostedFakeState().lookups.clear();
      await ext.run({ action: "resume", child_id: childId, message: "more" });
      await expectRelaunch(ext, sid, childId);
    } finally {
      await ext.shutdown();
    }
  });
});

/** The daemon does not know the child until something spawns it again. */
function evictUntilSpawned(ext: Extension): void {
  const send = ext.manager.agentInput.bind(ext.manager);
  vi.spyOn(ext.manager, "agentInput").mockImplementation(async (...args) => {
    if (ext.manager.spawns.length === 0) throw new ManagerError("E_NOT_FOUND", "unknown child");
    return send(...args);
  });
}

describe("re-creating a running child the daemon dropped, for a message alone", () => {
  const SENDS = [
    ["steer", async (ext: Extension, childId: string) => {
      await ext.run({ action: "steer", child_id: childId, message: "nudge" });
    }],
    ["follow-up", async (ext: Extension, childId: string) => {
      const reply = textOf(await ext.pi.tool("agent_message").execute(
        "call", { action: "send", to: childId, message: "nudge", delivery: "queue" }, undefined, undefined, ext.ctx,
      ));
      if (!reply.includes("delivered") && !reply.includes("queued")) throw new Error(reply);
    }],
  ] as const;

  it.each(SENDS)("does not start a blank child for a %s, and leaves it resumable", async (kind, send) => {
    const sid = `sess-blank-${kind}`;
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild("work");
      dropSessionFiles(childId);
      ext.manager.spawns.length = 0;
      ext.manager.inputs.length = 0;
      evictUntilSpawned(ext);
      await expect(send(ext, childId)).rejects.toThrow(/no longer running and has no conversation.*resume/);
      expect(ext.manager.spawns).toEqual([]);
      expect(ext.manager.inputs).toEqual([]);
      // The turn is over, so the resume the error asks for is accepted.
      await until(() => recordOf(sid, childId).status === "failed", "the dead turn");
      expect(textOf(await ext.run({ action: "status", child_id: childId }))).not.toContain("not resumable");
      await ext.run({ action: "resume", child_id: childId, message: "more" });
      await expectRelaunch(ext, sid, childId);
    } finally {
      await ext.shutdown();
    }
  });

  it.each(SENDS)("re-creates the child on its session file for a %s", async (kind, send) => {
    const sid = `sess-kept-${kind}`;
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild("work");
      ext.manager.spawns.length = 0;
      ext.manager.inputs.length = 0;
      evictOnce(ext);
      await send(ext, childId);
      expect(ext.manager.spawns).toHaveLength(1);
      expect(ext.manager.spawns[0]!.argv).toContain("--session");
      expect(ext.manager.spawns[0]!.argv).not.toContain("--session-id");
      expect(ext.manager.inputs.map((input) => input.text)).toEqual(["nudge"]);
    } finally {
      await ext.shutdown();
    }
  });

  it.each(SENDS)("reports the conversation as gone for a %s to a child that had a turn", async (kind, send) => {
    const sid = `sess-lost-${kind}`;
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild("work");
      await callTool(ext, childId);
      dropSessionFiles(childId);
      ext.manager.spawns.length = 0;
      ext.manager.inputs.length = 0;
      evictOnce(ext);
      await expect(send(ext, childId)).rejects.toThrow(/conversation is gone/);
      expect(ext.manager.spawns).toEqual([]);
      expect(ext.manager.inputs).toEqual([]);
    } finally {
      await ext.shutdown();
    }
  });
});
