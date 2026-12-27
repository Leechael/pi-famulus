/** A child that never had a conversation is resumed with its task, or not at all. */
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath, headOf, writeAgentChildRecord } from "../../src/subagent/agent-records";
import { hostedFakeState, resetHostedFakes, startHostedExtension, textOf, until, writeSessionFile } from "./hosted-fakes";
import "../../src/index";

/** Ids the registry draws first, as hex; then random ones. */
const drawn = vi.hoisted(() => ({ ids: [] as string[] }));

vi.mock("node:crypto", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:crypto")>();
  const randomBytes = (size: number) => {
    const next = size === 4 ? drawn.ids.shift() : undefined;
    return next === undefined ? actual.randomBytes(size) : Buffer.from(next, "hex");
  };
  return { ...actual, randomBytes };
});

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-unstarted-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

type Extension = Awaited<ReturnType<typeof startHostedExtension>>;

async function withExtension(sessionId: string, body: (ext: Extension) => Promise<void>): Promise<void> {
  const ext = await startHostedExtension({ sessionId, cwd: home });
  try {
    await body(ext);
  } finally {
    await ext.shutdown();
  }
}

const refuseNextSpawn = (ext: Extension) =>
  vi.spyOn(ext.manager, "agentSpawn").mockImplementationOnce(async () => {
    throw new Error("file is open in pi, close it first");
  });

/** The first prompt each spawned child got, in order. */
const prompts = (ext: Extension) => ext.manager.inputs.filter((input) => input.op === "prompt").map((input) => input.text);

async function resumed(ext: Extension, child_id: string, expected: string): Promise<void> {
  await ext.run({ action: "resume", child_id, message: "again" });
  await until(() => prompts(ext).some((text) => text.endsWith("again")), "the resumed prompt");
  const sent = prompts(ext).filter((text) => text.endsWith("again"));
  expect(sent).toHaveLength(1);
  if (expected === "again") expect(sent[0]).toBe(expected);
  else expectTaskThenMessage(sent[0]!, expected);
}

/** The launch composition (agent instructions, rule, task), then the message. */
function expectTaskThenMessage(sent: string, taskAndMessage: string): void {
  expect(sent.startsWith("You are a worker agent.")).toBe(true);
  expect(sent.endsWith(`\n\n---\n\n${taskAndMessage}`)).toBe(true);
}

async function launchRefused(ext: Extension, task: string): Promise<void> {
  refuseNextSpawn(ext);
  await ext.run({ async: true, tasks: [{ prompt: task, name: "solo" }] });
  await until(() => ext.pi.sent.length > 0, "the failure wake");
}

