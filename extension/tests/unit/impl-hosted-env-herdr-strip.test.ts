/**
 * Hosted children must not inherit the pane's Herdr identity
 * (HERDR_ENV/HERDR_SOCKET_PATH/HERDR_PANE_ID): pane status is reported by the
 * root session's herdr-status reporter, and a child holding the pane's socket
 * path and id could write to the parent's pane.
 */
import { mkdtemp, mkdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import type { ManagerClient } from "../../src/manager-client";
import { createHostedSessionFn } from "../../src/subagent/hosted-session";
import { FakeHostedManager, resetHostedFakes } from "./hosted-fakes";

const tempDirs: string[] = [];
const savedEnv = new Map<string, string | undefined>();

function setEnv(key: string, value: string): void {
  if (!savedEnv.has(key)) savedEnv.set(key, process.env[key]);
  process.env[key] = value;
}

afterEach(async () => {
  for (const [key, value] of savedEnv) {
    if (value === undefined) delete process.env[key];
    else process.env[key] = value;
  }
  savedEnv.clear();
  resetHostedFakes();
  await Promise.all(tempDirs.splice(0).map((dir) => rm(dir, { recursive: true, force: true })));
});

describe("hosted child environment", () => {
  it("strips the herdr pane identity from the spawned child env", async () => {
    const home = await mkdtemp(join(tmpdir(), "pi-famulus-herdr-env-"));
    tempDirs.push(home);
    await mkdir(join(home, "w"), { recursive: true });
    setEnv("PI_FAMULUS_PI", JSON.stringify(["pi"]));
    setEnv("HERDR_ENV", "1");
    setEnv("HERDR_SOCKET_PATH", "/tmp/herdr.sock");
    setEnv("HERDR_PANE_ID", "wX:p1");
    const manager = new FakeHostedManager();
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
      childId: "ch_env",
      runId: "run_env",
      name: "worker",
      prompt: "unused",
      conversation: "fresh",
      timeoutMs: 10_000,
      depth: 1,
      agent: { name: "worker", description: "", systemPrompt: "", source: "user" },
    });
    session.dispose();
    const { env } = manager.spawns[0];
    expect(env.HERDR_ENV).toBeUndefined();
    expect(env.HERDR_SOCKET_PATH).toBeUndefined();
    expect(env.HERDR_PANE_ID).toBeUndefined();
    // The child's own famulus identity is still passed down.
    expect(env.PI_FAMULUS_CHILD_RUN).toBe("run_env");
  });
});
