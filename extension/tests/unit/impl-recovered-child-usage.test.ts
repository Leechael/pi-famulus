/**
 * A child recovered from disk has a handle that counts from zero; what is
 * reported during its next turn must still include what was stored.
 */
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath, writeAgentChildRecord } from "../../src/subagent/agent-records";
import { hostedFakeState, resetHostedFakes, settleAsync, startHostedExtension, until, writeSessionFile } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-usage-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

const stored = {
  tokens_input: 1000, tokens_output: 200, tokens_cache_read: 30, tokens_cache_write: 40,
  llm_ms: 5000, tool_ms: 6000, queue_ms: 70, wall_other_ms: 80,
};

describe("usage of a recovered child", () => {
  it("never drops below the stored totals while the next turn runs", async () => {
    const sid = "sess-usage";
    const childId = "ch_0000d001";
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: childId, run_id: "run_usage", session_id: sid, name: "worker", agent: "worker",
      status: "completed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000, prompt_head: "work", ...stored,
    });
    writeSessionFile(join(home, "agents", "sessions"), childId, home);
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    const record = () => JSON.parse(readFileSync(agentRecordPath(home, sid, childId), "utf8"));
    try {
      await ext.run({ action: "resume", child_id: childId, message: "more" });
      await until(() => ext.manager.inputs.some((input) => input.text === "more"), "the resumed prompt");
      ext.manager.rpc(childId, { type: "agent_start" });
      ext.manager.rpc(childId, { type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "partial" }], usage: { input: 1, output: 2 } } });
      await settleAsync();
      expect(record().status).toBe("running");
      expect(record()).toMatchObject({ tokens_input: 1001, tokens_output: 202, tokens_cache_read: 30, tokens_cache_write: 40 });
      for (const key of ["llm_ms", "tool_ms", "queue_ms", "wall_other_ms"] as const) {
        expect(record()[key], key).toBeGreaterThanOrEqual(stored[key]);
      }
      const events = readFileSync(join(home, "sessions", sid, "events.jsonl"), "utf8").trim().split("\n").map((line) => JSON.parse(line));
      const usage = events.filter((event) => event.type === "agent.usage");
      expect(usage.length).toBeGreaterThan(0);
      for (const event of usage) expect(event.tokens_input).toBeGreaterThanOrEqual(stored.tokens_input);
    } finally {
      await ext.shutdown();
    }
  });
});

describe("usage of a child adopted while still running", () => {
  it("carries the stored totals over", async () => {
    const sid = "sess-adopted-usage";
    const childId = "ch_0000d002";
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: childId, run_id: "run_adopted", session_id: sid, name: "worker", agent: "worker",
      status: "running", started_at: Date.now() - 2000, prompt_head: "work", tool_calls: 3, ...stored,
    });
    writeSessionFile(join(home, "agents", "sessions"), childId, home);
    hostedFakeState().lookups.set(childId, { residency: "warm", activity: "running" });
    const ext = await startHostedExtension({ sessionId: sid, cwd: home, reason: "resume" });
    const record = () => JSON.parse(readFileSync(agentRecordPath(home, sid, childId), "utf8"));
    try {
      await settleAsync(20);
      ext.manager.rpc(childId, { type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "partial" }], usage: { input: 1, output: 2 } } });
      ext.manager.rpc(childId, { type: "agent_settled" });
      await until(() => record().status === "completed", "the adopted turn");
      expect(record()).toMatchObject({ tokens_input: 1001, tokens_output: 202, tokens_cache_read: 30, tokens_cache_write: 40 });
      for (const key of ["llm_ms", "tool_ms", "queue_ms", "wall_other_ms"] as const) {
        expect(record()[key], key).toBeGreaterThanOrEqual(stored[key]);
      }
      expect(record().tool_calls).toBe(3);
    } finally {
      await ext.shutdown();
    }
  });
});
