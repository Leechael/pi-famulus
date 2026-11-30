/**
 * After pi reconnects with the same session_id, still-running hosted children
 * are reattached, and finished work that never made it into the session file
 * is delivered once.
 */
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { writeAgentChildRecord } from "../../src/subagent/agent-records";
import { FAMULUS_WAKE_CUSTOM_TYPE } from "../../src/wake";
import {
  hostedFakeState,
  resetHostedFakes,
  settleAsync,
  startHostedExtension,
  until,
  wakeDetails,
} from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-adopt-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

function persistSession(sessionId: string): string {
  const dir = mkdtempSync(join(tmpdir(), "famulus-adopt-sess-"));
  const sm = SessionManager.create(dir, join(dir, "sessions"));
  sm.appendMessage({ role: "user", content: "seed", timestamp: Date.now() });
  const file = sm.getSessionFile();
  if (!file) throw new Error("session file missing");
  void sessionId;
  return file;
}

describe("reconnect adoption", () => {
  it("reattaches a running hosted child and delivers one subagent-done", async () => {
    const sessionId = "sess-adopt-live";
    const childId = "ch_live001";
    const file = persistSession(sessionId);
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: childId,
      run_id: "run_live01",
      session_id: sessionId,
      name: "worker",
      agent: "worker",
      status: "running",
      started_at: Date.now() - 1000,
      prompt_head: "work",
    });
    hostedFakeState().lookups.set(childId, { activity: "running", residency: "warm" });
    const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: file, reason: "resume" });
    try {
      expect(ext.manager.spawns.some((spawn) => spawn.childId === childId)).toBe(true);
      ext.manager.finish(childId, { content: [{ type: "text", text: "pong from the adopted child" }] });
      await settleAsync(20);
      const done = wakeDetails(ext.pi.sent, "subagent-done");
      expect(done).toHaveLength(1);
      expect(JSON.stringify(done[0])).toContain(childId);
    } finally {
      await ext.shutdown();
    }
  });

  it("replays one subagent-done for a child that finished while the parent was gone", async () => {
    const sessionId = "sess-adopt-done";
    const childId = "ch_done001";
    const file = persistSession(sessionId);
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: childId,
      run_id: "run_done01",
      session_id: sessionId,
      name: "worker",
      agent: "worker",
      status: "running",
      started_at: Date.now() - 2000,
      prompt_head: "work",
    });
    mkdirSync(join(home, "agents"), { recursive: true });
    writeFileSync(join(home, "agents", `${childId}.json`), JSON.stringify({ last_text: "finished offline" }));
    hostedFakeState().lookups.set(childId, { activity: "idle", residency: "warm" });
    const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: file, reason: "resume" });
    try {
      await settleAsync(10);
      const done = wakeDetails(ext.pi.sent, "subagent-done");
      expect(done).toHaveLength(1);
      expect(JSON.stringify(done[0])).toContain("finished offline");
    } finally {
      await ext.shutdown();
    }
  });

  it("does not replay a subagent-done already in the session file", async () => {
    const sessionId = "sess-adopt-dedup";
    const childId = "ch_dedup001";
    const file = persistSession(sessionId);
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: childId,
      run_id: "run_dedup01",
      session_id: sessionId,
      name: "worker",
      agent: "worker",
      status: "running",
      started_at: Date.now() - 2000,
      prompt_head: "work",
    });
    mkdirSync(join(home, "agents"), { recursive: true });
    writeFileSync(join(home, "agents", `${childId}.json`), JSON.stringify({ last_text: "already delivered" }));
    hostedFakeState().lookups.set(childId, { activity: "idle", residency: "warm" });
    SessionManager.open(file).appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, "done", true, {
      kind: "subagent-done",
      children: [{ childId }],
    });
    const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: file, reason: "resume" });
    try {
      await settleAsync(10);
      expect(wakeDetails(ext.pi.sent, "subagent-done")).toHaveLength(0);
    } finally {
      await ext.shutdown();
    }
  });

  it("does not replay a child that already completed in the previous process", async () => {
    const sessionId = "sess-adopt-sync";
    const childId = "ch_sync001";
    const file = persistSession(sessionId);
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: childId,
      run_id: "run_sync01",
      session_id: sessionId,
      name: "worker",
      agent: "worker",
      status: "completed",
      started_at: Date.now() - 2000,
      ended_at: Date.now() - 100,
      prompt_head: "work",
      result_tail: "sync result",
    });
    const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: file, reason: "resume" });
    try {
      await settleAsync(10);
      expect(wakeDetails(ext.pi.sent, "subagent-done")).toHaveLength(0);
    } finally {
      await ext.shutdown();
    }
  });

  it("rewatches a running monitor and delivers a finished shell once", async () => {
    const sessionId = "sess-adopt-tasks";
    const file = persistSession(sessionId);
    hostedFakeState().tasks = [
      {
        task_id: "mon_live01",
        session_id: sessionId,
        kind: "monitor",
        command: "tail -f log",
        status: "running",
        started_at: Date.now() - 500,
      },
      {
        task_id: "sh_done01",
        session_id: sessionId,
        kind: "shell",
        command: "echo hi",
        status: "completed",
        exit_code: 0,
        started_at: Date.now() - 800,
        ended_at: Date.now() - 50,
      },
    ];
    const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: file, reason: "resume" });
    try {
      await until(() => ext.manager.watches.includes("mon_live01"), "adopted monitor watch");
      await until(
        () => JSON.stringify(wakeDetails(ext.pi.sent, "task")).includes("sh_done01"),
        "finished shell wake",
      );
    } finally {
      await ext.shutdown();
    }
  });
});
