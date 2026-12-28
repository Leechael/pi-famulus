/**
 * What every `agent_spawn` and `agent_input` assumes of a child's conversation
 * (scale design §9.3, §10, property S9). The fake daemon refuses a request that
 * assumes wrongly, so a child is never left holding a follow-up without its task.
 */
import { chmodSync, mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { ManagerClient } from "../../src/manager-client";
import { writeAgentChildRecord, type AgentChildRecord } from "../../src/subagent/agent-records";
import { createHostedSessionFn } from "../../src/subagent/hosted-session";
import { InProcessRunner } from "../../src/subagent/runner";
import {
  archiveDir,
  FakeHostedManager,
  hostedFakeState,
  resetHostedFakes,
  sessionFileOf,
  settleAsync,
  startHostedExtension,
  textOf,
  until,
  writeSessionFile,
} from "./hosted-fakes";
// Load the extension at collection time, outside the first test's timeout (see startHostedExtension).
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

type Ext = Awaited<ReturnType<typeof startHostedExtension>>;
let open: Ext | undefined;
let sessions = 0;
afterEach(async () => {
  await open?.shutdown();
  open = undefined;
  resetHostedFakes();
  rmSync(archiveDir(), { recursive: true, force: true });
});

async function start(sessionId = `sess-intent-${++sessions}`): Promise<Ext> {
  open = await startHostedExtension({ sessionId, cwd: home });
  return open;
}

/** A child known only from its disk record, as after a parent restart. */
function recorded(childId: string, fields: Partial<AgentChildRecord> = {}): string {
  const sessionId = `sess-intent-${++sessions}`;
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId,
    name: childId, agent: "worker", status: "failed", started_at: Date.now() - 60_000,
    ...fields,
  });
  return sessionId;
}

const prompts = (ext: Ext) => ext.manager.inputs.filter((input) => input.op.startsWith("prompt"));
const sent = (ext: Ext) =>
  prompts(ext).map(({ op, text, conversation }) => ({ op, text, conversation }));

async function settled(ext: Ext, childId: string): Promise<string> {
  let text = "";
  for (let i = 0; i < 200; i++) {
    text = textOf(await ext.run({ action: "status", child_id: childId }));
    if (!/: (running|pending)/.test(text)) return textOf(await ext.run({ action: "get", child_id: childId }));
    await settleAsync(1);
  }
  throw new Error(`still running: ${text}`);
}

/** Launch a child, let it answer, and leave its process parked. */
async function answeredAndParked(ext: Ext, task = "review the parser"): Promise<string> {
  const childId = await ext.spawnChild(task);
  ext.manager.finish(childId, { content: [{ type: "text", text: "done" }], stopReason: "stop" });
  await settled(ext, childId);
  ext.manager.park(childId);
  return childId;
}

/** Launch a child that fails before it ever has a conversation, then park it. */
async function neverAnsweredAndParked(ext: Ext, task = "review the parser"): Promise<string> {
  hostedFakeState().silent = true;
  const childId = await ext.spawnChild(task);
  ext.manager.state(childId, "failed");
  await settled(ext, childId);
  ext.manager.park(childId);
  hostedFakeState().silent = false;
  return childId;
}

const agentMessage = async (ext: Ext, to: string, message: string, delivery?: "steer" | "queue") =>
  textOf(await ext.pi.tool("agent_message").execute("call", { action: "send", to, message, ...(delivery ? { delivery } : {}) }, undefined, undefined, ext.ctx));

describe("the conversation a request assumes", () => {
  it("launches fresh with the task, then steers, follows up and aborts as required", async () => {
    const ext = await start();
    const childId = await ext.spawnChild("review the parser");

    expect(ext.manager.spawns[0]).toMatchObject({ childId, conversation: "fresh", sessionFile: undefined });
    expect(ext.manager.spawns[0]!.argv).not.toContain("--session");
    expect(prompts(ext)[0]).toMatchObject({ op: "prompt", conversation: "fresh" });
    expect(prompts(ext)[0]!.text).toContain("review the parser");

    await agentMessage(ext, childId, "look at errors too");
    await agentMessage(ext, childId, "then tests", "queue");
    await ext.run({ action: "steer", child_id: childId, message: "be brief" });
    await ext.run({ action: "interrupt", child_id: childId });

    expect(ext.manager.inputs.slice(1).map(({ op, conversation }) => [op, conversation])).toEqual([
      ["prompt_steer", "required"],
      ["prompt_follow", "required"],
      ["prompt_steer", "required"],
      ["abort", "required"],
    ]);
  });

  it("retries a stalled turn as required", async () => {
    const manager = new FakeHostedManager();
    const runner = new InProcessRunner({
      createSession: createHostedSessionFn({
        getModelRegistry: () => null,
        getModelRuntime: () => undefined,
        getParentModel: () => undefined,
        getParentThinkingLevel: () => "off",
        getCwd: () => home,
        getClient: () => manager as unknown as ManagerClient,
        getHome: () => home,
        extensionEntry: join(__dirname, "../../src/index.ts"),
      }),
      stallMs: 20,
      stallRetryDelayMs: 0,
    });
    const handle = await runner.start({
      childId: "ch_stall", runId: "run_stall", name: "worker", prompt: "the task", conversation: "fresh",
      agent: { name: "worker", description: "", systemPrompt: "", source: "builtin" }, timeoutMs: 60_000, depth: 1,
    });
    await until(() => manager.inputs.filter((input) => input.op === "prompt").length === 2, "the stall retry");

    const retried = manager.inputs.filter((input) => input.op === "prompt");
    expect(retried.map((input) => input.conversation)).toEqual(["fresh", "required"]);
    expect(retried[1]!.text).toContain("stalled");
    await handle.dispose();
  });

  it("sends a follow-up that repeats the task as required", async () => {
    const ext = await start();
    const childId = await answeredAndParked(ext, "review the parser");

    await ext.run({ action: "resume", child_id: childId, message: "review the parser" });
    await until(() => prompts(ext).length === 2, "the resumed prompt");

    expect(sent(ext)[1]).toEqual({ op: "prompt", text: "review the parser", conversation: "required" });
  });
});