describe("resuming a child that never started", () => {
  it("starts a refused launch on its whole task, then the message", async () => {
    await withExtension("sess-refused", async (ext) => {
      const task = `long ${"x".repeat(3000)} end`;
      await launchRefused(ext, task);
      await resumed(ext, "solo", `${task}\n\nagain`);
    });
  });

  it("starts a skipped chain step on its task", async () => {
    await withExtension("sess-skipped", async (ext) => {
      refuseNextSpawn(ext);
      await ext.run({ async: true, chain: [{ prompt: "first task" }, { prompt: "second task", label: "two" }] });
      await until(() => ext.pi.sent.length > 0, "the failure wake");
      await resumed(ext, "two", "second task\n\nagain");
    });
  });

  it("refuses a skipped step whose task needed an earlier result", async () => {
    await withExtension("sess-skipped-ref", async (ext) => {
      refuseNextSpawn(ext);
      await ext.run({ async: true, chain: [{ prompt: "first task" }, { prompt: "use {previous}", label: "two" }] });
      await until(() => ext.pi.sent.length > 0, "the failure wake");
      const spawn = vi.spyOn(ext.manager, "agentSpawn");
      spawn.mockClear();
      await expect(ext.run({ action: "resume", child_id: "two", message: "again" })).rejects.toThrow(/never started.*no longer available/);
      expect(spawn).not.toHaveBeenCalled();
    });
  });

  it("starts a child cancelled by fail_fast on its task", async () => {
    await withExtension("sess-cancelled", async (ext) => {
      refuseNextSpawn(ext);
      const tasks = [1, 2, 3, 4, 5, 6].map((n) => ({ prompt: `task ${n}`, name: `t${n}` }));
      await ext.run({ async: true, fail_fast: true, tasks });
      await until(() => prompts(ext).length === 4, "the launched siblings");
      for (const input of ext.manager.inputs.filter((i) => i.op === "prompt")) {
        ext.manager.finish(input.childId, { content: [{ type: "text", text: "ok" }], stopReason: "stop" });
      }
      // The sixth is cancelled when its ramp delay ends.
      await until(() => ext.pi.sent.some((entry) => String(entry.message.content).includes("cancelled (fail_fast)")), "the cancellation", 4000);
      expect(prompts(ext)).not.toContain("task 6");
      await resumed(ext, "t6", "task 6\n\nagain");
    });
  });

  it("does the same for agent_message", async () => {
    await withExtension("sess-message", async (ext) => {
      const childId = await ext.spawnChild("work");
      await ext.run({ action: "interrupt", child_id: childId });
      // pi creates the session file with the first answer; this child gave none.
      const dir = join(home, "agents", "sessions");
      for (const name of readdirSync(dir).filter((file) => file.endsWith(`_${childId}.jsonl`))) rmSync(join(dir, name));
      await ext.pi.tool("agent_message").execute("call", { action: "send", to: childId, message: "again" }, undefined, undefined, ext.ctx);
      await until(() => prompts(ext).some((text) => text.endsWith("again")), "the message");
      expectTaskThenMessage(prompts(ext).find((text) => text.endsWith("again"))!, "work\n\nagain");
    });
  });

  function seed(sessionId: string, childId: string, extra: Record<string, unknown>): void {
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name: "old", agent: "worker",
      status: "failed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000, ...extra,
    });
  }

  it.each([
    ["truncated", "ch_0000c001", { prompt_head: headOf("y".repeat(3000)) }],
    ["missing", "ch_0000c002", {}],
  ])("refuses a recorded child whose task is %s, with no spawn", async (kind, childId, extra) => {
    seed(`sess-${kind}`, childId, extra);
    await withExtension(`sess-${kind}`, async (ext) => {
      const spawn = vi.spyOn(ext.manager, "agentSpawn");
      for (const action of ["resume", "resume", "steer"]) {
        await expect(ext.run({ action, child_id: childId, message: "again" })).rejects.toThrow(/never started.*no longer available.*new subagent/);
      }
      expect(spawn).not.toHaveBeenCalled();
    });
  });

  it("starts a recorded child on a task the record holds whole", async () => {
    seed("sess-whole", "ch_0000c003", { prompt_head: "work" });
    await withExtension("sess-whole", async (ext) => {
      await resumed(ext, "ch_0000c003", "work\n\nagain");
    });
  });

  /** A session file of this name that holds no conversation of the child's. */
  const UNUSABLE = [
    ["a zero-byte file", ""],
    ["another directory's file", `${JSON.stringify({ type: "session", cwd: "/elsewhere" })}\n`],
  ] as const;

  function archive(childId: string, content: string): void {
    const dir = join(home, "agents", "sessions");
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, `2026-01-01_${childId}.jsonl`), content);
  }

  it.each(UNUSABLE.map(([what, content], n) => [what, `ch_0000d00${n}`, content]))(
    "starts a child that has only %s on its task",
    async (_what, childId, content) => {
      seed(`sess-${childId}`, childId, { prompt_head: "work" });
      archive(childId, content);
      await withExtension(`sess-${childId}`, async (ext) => {
        await resumed(ext, childId, "work\n\nagain");
      });
    },
  );

  it("refuses a child with a truncated task and only a zero-byte file, with no spawn", async () => {
    const childId = "ch_0000d010";
    seed("sess-empty-cut", childId, { prompt_head: headOf("y".repeat(3000)) });
    archive(childId, "");
    await withExtension("sess-empty-cut", async (ext) => {
      const spawn = vi.spyOn(ext.manager, "agentSpawn");
      await expect(ext.run({ action: "resume", child_id: childId, message: "again" })).rejects.toThrow(/never started.*no longer available/);
      expect(spawn).not.toHaveBeenCalled();
    });
  });

  it("sends the message only when the daemon knows where the conversation is", async () => {
    const childId = "ch_0000d011";
    seed("sess-daemon-file", childId, { prompt_head: "work" });
    const file = writeSessionFile(join(home, "elsewhere"), childId, "/elsewhere");
    await withExtension("sess-daemon-file", async (ext) => {
      hostedFakeState().lookups.set(childId, { session_file: file });
      await resumed(ext, childId, "again");
    });
  });

  it("never issues a new child an id whose session file exists, even an empty one", async () => {
    archive("ch_deadbeef", "");
    await withExtension("sess-taken", async (ext) => {
      // The first draw names the run, the second the child.
      drawn.ids.push("deadbeef", "deadbeef");
      expect(await ext.spawnChild("work")).not.toBe("ch_deadbeef");
      expect(drawn.ids).toEqual([]);
    });
  });

  it("sends a child with a conversation the message only", async () => {
    seed("sess-talked", "ch_0000c004", { status: "completed", prompt_head: "work" });
    writeSessionFile(join(home, "agents", "sessions"), "ch_0000c004", home);
    await withExtension("sess-talked", async (ext) => {
      await resumed(ext, "ch_0000c004", "again");
    });
  });
});

