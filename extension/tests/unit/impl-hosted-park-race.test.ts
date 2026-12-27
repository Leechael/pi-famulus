/**
 * A park still in flight must not overwrite what the daemon reports after it:
 * a child a prompt has re-warmed meanwhile is warm.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import type { ManagerClient } from "../../src/manager-client";
import { createHostedSessionFn } from "../../src/subagent/hosted-session";
import { FakeHostedManager, resetHostedFakes } from "./hosted-fakes";

const CHILD = "ch_park0001";
const home = mkdtempSync(join(tmpdir(), "pi-famulus-park-"));
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

async function parking() {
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
    childId: CHILD, runId: "run_park", name: "worker", prompt: "work", timeoutMs: 0, depth: 1,
    agent: { name: "worker", description: "park", systemPrompt: "s", source: "builtin" },
  });
  let parked!: () => void;
  vi.spyOn(manager, "agentPark").mockReturnValue(new Promise<void>((resolve) => { parked = resolve; }));
  const hosted = session as unknown as { park(): Promise<void>; hosting(): { residency: string } };
  const done = hosted.park();
  const residency = () => hosted.hosting().residency;
  return { manager, residency, finish: async () => { parked(); await done; } };
}

describe("park()", () => {
  it("leaves a child re-warmed while it was parking warm", async () => {
    const park = await parking();
    park.manager.state(CHILD, "running", "warm");
    await park.finish();
    expect(park.residency()).toBe("warm");
  });

  it("records the park when the daemon reported nothing newer", async () => {
    const park = await parking();
    await park.finish();
    expect(park.residency()).toBe("parked");
  });
});