describe("resuming a child that has a conversation", () => {
  it("names the session file in the request and in pi's arguments, with the message alone", async () => {
    const file = writeSessionFile("ch_0000aaaa");
    const ext = await start(recorded("ch_0000aaaa", { status: "completed", prompt_head: "the task" }));

    await ext.run({ action: "resume", child_id: "ch_0000aaaa", message: "again" });
    await until(() => prompts(ext).length === 1, "the resumed prompt");

    expect(ext.manager.spawns).toHaveLength(1);
    expect(ext.manager.spawns[0]).toMatchObject({ conversation: "required", sessionFile: file });
    const argv = ext.manager.spawns[0]!.argv;
    expect(argv[argv.indexOf("--session") + 1]).toBe(file);
    expect(argv).not.toContain("--session-id");
    expect(sent(ext)).toEqual([{ op: "prompt", text: "again", conversation: "required" }]);
  });

  it("starts a held child again, on its file, when the daemon no longer knows it", async () => {
    const ext = await start();
    const childId = await answeredAndParked(ext);
    ext.manager.forget(childId);

    await ext.run({ action: "resume", child_id: childId, message: "again" });
    await until(() => prompts(ext).length === 2, "the resumed prompt");

    expect(ext.manager.spawns[1]).toMatchObject({ conversation: "required", sessionFile: sessionFileOf(childId) });
    expect(sent(ext)[1]).toEqual({ op: "prompt", text: "again", conversation: "required" });
  });
});

describe("resuming a child that never had a conversation", () => {
  for (const via of ["resume", "agent_message"] as const) {
    it(`sends the task again with the message, as fresh (${via}, held and parked)`, async () => {
      const ext = await start();
      const task = `review the parser ${"x".repeat(3000)} end-of-task`;
      const childId = await neverAnsweredAndParked(ext, task);

      if (via === "resume") await ext.run({ action: "resume", child_id: childId, message: "again" });
      else await agentMessage(ext, childId, "again");
      await until(() => prompts(ext).length === 2, "the resumed prompt");

      expect(sent(ext)[1]).toMatchObject({ op: "prompt", conversation: "fresh" });
      expect(prompts(ext)[1]!.text.endsWith(`\n\n${task}\n\nagain`)).toBe(true);
    });

    it(`takes the task from the record and names no session file (${via}, only on disk)`, async () => {
      const ext = await start(recorded("ch_0000bbbb", { prompt_head: "the task" }));

      if (via === "resume") await ext.run({ action: "resume", child_id: "ch_0000bbbb", message: "again" });
      else await agentMessage(ext, "ch_0000bbbb", "again");
      await until(() => prompts(ext).length === 1, "the resumed prompt");

      expect(ext.manager.spawns[0]).toMatchObject({ conversation: "fresh", sessionFile: undefined });
      expect(ext.manager.spawns[0]!.argv).not.toContain("--session");
      expect(sent(ext)).toMatchObject([{ op: "prompt", conversation: "fresh" }]);
      expect(prompts(ext)[0]!.text.endsWith("\n\nthe task\n\nagain")).toBe(true);
    });
  }

  for (const [what, head] of [["was never recorded", undefined], ["was cut short", `${"x".repeat(2000)}…`]] as const) {
    it(`refuses, starting nothing, when the task ${what}`, async () => {
      const ext = await start(recorded("ch_0000cccc", head ? { prompt_head: head } : {}));

      await expect(ext.run({ action: "resume", child_id: "ch_0000cccc", message: "again" }))
        .rejects.toThrow("its task is no longer available");
      expect(await agentMessage(ext, "ch_0000cccc", "again")).toContain("its task is no longer available");

      expect(ext.manager.spawns).toEqual([]);
      expect(ext.manager.inputs).toEqual([]);
    });
  }
});

