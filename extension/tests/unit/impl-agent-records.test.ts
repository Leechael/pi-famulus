import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import {
  formatAgentCommand,
  isAgentStatusActive,
  loadAgentChildRecords,
  updateAgentChildMetrics,
  updateAgentChildTokens,
  writeAgentChildRecord,
  type AgentChildRecord,
} from "../../src/subagent/agent-records";

describe("agent child records", () => {
  let home: string;
  afterEach(() => {
    rmSync(home, { recursive: true, force: true });
  });

  it("round-trips a running agent record for ls / task_list", () => {
    home = mkdtempSync(join(tmpdir(), "pi-famulus-agent-rec-"));
    const rec: AgentChildRecord = {
      v: 1,
      kind: "agent",
      child_id: "ch_deadbeef",
      run_id: "run_cafebabe",
      session_id: "sess-1",
      name: "fix-pr2153",
      agent: "worker",
      model: "openai-codex/gpt-5.6-sol",
      status: "running",
      started_at: 1000,
    };
    writeAgentChildRecord(home, rec);
    const loaded = loadAgentChildRecords(home);
    expect(loaded).toHaveLength(1);
    expect(loaded[0]).toMatchObject({
      child_id: "ch_deadbeef",
      name: "fix-pr2153",
      status: "running",
      model: "openai-codex/gpt-5.6-sol",
    });
    expect(isAgentStatusActive(loaded[0].status)).toBe(true);
    expect(formatAgentCommand(loaded[0])).toBe(
      "agent:fix-pr2153 (worker) openai-codex/gpt-5.6-sol",
    );
  });

  it("keeps wake_due and reconcile_error when a later persist omits them", () => {
    home = mkdtempSync(join(tmpdir(), "pi-famulus-agent-rec-"));
    const base: AgentChildRecord = {
      v: 1,
      kind: "agent",
      child_id: "ch_duewarn1",
      run_id: "run_duewarn1",
      session_id: "sess-1",
      name: "worker",
      agent: "worker",
      status: "completed",
      started_at: 1,
      ended_at: 2,
      wake_due: true,
      reconcile_error: "inject failed",
      reconcile_code: "WAKE_UNDELIVERED",
    };
    writeAgentChildRecord(home, base);
    writeAgentChildRecord(home, {
      ...base,
      result_tail: "saved",
      wake_due: undefined,
      reconcile_error: undefined,
      reconcile_code: undefined,
    });
    expect(loadAgentChildRecords(home, { includeTerminal: true })[0]).toMatchObject({
      result_tail: "saved",
      wake_due: true,
      reconcile_error: "inject failed",
      reconcile_code: "WAKE_UNDELIVERED",
    });
  });

  it("refreshes cumulative tokens on a running record without a status transition", () => {
    home = mkdtempSync(join(tmpdir(), "pi-famulus-agent-rec-"));
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: "ch_usage001",
      run_id: "run_usage001",
      session_id: "sess-1",
      name: "usage",
      agent: "worker",
      status: "running",
      started_at: 1,
    });
    updateAgentChildTokens(home, "sess-1", "ch_usage001", { input: 320, output: 17, cacheRead: 240, cacheWrite: 9 });
    updateAgentChildMetrics(home, "sess-1", "ch_usage001", {
      llm_ms: 1_500,
      tool_ms: 400,
      queue_ms: 250,
      wall_other_ms: 100,
      wall_approximate: true,
    });
    expect(loadAgentChildRecords(home)[0]).toMatchObject({
      status: "running",
      tokens_input: 320,
      tokens_output: 17,
      tokens_cache_read: 240,
      tokens_cache_write: 9,
      llm_ms: 1_500,
      tool_ms: 400,
      queue_ms: 250,
      wall_other_ms: 100,
      wall_approximate: true,
    });
  });

  it("atomically replaces live metrics without leaving temporary records", () => {
    home = mkdtempSync(join(tmpdir(), "pi-famulus-agent-rec-"));
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: "ch_atomic001",
      run_id: "run_atomic001",
      session_id: "sess-1",
      name: "atomic",
      agent: "worker",
      status: "running",
      started_at: 1,
    });
    for (let output = 0; output < 100; output++) {
      updateAgentChildMetrics(home, "sess-1", "ch_atomic001", { tokens_output: output });
      expect(loadAgentChildRecords(home)[0]?.tokens_output).toBe(output);
    }
    expect(readdirSync(join(home, "sessions", "sess-1", "agents"))).toEqual(["ch_atomic001.json"]);
  });

  it("round-trips provider errors on failed agent records", () => {
    home = mkdtempSync(join(tmpdir(), "pi-famulus-agent-rec-"));
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: "ch_error001",
      run_id: "run_error001",
      session_id: "sess-1",
      name: "overloaded",
      agent: "worker",
      status: "failed",
      started_at: 1,
      ended_at: 2,
      error: "529 overloaded_error",
    });
    expect(loadAgentChildRecords(home, { includeTerminal: true })[0]).toMatchObject({
      status: "failed",
      error: "529 overloaded_error",
    });
  });

  it("hides terminal records unless includeTerminal is set", () => {
    home = mkdtempSync(join(tmpdir(), "pi-famulus-agent-rec-"));
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: "ch_done0001",
      run_id: "run_done0001",
      session_id: "sess-1",
      name: "done",
      agent: "worker",
      status: "completed",
      started_at: 1,
      ended_at: 2,
    });
    expect(loadAgentChildRecords(home)).toHaveLength(0);
    expect(loadAgentChildRecords(home, { includeTerminal: true })).toHaveLength(1);
  });

  it("treats a running record as not running when its session is disconnected", () => {
    home = mkdtempSync(join(tmpdir(), "pi-famulus-agent-rec-"));
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: "ch_ghost001",
      run_id: "run_ghost001",
      session_id: "gone-session",
      name: "ghost",
      agent: "worker",
      status: "running",
      started_at: 1,
    });
    const loaded = loadAgentChildRecords(home, {
      connectedSessionIds: new Set(["live-session"]),
    });
    expect(loaded.map((r) => r.child_id)).not.toContain("ch_ghost001");
  });

  it.each([
    { residency: "warm", daemon: "alive", status: "running" },
    { residency: "warm", daemon: "dead", status: "interrupted" },
    { residency: "warm", daemon: "missing", status: "interrupted" },
    { residency: "parked", daemon: "alive", status: "interrupted" },
  ])("shows $residency residency with a $daemon daemon as $status", ({ residency, daemon, status }) => {
    home = mkdtempSync(join(tmpdir(), "pi-famulus-agent-rec-"));
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: "ch_warm001",
      run_id: "run_warm001",
      session_id: "gone-session",
      name: "worker",
      agent: "worker",
      status: "running",
      started_at: 1,
    });
    if (daemon !== "missing") {
      const pid = daemon === "alive" ? process.pid : spawnSync(process.execPath, ["-e", ""]).pid;
      expect(pid).toBeGreaterThan(0);
      writeFileSync(join(home, "manager.pid"), JSON.stringify({ pid }));
    }
    mkdirSync(join(home, "agents"), { recursive: true });
    writeFileSync(
      join(home, "agents", "ch_warm001.json"),
      JSON.stringify({
        child_id: "ch_warm001",
        parent_session: "gone-session",
        residency,
        activity: "running",
      }),
    );
    const loaded = loadAgentChildRecords(home, {
      connectedSessionIds: new Set(["live-session"]), includeTerminal: true,
    });
    expect(loaded[0]).toMatchObject({ child_id: "ch_warm001", status });
  });
});
