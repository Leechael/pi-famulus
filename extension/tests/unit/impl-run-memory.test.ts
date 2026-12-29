/** At most 64 complete, delivered runs stay in memory; older ones are read from disk. */
import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath } from "../../src/subagent/agent-records";
import { FakeHostedManager, resetHostedFakes, settleAsync, startHostedExtension, textOf, until, wakeDetails } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-memory-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
writeFileSync(join(home, "config.json"), JSON.stringify({
  finishedAgentRetention: "0s",
  // Advancing to the next trim must not trip a child's stall watchdog.
  subagent: { stallMs: 24 * 3_600_000 },
}));
afterAll(() => rmSync(home, { recursive: true, force: true }));
beforeEach(() => vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] }));
afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  resetHostedFakes();
});

type Ext = Awaited<ReturnType<typeof startHostedExtension>>;
type Runs = { runs: { runId: string; children: { childId: string }[] }[] };

const held = async (ext: Ext) =>
  ((await ext.run({ action: "list" })).details as Runs).runs?.map((run) => run.runId) ?? [];

/** A background run of one child that answers; its notice is put into the session. */
async function deliveredRun(ext: Ext, index: number): Promise<{ runId: string; childId: string }> {
  const childId = await ext.spawnChild(`task ${index}`, `kid-${index}`);
  const before = wakeDetails(ext.pi.sent, "subagent-done").length;
  ext.manager.finish(childId, { content: [{ type: "text", text: `answer ${index}` }], stopReason: "stop" });
  await until(() => wakeDetails(ext.pi.sent, "subagent-done").length > before, "the notice");
  const sent = ext.pi.sent.filter((s) => (s.message.details as { kind?: string })?.kind === "subagent-done").at(-1)!;
  await ext.pi.emit("message_end", { message: { role: "custom", ...sent.message } }, ext.ctx);
  await ext.pi.emit("agent_settled", {}, ext.ctx);
  return { runId: (sent.message.details as { runId: string }).runId, childId };
}

describe("runs held in memory", () => {
  it("keeps 64 delivered ones; an older one is answered from disk, can be trimmed and resumed", async () => {
    const sessionId = "s-bound";
    const ext = await startHostedExtension({ sessionId, cwd: home });
    try {
      const running = await ext.spawnChild("stays", "stays");
      const runs: { runId: string; childId: string }[] = [];
      for (let i = 0; i < 66; i++) runs.push(await deliveredRun(ext, i));
      const listed = await held(ext);
      // The 64 newest and the one still running.
      expect(listed).toHaveLength(65);
      expect(listed).not.toContain(runs[0]!.runId);
      expect(listed).not.toContain(runs[1]!.runId);
      expect(listed).toContain(runs[2]!.runId);
      expect((await ext.run({ action: "list" })).details).toSatisfy((d: Runs) =>
        d.runs.some((run) => run.children[0]!.childId === running));

      const lookup = vi.spyOn(FakeHostedManager.prototype, "hostedLookup");
      const asked = [ext.manager.spawns.length, ext.manager.inputs.length];
      const { runId, childId } = runs[0]!;
      for (const ids of [{ run_id: runId }, { child_id: childId }, { child_id: "kid-0" }]) {
        expect(textOf(await ext.run({ action: "get", ...ids }))).toContain("answer 0");
        expect(textOf(await ext.run({ action: "status", ...ids }))).toContain(childId);
      }
      expect([ext.manager.spawns.length, ext.manager.inputs.length]).toEqual(asked);
      expect(lookup).not.toHaveBeenCalled();
      await expect(ext.run({ action: "get", run_id: "run_never" })).rejects.toThrow("unknown run_id");

      await vi.advanceTimersByTimeAsync(5 * 60_000);
      await settleAsync(30);
      expect(existsSync(agentRecordPath(home, sessionId, childId))).toBe(false);
      expect(existsSync(agentRecordPath(home, sessionId, runs[65]!.childId))).toBe(true);

      const old = runs[2]!;
      await deliveredRun(ext, 66);
      expect(await held(ext)).not.toContain(old.runId);
      await ext.run({ action: "resume", run_id: old.runId, child_id: old.childId, message: "more" });
      await until(() => ext.manager.inputs.some((input) => input.childId === old.childId && input.text === "more"), "the resumed prompt");
      const before = wakeDetails(ext.pi.sent, "subagent-done").length;
      ext.manager.finish(old.childId, { content: [{ type: "text", text: "again" }], stopReason: "stop" });
      await until(() => wakeDetails(ext.pi.sent, "subagent-done").length > before, "the second notice");
      expect(wakeDetails(ext.pi.sent, "subagent-done").at(-1)).toMatchObject({
        runId: old.runId,
        children: [{ childId: old.childId, turn: 2, result: "again" }],
      });
    } finally {
      await ext.shutdown();
    }
  }, 60_000);

  it("does not let go of a run whose notice could not be sent", async () => {
    const ext = await startHostedExtension({ sessionId: "s-undelivered", cwd: home });
    try {
      const childId = await ext.spawnChild("unsent", "unsent");
      const send = ext.pi.api.sendMessage.bind(ext.pi.api);
      let failing = true;
      ext.pi.api.sendMessage = ((message, options) => {
        if (failing) throw new Error("cannot send");
        send(message, options);
      }) as typeof ext.pi.api.sendMessage;
      ext.manager.finish(childId, { content: [{ type: "text", text: "kept" }], stopReason: "stop" });
      for (let i = 0; i < 5; i++) {
        await vi.advanceTimersByTimeAsync(1_000);
        await settleAsync(10);
      }
      failing = false;
      for (let i = 0; i < 65; i++) await deliveredRun(ext, i);
      expect(textOf(await ext.run({ action: "list" }))).toContain(childId);
    } finally {
      await ext.shutdown();
    }
  }, 60_000);
});
