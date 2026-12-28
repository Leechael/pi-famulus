/**
 * `steer` and `resume` by run id choose their child once. Reviving a child that
 * only the records hold leaves it `interrupted`, so a second choice by "the one
 * running child" would find none and lose the message.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { writeAgentChildRecord, type AgentChildRecord } from "../../src/subagent/agent-records";
import {
  resetHostedFakes,
  settleAsync,
  startHostedExtension,
  textOf,
  writeSessionFile,
} from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-steer-run-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

const RUN = "run_0000beef";
const DONE = "ch_00000001";
const BUSY = "ch_00000002";
const OTHER = "ch_00000003";

/** A session holding these children on disk only, written once it has started. */
async function withRecorded(
  sessionId: string,
  children: Array<[string, AgentChildRecord["status"]]>,
  run: (ext: Awaited<ReturnType<typeof startHostedExtension>>) => Promise<void>,
): Promise<void> {
  const ext = await startHostedExtension({ sessionId, cwd: home });
  try {
    await settleAsync();
    for (const [index, [childId, status]] of children.entries()) {
      writeAgentChildRecord(home, {
        v: 1, kind: "agent", child_id: childId, run_id: RUN, session_id: sessionId, name: `n-${childId}`, agent: "worker",
        status, started_at: Date.now() - 10_000 + index, prompt_head: "work",
        ...(status === "running" ? {} : { ended_at: Date.now() - 1000 }),
      });
      writeSessionFile(join(home, "agents", "sessions"), childId, home);
    }
    await run(ext);
  } finally {
    await ext.shutdown();
  }
}

const sent = (ext: { manager: { inputs: Array<{ childId: string; text: string }> } }) =>
  ext.manager.inputs.map(({ childId, text }) => ({ childId, text }));

describe("a run id that names one child by its state", () => {
  it("steers the running child that only the records hold", async () => {
    await withRecorded("sess-steer-one", [[DONE, "completed"], [BUSY, "running"]], async (ext) => {
      const reply = textOf(await ext.run({ action: "steer", run_id: RUN, message: "go on" }));
      expect(reply).toContain(BUSY);
      await settleAsync(10);
      expect(sent(ext)).toEqual([{ childId: BUSY, text: "go on" }]);
    });
  });

  it.each(["steer", "resume"])("%s reaches a run's only child, recorded as running", async (action) => {
    await withRecorded(`sess-only-${action}`, [[BUSY, "running"]], async (ext) => {
      const reply = textOf(await ext.run({ action, run_id: RUN, message: "go on" }));
      expect(reply).toContain(BUSY);
      await settleAsync(10);
      expect(sent(ext)).toEqual([{ childId: BUSY, text: "go on" }]);
    });
  });

  it("resume reaches a recorded running child named in a run of several", async () => {
    await withRecorded("sess-resume-named", [[DONE, "completed"], [BUSY, "running"]], async (ext) => {
      expect(textOf(await ext.run({ action: "resume", run_id: RUN, child_id: BUSY, message: "go on" }))).toContain(BUSY);
      await settleAsync(10);
      expect(sent(ext)).toEqual([{ childId: BUSY, text: "go on" }]);
    });
  });

  it("resume without a child id refuses a run of several and adopts nothing", async () => {
    await withRecorded("sess-resume-many", [[DONE, "completed"], [BUSY, "running"]], async (ext) => {
      await expect(ext.run({ action: "resume", run_id: RUN, message: "go on" })).rejects.toThrow(/requires child_id/);
      await settleAsync(10);
      expect(sent(ext)).toEqual([]);
      expect(ext.manager.spawns).toEqual([]);
    });
  });

  it("steer refuses two recorded running children and adopts neither", async () => {
    await withRecorded("sess-steer-two", [[DONE, "completed"], [BUSY, "running"], [OTHER, "running"]], async (ext) => {
      await expect(ext.run({ action: "steer", run_id: RUN, message: "go on" })).rejects.toThrow(/has 2 running subagents/);
      await settleAsync(10);
      expect(sent(ext)).toEqual([]);
      expect(ext.manager.spawns).toEqual([]);
    });
  });
});
