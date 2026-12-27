/**
 * Parking a hosted child must not deafen its session: a prompt that races the
 * park still completes, and a later re-warm by the daemon (user attach, sibling
 * message) is still visible.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, describe, expect, it } from "vitest";
import type { ManagerClient } from "../../src/manager-client";
import { createHostedSessionFn } from "../../src/subagent/hosted-session";
import type { ChildSessionAdapter } from "../../src/subagent/types";
import { FakeHostedManager } from "./hosted-fakes";

const home = mkdtempSync(join(tmpdir(), "pi-famulus-park-"));
const previousPi = process.env.PI_FAMULUS_PI;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => {
  if (previousPi === undefined) delete process.env.PI_FAMULUS_PI;
  else process.env.PI_FAMULUS_PI = previousPi;
  rmSync(home, { recursive: true, force: true });
});

async function hostedSession(manager: FakeHostedManager) {
  const createSession = createHostedSessionFn({
    getModelRegistry: () => null,
    getParentModel: () => undefined,
    getParentThinkingLevel: () => "off",
    getCwd: () => home,
    getClient: () => manager as unknown as ManagerClient,
    getHome: () => home,
    extensionEntry: join(__dirname, "../../src/index.ts"),
  });
  const session = await createSession({
    childId: "ch_park",
    runId: "run_park",
    name: "worker",
    prompt: "unused",
    timeoutMs: 0,
    depth: 1,
    agent: { name: "worker", description: "", systemPrompt: "", source: "user" },
  });
  // park() and hosting() are hosted-only, not part of every adapter.
  return session as ChildSessionAdapter & {
    park(): Promise<void>;
    hosting(): { residency: string };
  };
}

describe("parking a hosted child", () => {
  it("completes a prompt issued while the park is still pending", async () => {
    const manager = new FakeHostedManager();
    let releasePark!: () => void;
    const parkGate = new Promise<void>((resolve) => (releasePark = resolve));
    manager.agentPark = () => parkGate;
    const session = await hostedSession(manager);

    const parking = session.park();
    let resolved = false;
    const prompting = session.prompt("resume").then(() => (resolved = true));
    releasePark();
    await parking;
    manager.finish("ch_park", { content: [{ type: "text", text: "done" }], stopReason: "stop" });
    await new Promise((resolve) => setImmediate(resolve));

    expect(resolved).toBe(true);
    await prompting;
    expect(session.getLastAssistantText()).toBe("done");
    session.dispose();
  });

  it("still reflects the daemon re-warming the child after a park", async () => {
    const manager = new FakeHostedManager();
    const session = await hostedSession(manager);

    await session.park();
    expect(session.hosting().residency).toBe("parked");
    manager.state("ch_park", "running", "warm");

    expect(session.hosting().residency).toBe("warm");
    expect(session.isStreaming()).toBe(true);
    session.dispose();
  });
});
