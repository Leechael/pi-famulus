/**
 * Resolving a `child_id` or name over held and recorded children: an exact id
 * wins over a name, and the records directory is read through once.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { agentRecordsDir, writeAgentChildRecord } from "../../src/subagent/agent-records";
import { resetHostedFakes, startHostedExtension, textOf } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const listed = vi.hoisted(() => ({ dirs: [] as string[] }));
vi.mock("node:fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:fs")>();
  return {
    ...actual,
    readdirSync: ((...args: Parameters<typeof actual.readdirSync>) => {
      listed.dirs.push(String(args[0]));
      return actual.readdirSync(...args);
    }) as typeof actual.readdirSync,
  };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-scans-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

/** A finished child this process holds only on disk. */
function seed(sessionId: string, childId: string, name: string): void {
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name, agent: "worker",
    status: "completed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000, prompt_head: "work",
  });
}

describe("looking up a child", () => {
  it.each([
    ["id", "ch_0000aaaa"],
    ["name", "archivist"],
  ])("reads the records directory once for a recorded child asked by %s", async (by, value) => {
    const sessionId = `sess-scan-${by}`;
    seed(sessionId, "ch_0000aaaa", "archivist");
    const ext = await startHostedExtension({ sessionId, cwd: home });
    try {
      listed.dirs.length = 0;
      expect(textOf(await ext.run({ action: "status", child_id: value }))).toContain("ch_0000aaaa");
      expect(listed.dirs.filter((dir) => dir === agentRecordsDir(home, sessionId))).toHaveLength(1);
    } finally {
      await ext.shutdown();
    }
  });

  // An id of the registry's own shape is never looked up as a name, so only
  // another shape reaches the check for a recorded id.
  it("takes a recorded child's id over a held child named like it", async () => {
    const sessionId = "sess-scan-shadow";
    seed(sessionId, "ch_oldstyle", "archivist");
    const ext = await startHostedExtension({ sessionId, cwd: home });
    try {
      const namesake = await ext.spawnChild("work", "ch_oldstyle");
      const status = textOf(await ext.run({ action: "status", child_id: "ch_oldstyle" }));
      expect(status).toContain("run_ch_oldstyle");
      expect(status).not.toContain(namesake);
    } finally {
      await ext.shutdown();
    }
  });
});