describe("agent_message send to a child with no live session", () => {
  const send = async (ext: Extension, to: string) =>
    textOf(await ext.pi.tool("agent_message").execute("call", { action: "send", to, message: "again" }, undefined, undefined, ext.ctx));

  function record(sessionId: string, childId: string, extra: Record<string, unknown>): void {
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name: "old", agent: "worker",
      status: "failed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000, ...extra,
    });
  }

  /** The one child spawned by the send, and what it was first asked. */
  async function restartedWith(ext: Extension, spawn: { mock: { calls: unknown[] } }): Promise<string> {
    await until(() => prompts(ext).some((text) => text.endsWith("again")), "the message");
    expect(spawn.mock.calls).toHaveLength(1);
    const sent = prompts(ext).filter((text) => text.endsWith("again"));
    expect(sent).toHaveLength(1);
    return sent[0]!;
  }

  it("retries a refused first launch on its task, then the message", async () => {
    await withExtension("sess-send-refused", async (ext) => {
      await launchRefused(ext, "do this job");
      const spawn = vi.spyOn(ext.manager, "agentSpawn");
      spawn.mockClear();
      expect(await send(ext, "solo")).toContain("started a new turn");
      expectTaskThenMessage(await restartedWith(ext, spawn), "do this job\n\nagain");
    });
  });

  it("starts a skipped chain step, which never had a session, on its task", async () => {
    await withExtension("sess-send-skipped", async (ext) => {
      refuseNextSpawn(ext);
      await ext.run({ async: true, chain: [{ prompt: "first task" }, { prompt: "second task", label: "two" }] });
      await until(() => ext.pi.sent.length > 0, "the failure wake");
      const spawn = vi.spyOn(ext.manager, "agentSpawn");
      spawn.mockClear();
      expect(await send(ext, "two")).toContain("started a new turn");
      expectTaskThenMessage(await restartedWith(ext, spawn), "second task\n\nagain");
    });
  });

  it("refuses a never-started child whose task is unavailable, with no spawn", async () => {
    record("sess-send-cut", "ch_0000e001", { prompt_head: headOf("y".repeat(3000)) });
    await withExtension("sess-send-cut", async (ext) => {
      const spawn = vi.spyOn(ext.manager, "agentSpawn");
      expect(await send(ext, "ch_0000e001")).toMatch(/never started.*no longer available.*new subagent/);
      expect(spawn).not.toHaveBeenCalled();
    });
  });

  it("refuses a child whose conversation is recorded as gone, with no spawn", async () => {
    record("sess-send-gone", "ch_0000e002", { prompt_head: "work", had_turn: true, conversation_gone: true });
    await withExtension("sess-send-gone", async (ext) => {
      const spawn = vi.spyOn(ext.manager, "agentSpawn");
      expect(await send(ext, "ch_0000e002")).toMatch(/conversation is gone/);
      expect(spawn).not.toHaveBeenCalled();
    });
  });

  it.each([["id", "ch_0000e003", "ch_0000e003"], ["name", "ch_0000e004", "old"]])(
    "sends a recorded child with a conversation the message only, by %s",
    async (_by, childId, to) => {
      record(`sess-send-${childId}`, childId, { status: "completed", prompt_head: "work" });
      writeSessionFile(join(home, "agents", "sessions"), childId, home);
      await withExtension(`sess-send-${childId}`, async (ext) => {
        const spawn = vi.spyOn(ext.manager, "agentSpawn");
        expect(await send(ext, to)).toContain("started a new turn");
        expect(await restartedWith(ext, spawn)).toBe("again");
      });
    },
  );
});

describe("a call that is going to be rejected", () => {
  it.each([["resume", "ch_0000f001"], ["steer", "ch_0000f002"]])(
    "%s without a message starts nothing and leaves the record alone",
    async (action, childId) => {
      const sessionId = `sess-reject-${action}`;
      writeAgentChildRecord(home, {
        v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name: "old", agent: "worker",
        status: "failed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000, prompt_head: "work",
      });
      const file = agentRecordPath(home, sessionId, childId);
      const before = readFileSync(file, "utf8");
      await withExtension(sessionId, async (ext) => {
        const spawn = vi.spyOn(ext.manager, "agentSpawn");
        await expect(ext.run({ action, child_id: childId })).rejects.toThrow(`message is required for ${action}`);
        expect(spawn).not.toHaveBeenCalled();
        expect(readFileSync(file, "utf8")).toBe(before);
      });
    },
  );
});
