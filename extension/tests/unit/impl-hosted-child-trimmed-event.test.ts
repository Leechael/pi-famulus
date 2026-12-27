/**
 * The daemon trims an oversized child event. A trimmed `tool_execution_end`
 * must still close its tool call, or the stall watchdog stays paused for good.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it } from "vitest";
import { ManualClock } from "../../src/clock";
import type { ManagerClient } from "../../src/manager-client";
import { createHostedSessionFn } from "../../src/subagent/hosted-session";
import { InProcessRunner } from "../../src/subagent/runner";
import { FakeHostedManager, resetHostedFakes, settleAsync } from "./hosted-fakes";

const STALL_MS = 1_000;
const CHILD = "ch_trim0001";
const home = mkdtempSync(join(tmpdir(), "pi-famulus-trimmed-"));
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

async function runningChild() {
  const manager = new FakeHostedManager();
  const clock = new ManualClock();
  const runner = new InProcessRunner({
    clock,
    stallMs: STALL_MS,
    createSession: createHostedSessionFn({
      getModelRegistry: () => null,
      getParentModel: () => undefined,
      getParentThinkingLevel: () => "off",
      getCwd: () => home,
      getAgentDir: () => join(home, "agent"),
      getClient: () => manager as unknown as ManagerClient,
      getHome: () => home,
      extensionEntry: "/ext/index.ts",
    }),
  });
  const handle = await runner.start({
    childId: CHILD, runId: "run_trim", name: "worker", prompt: "work", timeoutMs: 0, depth: 1,
    agent: { name: "worker", description: "trim", systemPrompt: "s", source: "builtin" },
  });
  await settleAsync();
  manager.rpc(CHILD, { type: "agent_start" });
  const start = (toolCallId: string) => manager.rpc(CHILD, { type: "tool_execution_start", toolCallId, toolName: "bash", args: {} });
  const end = (toolCallId: string) => manager.rpc(CHILD, { type: "tool_execution_end", toolCallId, toolName: "bash" });
  /** Silence past the watchdog; a stall aborts the child. */
  const stalls = async () => {
    clock.advanceBy(STALL_MS + 1);
    await settleAsync();
    return manager.inputs.some((input) => input.op === "abort");
  };
  return { manager, handle, start, end, stalls };
}

/** What a daemon that has not been upgraded sends instead of the event. */
const oldShape = (original: string) => ({ type: "truncated", original_type: original, original_bytes: 5_000_000 });

describe("a trimmed tool event", () => {
  it("closes its call when it keeps the type and identifiers", async () => {
    const child = await runningChild();
    child.start("call_1");
    child.manager.rpc(CHILD, { type: "tool_execution_end", toolCallId: "call_1", truncated: true });
    expect(await child.stalls()).toBe(true);
  });

  it("closes one call when an old daemon drops the identifiers", async () => {
    const child = await runningChild();
    child.start("call_1");
    child.manager.rpc(CHILD, oldShape("tool_execution_end"));
    expect(await child.stalls()).toBe(true);
  });

  it("leaves the other parallel call open, and its own end still closes it", async () => {
    const child = await runningChild();
    child.start("call_1");
    child.start("call_2");
    child.manager.rpc(CHILD, oldShape("tool_execution_end"));
    expect(await child.stalls()).toBe(false);
    // The trimmed end was call_1's: call_2 ends by id.
    child.end("call_2");
    expect(await child.stalls()).toBe(true);
  });

  it("does not take another trimmed event for a tool end", async () => {
    const child = await runningChild();
    child.start("call_1");
    child.manager.rpc(CHILD, oldShape("message_end"));
    expect(await child.stalls()).toBe(false);
  });
});
