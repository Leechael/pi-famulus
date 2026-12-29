/** `resume` and `steer` reach a child of this session only, by name or by id. */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { writeAgentChildRecord } from "../../src/subagent/agent-records";
import {
  FakeHostedManager, resetHostedFakes, settleAsync, startHostedExtension, until, writeSessionFile,
} from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-resume-scope-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
process.env.PI_CODING_AGENT_DIR = join(home, "pi-agent");
afterAll(() => rmSync(home, { recursive: true, force: true }));

/** Every child the daemon was asked anything about. */
let lookedUp: string[] = [];
beforeEach(() => {
  vi.spyOn(FakeHostedManager.prototype, "hostedLookup").mockImplementation(async (query) => {
    // The session also looks itself up when it starts.
    if (query.sessionId?.startsWith("ch_")) lookedUp.push(query.sessionId);
    return null;
  });
});
afterEach(() => {
  vi.restoreAllMocks();
  resetHostedFakes();
  lookedUp = [];
});

/** `age` in ms; old records would be trimmed, so these are recent. */
function seed(sessionId: string, childId: string, name: string, age: number): void {
  const startedAt = Date.now() - age;
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name, agent: "worker",
    status: "completed", started_at: startedAt, ended_at: startedAt + 1, had_conversation: true,
  });
  writeSessionFile(childId);
}

type Ext = Awaited<ReturnType<typeof startHostedExtension>>;

async function start(sessionId: string): Promise<Ext> {
  const ext = await startHostedExtension({ sessionId, cwd: home, reason: "resume" });
  await settleAsync(30);
  return ext;
}

const asked = (ext: Ext): string[] => [
  ...ext.manager.spawns.map((spawn) => spawn.childId),
  ...ext.manager.inputs.map((input) => input.childId),
  ...ext.manager.watches,
  ...lookedUp,
];

/** An older child in session A and a newer one of the same name in session B. */
function twoSessions(tag: string, name: string): { a: string; idA: string; idB: string } {
  const a = `sess-a-${tag}`;
  const idA = `ch_a_${tag}`;
  const idB = `ch_b_${tag}`;
  seed(a, idA, name, 2_000);
  seed(`sess-b-${tag}`, idB, name, 1_000);
  return { a, idA, idB };
}

describe("a child of another session", () => {
  it.each(["resume", "steer"])("%s by name takes this session's child, not a newer namesake", async (action) => {
    const name = `worker-${action}`;
    const { a, idA, idB } = twoSessions(action, name);
    const ext = await start(a);
    try {
      await ext.run({ action, child_id: name, message: "again" });
      await until(() => ext.manager.inputs.length > 0, "the input");
      expect(ext.manager.inputs.map((input) => input.childId)).toEqual([idA]);
      expect(asked(ext)).not.toContain(idB);
    } finally {
      await ext.shutdown();
    }
  });

  it.each(["resume", "steer"])("%s by name is refused when only another session has it", async (action) => {
    seed(`sess-b-only-${action}`, `ch_only_${action}`, `lonely-${action}`, 1_000);
    const ext = await start(`sess-a-only-${action}`);
    try {
      await expect(ext.run({ action, child_id: `lonely-${action}`, message: "again" })).rejects.toThrow("unknown child");
      expect(asked(ext)).toEqual([]);
    } finally {
      await ext.shutdown();
    }
  });

  it.each(["resume", "steer"])("%s by the other child's exact id does not find it", async (action) => {
    const { a, idB } = twoSessions(`id-${action}`, `worker-id-${action}`);
    const ext = await start(a);
    try {
      await expect(ext.run({ action, child_id: idB, message: "again" })).rejects.toThrow("unknown child");
      expect(asked(ext)).toEqual([]);
    } finally {
      await ext.shutdown();
    }
  });

  it("this session's own child is still recovered by id", async () => {
    const { a, idA } = twoSessions("own", "worker-own");
    const ext = await start(a);
    try {
      await ext.run({ action: "resume", child_id: idA, message: "again" });
      await until(() => ext.manager.inputs.length > 0, "the input");
      expect(ext.manager.inputs.map((input) => input.childId)).toEqual([idA]);
    } finally {
      await ext.shutdown();
    }
  });
});
