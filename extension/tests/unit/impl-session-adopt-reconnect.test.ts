/**
 * After pi reconnects with the same session_id, still-running hosted children
 * are reattached, and finished work that never made it into the session file
 * is delivered once.
 */
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { agentRecordPath, writeAgentChildRecord } from "../../src/subagent/agent-records";
import { FAMULUS_WAKE_CUSTOM_TYPE } from "../../src/wake";
import { collectNoticedWakeIds } from "../../src/noticed-wakes";
import {
  FakeHostedManager,
  hostedFakeState,
  resetHostedFakes,
  settleAsync,
  startHostedExtension,
  textOf,
  until,
  wakeDetails,
  writeSessionFile,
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
    writeSessionFile(join(home, "agents", "sessions"), childId, home);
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

  it("shows a child it cannot reattach as interrupted and resumable, with its time counted once", async () => {
    const sessionId = "sess-adopt-fail";
    const childId = "ch_fail0001";
    const file = persistSession(sessionId);
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: childId,
      run_id: "run_fail01",
      session_id: sessionId,
      name: "worker",
      agent: "worker",
      status: "running",
      started_at: Date.now() - 60_000,
      wall_other_ms: 5_000,
      result_tail: "so far",
      prompt_head: "work",
    });
    const record = () => JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8"));
    hostedFakeState().lookups.set(childId, { activity: "running", residency: "warm" });
    let whileAttaching: { wall_other_ms?: number } | undefined;
    const watch = vi.spyOn(FakeHostedManager.prototype, "agentWatch").mockImplementationOnce(async () => {
      whileAttaching = record();
      throw new Error("watch refused");
    });
    const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: file, reason: "resume" });
    try {
      await until(() => wakeDetails(ext.pi.sent, "subagent-done").length > 0, "the report of the failed attach");
      await settleAsync(10);
      expect(whileAttaching?.wall_other_ms).toBe(5_000);
      expect(record()).toMatchObject({ status: "interrupted", end_reason: "interrupted", wall_other_ms: 5_000, result_tail: "so far" });
      expect(record().error).toContain("watch refused");
      expect(record().ended_at).toBeGreaterThan(0);
      const status = textOf(await ext.run({ action: "status", child_id: childId }));
      expect(status).toContain("interrupted");
      expect(status).not.toContain("running");
      const done = wakeDetails(ext.pi.sent, "subagent-done");
      expect(done).toHaveLength(1);
      expect(JSON.stringify(done[0])).toContain("interrupted");

      await ext.run({ action: "resume", child_id: childId, message: "more" });
      await until(() => ext.manager.inputs.some((input) => input.childId === childId && input.text.includes("more")), "the resumed prompt");
    } finally {
      watch.mockRestore();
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
    hostedFakeState().lookups.set(childId, { activity: "idle", residency: "warm", last_settle: "completed", last_text: "finished offline" });
    const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: file, reason: "resume" });
    try {
      await settleAsync(10);
      const done = wakeDetails(ext.pi.sent, "subagent-done");
      expect(done).toHaveLength(1);
      expect(JSON.stringify(done[0])).toContain("finished offline");
      expect(JSON.stringify(done[0])).toContain("completed");
    } finally {
      await ext.shutdown();
    }
  });

  it("reports a child aborted while the parent was gone as interrupted", async () => {
    const sessionId = "sess-adopt-abort";
    const childId = "ch_abort001";
    const file = persistSession(sessionId);
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: childId,
      run_id: "run_abort01",
      session_id: sessionId,
      name: "worker",
      agent: "worker",
      status: "running",
      started_at: Date.now() - 2000,
      prompt_head: "work",
    });
    hostedFakeState().lookups.set(childId, {
      activity: "idle",
      residency: "warm",
      last_settle: "aborted",
      last_text: "partial",
    });
    const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: file, reason: "resume" });
    try {
      await settleAsync(10);
      const done = wakeDetails(ext.pi.sent, "subagent-done");
      expect(done).toHaveLength(1);
      expect(JSON.stringify(done[0])).toContain("interrupted");
      expect(JSON.stringify(done[0])).not.toContain("\"completed\"");
    } finally {
      await ext.shutdown();
    }
  });

  it("reports an idle child with no text as interrupted so the model is not left waiting", async () => {
    const sessionId = "sess-adopt-silent";
    const childId = "ch_silent01";
    const file = persistSession(sessionId);
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: childId,
      run_id: "run_silent01",
      session_id: sessionId,
      name: "worker",
      agent: "worker",
      status: "running",
      started_at: Date.now() - 2000,
      prompt_head: "work",
    });
    hostedFakeState().lookups.set(childId, { activity: "idle", residency: "warm" });
    const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: file, reason: "resume" });
    try {
      await settleAsync(10);
      const done = wakeDetails(ext.pi.sent, "subagent-done");
      expect(done).toHaveLength(1);
      expect(JSON.stringify(done[0])).toContain("interrupted");
    } finally {
      await ext.shutdown();
    }
  });

  it("still replays a later generation when an earlier subagent-done is already in the file", async () => {
    const sessionId = "sess-adopt-resume";
    const childId = "ch_resume01";
    const file = persistSession(sessionId);
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: childId,
      run_id: "run_resume01",
      session_id: sessionId,
      name: "worker",
      agent: "worker",
      status: "running",
      turn: 2,
      started_at: Date.now() - 2000,
      prompt_head: "turn two",
    });
    SessionManager.open(file).appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, "done", true, {
      kind: "subagent-done",
      runId: "run_resume01",
      children: [{ childId }],
    });
    hostedFakeState().lookups.set(childId, {
      activity: "idle",
      residency: "warm",
      last_settle: "completed",
      last_text: "second turn",
    });
    const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: file, reason: "resume" });
    try {
      await settleAsync(10);
      const done = wakeDetails(ext.pi.sent, "subagent-done");
      expect(done.some((wake) => JSON.stringify(wake).includes("second turn"))).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("replays a queued subagent-done after detach instead of burying it in the session file", async () => {
    process.env.PI_FAMULUS_DETACH_ON_SHUTDOWN = "1";
    const sessionId = "sess-adopt-detach-wake";
    const childId = "ch_detwake1";
    const file = persistSession(sessionId);
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: childId,
      run_id: "run_detwake",
      session_id: sessionId,
      name: "worker",
      agent: "worker",
      status: "running",
      started_at: Date.now() - 2000,
      prompt_head: "work",
    });
    hostedFakeState().lookups.set(childId, {
      activity: "idle",
      residency: "warm",
      last_settle: "completed",
      last_text: "queued then detached",
    });
    const ext = await startHostedExtension({
      sessionId, cwd: home, sessionFile: file, reason: "resume", idle: () => false,
    });
    try {
      await settleAsync(10);
      await ext.pi.emit("session_shutdown", { reason: "quit" }, ext.ctx);
      expect(collectNoticedWakeIds(file).has("ch_detwake1")).toBe(false);
    } finally {
      delete process.env.PI_FAMULUS_DETACH_ON_SHUTDOWN;
    }
    hostedFakeState().lookups.set(childId, {
      activity: "idle",
      residency: "warm",
      last_settle: "completed",
      last_text: "queued then detached",
    });
    const again = await startHostedExtension({ sessionId, cwd: home, sessionFile: file, reason: "resume" });
    try {
      await settleAsync(10);
      const sent = wakeDetails(again.pi.sent, "subagent-done");
      expect(sent).toHaveLength(1);
      expect(JSON.stringify(sent[0])).toContain("queued then detached");
    } finally {
      await again.shutdown();
    }
  });

  it("replays a wake_due terminal record from disk when the daemon no longer has the child", async () => {
    const sessionId = "sess-adopt-due";
    const childId = "ch_due0001";
    const file = persistSession(sessionId);
    writeAgentChildRecord(home, {
      v: 1,
      kind: "agent",
      child_id: childId,
      run_id: "run_due01",
      session_id: sessionId,
      name: "worker",
      agent: "worker",
      status: "completed",
      started_at: Date.now() - 2000,
      ended_at: Date.now() - 100,
      prompt_head: "work",
      result_tail: "saved on disk",
      wake_due: true,
    });
    const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: file, reason: "resume" });
    try {
      await settleAsync(10);
      const done = wakeDetails(ext.pi.sent, "subagent-done");
      expect(done).toHaveLength(1);
      expect(JSON.stringify(done[0])).toContain("saved on disk");
      expect(JSON.stringify(done[0])).toContain("completed");
    } finally {
      await ext.shutdown();
    }
  });

  it("does not replay when this generation's subagent-done is already in the session file", async () => {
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
    hostedFakeState().lookups.set(childId, {
      activity: "idle",
      residency: "warm",
      last_settle: "completed",
      last_text: "already delivered",
    });
    SessionManager.open(file).appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, "done", true, {
      kind: "subagent-done",
      runId: "run_dedup01",
      children: [{ childId, turn: 1 }],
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

  it("prompts once about a previous-process monitor and does not rewatch it", async () => {
    const sessionId = "sess-adopt-mon-prompt";
    const file = persistSession(sessionId);
    hostedFakeState().tasks = [
      {
        task_id: "mon_live01",
        session_id: sessionId,
        kind: "monitor",
        command: "ticker",
        status: "running",
        started_at: Date.now() - 500,
        output_size: 21,
        output_path: "/tmp/mon_live01.output",
      },
    ];
    const ext = await startHostedExtension({ sessionId, cwd: home, sessionFile: file, reason: "resume" });
    try {
      await until(
        () => wakeDetails(ext.pi.sent, "session-recovery").some((wake) => JSON.stringify(wake).includes("mon_live01")),
        "monitor recovery prompt",
      );
      expect(ext.manager.watches).not.toContain("mon_live01");
      const text = String(wakeDetails(ext.pi.sent, "session-recovery")[0].content ?? ext.pi.sent.find((e) => (e.message.details as { kind?: string })?.kind === "session-recovery")?.message.content ?? "");
      expect(text).toContain("not being watched");
      expect(text).toContain("task_output");
      ext.manager.emit({
        event: "output",
        task_id: "mon_live01",
        chunk: "tick-3\n",
        next_cursor: 21,
        monitor_records: [{
          version: 1,
          kind: "line",
          observed_at: 1,
          cursor_start: 14,
          cursor_end: 21,
          preview: "tick-3",
          truncated: false,
        }],
      });
      await new Promise((resolve) => setTimeout(resolve, 250));
      expect(wakeDetails(ext.pi.sent, "monitor")).toHaveLength(0);
      ext.manager.emit({
        event: "task_exited",
        task_id: "mon_live01",
        kind: "monitor",
        command: "ticker",
        exit_code: 0,
        end_reason: "exited",
      });
      await settleAsync(20);
      const terminals = wakeDetails(ext.pi.sent, "monitor-terminal");
      expect(terminals).toHaveLength(1);
      expect(JSON.stringify(terminals[0])).toContain("exit code 0");
    } finally {
      await ext.shutdown();
    }
  });

  it("delivers a finished shell once and does not rewatch a running monitor", async () => {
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
      await until(
        () => JSON.stringify(wakeDetails(ext.pi.sent, "task")).includes("sh_done01"),
        "finished shell wake",
      );
      expect(ext.manager.watches).not.toContain("mon_live01");
      expect(JSON.stringify(wakeDetails(ext.pi.sent, "session-recovery"))).toContain("mon_live01");
    } finally {
      await ext.shutdown();
    }
  });
});
