/**
 * A disposed session must stop the daemon pushing that child's events here.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import type { ManagerClient } from "../../src/manager-client";
import { createHostedSessionFn } from "../../src/subagent/hosted-session";
import { FakeHostedManager, hostedFakeState, resetHostedFakes, settleAsync } from "./hosted-fakes";

const CHILD = "ch_unwatch1";
const home = mkdtempSync(join(tmpdir(), "pi-famulus-unwatch-"));
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

async function hosted() {
  const manager = new FakeHostedManager();
  const session = await createHostedSessionFn({
    getModelRegistry: () => null,
    getParentModel: () => undefined,
    getParentThinkingLevel: () => "off",
    getCwd: () => home,
    getAgentDir: () => join(home, "agent"),
    getClient: () => manager as unknown as ManagerClient,
    getHome: () => home,
    extensionEntry: "/ext/index.ts",
  })({
    childId: CHILD, runId: "run_unwatch", name: "worker", prompt: "work", timeoutMs: 0, depth: 1,
    agent: { name: "worker", description: "unwatch", systemPrompt: "s", source: "builtin" },
  });
  const unwatch = vi.spyOn(manager, "agentUnwatch");
  return { manager, session, unwatch };
}

describe("disposing a hosted session", () => {
  it("unwatches the child, once", async () => {
    const { session, unwatch } = await hosted();
    await session.dispose();
    await session.dispose();
    expect(unwatch.mock.calls).toEqual([[CHILD]]);
  });

  it("does not throw when the daemon refuses", async () => {
    const { session, unwatch } = await hosted();
    unwatch.mockRejectedValue(new Error("unknown child"));
    expect(() => session.dispose()).not.toThrow();
    await settleAsync();
  });

  it("sends nothing while disconnected", async () => {
    const { session, unwatch } = await hosted();
    hostedFakeState().available = false;
    await session.dispose();
    expect(unwatch).not.toHaveBeenCalled();
  });
});
