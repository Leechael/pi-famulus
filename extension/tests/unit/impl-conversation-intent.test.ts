/**
 * What every `agent_spawn` and `agent_input` assumes of a child's conversation
 * (scale design §9.3, §10, property S9). The fake daemon refuses a request that
 * assumes wrongly, so a child is never left holding a follow-up without its task.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { ManagerClient } from "../../src/manager-client";
import { createHostedSessionFn } from "../../src/subagent/hosted-session";
import { InProcessRunner } from "../../src/subagent/runner";
import {
  archiveDir,
  FakeHostedManager,
  hostedFakeState,
  resetHostedFakes,
  settleAsync,
  startHostedExtension,
  textOf,
  until,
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
