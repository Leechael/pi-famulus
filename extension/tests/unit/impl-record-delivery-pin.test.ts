/**
 * Leaving the registry is what releases a run's records to trimming, so a run
 * may only be evicted once its result was delivered or its wake handed over.
 */
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { NotifyCenter } from "../../src/notify";
import { agentRecordPath } from "../../src/subagent/agent-records";
import { resetHostedFakes, settleAsync, startHostedExtension, textOf, until } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-pin-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
writeFileSync(join(home, "config.json"), JSON.stringify({ finishedAgentRetention: "0s", subagent: { stallMs: 24 * 3_600_000 } }));
afterAll(() => rmSync(home, { recursive: true, force: true }));
beforeEach(() => vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] }));
afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  resetHostedFakes();
});

describe("a run whose wake has not been sent", () => {
  it("is not evicted by 70 later runs, and is once the wake is sent", async () => {
    const sid = "sess-pin";
    const notify = NotifyCenter.prototype.notify;
    let blocked: string | undefined;
    vi.spyOn(NotifyCenter.prototype, "notify").mockImplementation(function (this: NotifyCenter, message, opts) {
      if (blocked && JSON.stringify(message.details).includes(blocked)) throw new Error("cannot send yet");
      return notify.call(this, message, opts);
    });
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    /** Finish and park: the registry never evicts a warm child's run. */
    const finish = (childId: string, text: string) => {
      ext.manager.finish(childId, { content: [{ type: "text", text }], stopReason: "stop" });
      ext.manager.state(childId, "idle", "parked");
    };
    const finishRun = async (): Promise<{ runId: string; childId: string }> => {
      const childId = await ext.spawnChild();
      finish(childId, "ok");
      const record = () => JSON.parse(readFileSync(agentRecordPath(home, sid, childId), "utf8"));
      await until(() => existsSync(agentRecordPath(home, sid, childId)) && record().status === "completed", "the child to finish");
      await settleAsync();
      return { runId: record().run_id, childId };
    };
    const held = async (runId: string) => textOf(await ext.run({ action: "list" })).includes(runId);
    try {
      await settleAsync();
      // Just short of the next trim, so it lands before the wake's first retry.
      await vi.advanceTimersByTimeAsync(5 * 60_000 - 500);
      const childId = await ext.spawnChild();
      blocked = childId;
      finish(childId, "EARLY");
      await settleAsync();
      const runId = JSON.parse(readFileSync(agentRecordPath(home, sid, childId), "utf8")).run_id as string;
      for (let i = 0; i < 70; i++) await finishRun();
      await vi.advanceTimersByTimeAsync(500);
      await settleAsync();
      expect(await held(runId)).toBe(true);
      expect(existsSync(agentRecordPath(home, sid, childId))).toBe(true);

      blocked = undefined;
      await vi.advanceTimersByTimeAsync(1000);
      await settleAsync();
      expect(ext.pi.sent.some((sent) => (sent.message.content ?? "").includes("EARLY"))).toBe(true);
      for (let i = 0; i < 64; i++) await finishRun();
      expect(await held(runId)).toBe(false);
    } finally {
      await ext.shutdown();
    }
  }, 60_000);
});