describe("a refusal by the daemon", () => {
  it("reports E_NO_SESSION for a file removed after the check, and plans again next time", async () => {
    const ext = await start();
    const childId = await answeredAndParked(ext);
    const input = ext.manager.agentInput.bind(ext.manager);
    const sending = vi.spyOn(ext.manager, "agentInput").mockImplementationOnce((...args) => {
      rmSync(sessionFileOf(childId)!);
      return input(...args);
    });

    await ext.run({ action: "resume", child_id: childId, message: "again" });
    const result = await settled(ext, childId);

    expect(result).toContain("nothing was delivered");
    expect(result).toContain("E_NO_SESSION");
    expect(sending).toHaveBeenCalledTimes(1);
    expect(prompts(ext)).toHaveLength(1);
    await expect(ext.run({ action: "resume", child_id: childId, message: "again" }))
      .rejects.toThrow("conversation is gone");
  });

  it("reports E_NO_SESSION from starting a child, delivering nothing", async () => {
    const file = writeSessionFile("ch_0000dddd");
    const ext = await start(recorded("ch_0000dddd", { status: "completed" }));
    const spawn = ext.manager.agentSpawn.bind(ext.manager);
    vi.spyOn(ext.manager, "agentSpawn").mockImplementationOnce((request) => {
      rmSync(file);
      return spawn(request);
    });

    await expect(ext.run({ action: "resume", child_id: "ch_0000dddd", message: "again" }))
      .rejects.toThrow(/nothing was delivered.*E_NO_SESSION/);
    expect(ext.manager.inputs).toEqual([]);
  });

  it("reports E_SESSION_EXISTS for a fresh plan, and resumes next time", async () => {
    const ext = await start();
    const childId = await neverAnsweredAndParked(ext);
    const input = ext.manager.agentInput.bind(ext.manager);
    vi.spyOn(ext.manager, "agentInput").mockImplementationOnce((...args) => {
      writeSessionFile(childId);
      return input(...args);
    });

    await ext.run({ action: "resume", child_id: childId, message: "again" });
    expect(await settled(ext, childId)).toContain("E_SESSION_EXISTS");
    expect(prompts(ext)).toHaveLength(1);

    await ext.run({ action: "resume", child_id: childId, message: "once more" });
    await until(() => prompts(ext).length === 2, "the resumed prompt");
    expect(sent(ext)[1]).toEqual({ op: "prompt", text: "once more", conversation: "required" });
  });
});

describe("a session file that proves nothing", () => {
  const refusedAsUnknown = async (ext: Ext, childId: string) => {
    await expect(ext.run({ action: "resume", child_id: childId, message: "again" }))
      .rejects.toThrow("cannot tell whether it has a conversation");
    expect(await agentMessage(ext, childId, "again")).toContain("cannot tell whether it has a conversation");
    expect(ext.manager.spawns).toEqual([]);
    expect(ext.manager.inputs).toEqual([]);
  };

  it("does not take a directory at the file's place for no conversation", async () => {
    mkdirSync(join(archiveDir(), "2026_ch_0000eeee.jsonl"), { recursive: true });
    await refusedAsUnknown(await start(recorded("ch_0000eeee", { prompt_head: "the task" })), "ch_0000eeee");
  });

  it.skipIf(process.platform === "win32" || process.getuid?.() === 0)(
    "does not take an unreadable place for no conversation",
    async () => {
      mkdirSync(archiveDir(), { recursive: true });
      const ext = await start(recorded("ch_0000ffff", { prompt_head: "the task" }));
      chmodSync(archiveDir(), 0);
      try {
        await refusedAsUnknown(ext, "ch_0000ffff");
      } finally {
        chmodSync(archiveDir(), 0o700);
      }
    },
  );
});

describe("a child whose conversation is gone", () => {
  const refused = async (ext: Ext, childId: string) => {
    const before = { spawns: ext.manager.spawns.length, inputs: ext.manager.inputs.length };
    for (const action of ["resume", "steer"]) {
      await expect(ext.run({ action, child_id: childId, message: "again" })).rejects.toThrow("conversation is gone");
    }
    expect(await agentMessage(ext, childId, "again")).toContain("conversation is gone");
    expect({ spawns: ext.manager.spawns.length, inputs: ext.manager.inputs.length }).toEqual(before);
  };

  it("is refused while still held", async () => {
    const ext = await start();
    const childId = await answeredAndParked(ext);
    rmSync(sessionFileOf(childId)!);
    await refused(ext, childId);
  });

  it("is refused when only recorded on disk", async () => {
    const ext = await start(recorded("ch_0000abcd", { status: "completed", prompt_head: "the task" }));
    await refused(ext, "ch_0000abcd");
  });
});

describe("what a record remembers of a conversation", () => {
  it("still calls it gone after a later turn that answered nothing", async () => {
    const sessionId = recorded("ch_0000beef", { status: "completed", prompt_head: "the task" });
    recorded("ch_0000beef", { session_id: sessionId, status: "failed", turn: 2, tokens_output: 0 });
    const ext = await start(sessionId);

    await expect(ext.run({ action: "resume", child_id: "ch_0000beef", message: "again" }))
      .rejects.toThrow("conversation is gone");
    expect(ext.manager.spawns).toEqual([]);
  });
});
