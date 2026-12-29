/**
 * Tests for Prompt Architecture, Unified Session Policy, Candidate B (task_start),
 * Deferred .output Path Exposure, Shell Dialect Resolution, WaitOk.queued,
 * Codemode Thin Adapter, and Script Lease Cancellation (§1–§3).
 */
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it, vi } from "vitest";
import { createBashOverride, readPartialOutputSnippet } from "../../src/bash-override.ts";
import { createChildBashTool } from "../../src/subagent/child-bash.ts";
import { ManagerClient } from "../../src/manager-client.ts";
import famulusExtension from "../../src/index.ts";
import { createTaskStartTool } from "../../src/task-start-tool.ts";
import { createTaskListTool, createTaskStopTool } from "../../src/task-tools.ts";
import { registerBehaviorGuidelines, BEHAVIOR_GUIDELINES_SECTION } from "../../src/behavior-guidelines.ts";
import { formatBackgroundNotice } from "../../src/format.ts";
import { DEFAULT_CONFIG, resolveCodemodeMode, resolveWorkMode } from "../../src/config.ts";
import {
  detectCanContinue,
  POLICY_ENTRY_TYPE,
  readPaneWorkMode,
  readPersistedWorkMode,
  resolveEffectiveWorkMode,
  resolveSessionPolicy,
  ScriptCallTracker,
} from "../../src/session-policy.ts";
import {
  BLOCKED_IN_CODEMODE,
  projectScriptTools,
  registerCodemodeAdapter,
  validateCodemodeBashArgs,
} from "../../src/codemode-adapter.ts";
import { resolveSessionShell, safeShellDialect } from "../../src/shell-dialect.ts";
import { PROMPTS, PROMPT_SEGMENTS } from "../../src/prompts.generated.ts";
import { installWaitGuard } from "../../src/wait-guard.ts";

// Minimal fake clock helper (avoids importing another test file).
function makeClock(start = 1_000) {
  let now = start;
  return {
    now: () => now,
    advance: (ms: number) => { now += ms; },
    setTimeout: (cb: () => void, ms: number) => setTimeout(cb, ms) as unknown,
    clearTimeout: (t: unknown) => clearTimeout(t as ReturnType<typeof setTimeout>),
    setInterval: (cb: () => void, ms: number) => setInterval(cb, ms) as unknown,
    clearInterval: (t: unknown) => clearInterval(t as ReturnType<typeof setInterval>),
    sleep: (ms: number) => new Promise<void>((r) => setTimeout(r, ms)),
    unref: () => {},
  };
}

function makeFakeCtx(cwd = "/tmp") {
  return {
    cwd,
    hasUI: false,
    mode: "interactive",
    sessionManager: {
      getSessionId: () => "sess_test",
      getSessionFile: () => undefined,
      getBranch: () => [],
    },
    model: { provider: "test", id: "test-model" },
    thinkingLevel: "off",
  } as never;
}

describe("session policy resolver (§1.1)", () => {
  it("resolves parent orchestrate with wake continuation", () => {
    const p = resolveSessionPolicy({
      identity: "parent",
      workMode: "orchestrate",
      codemodeMode: "off",
      canContinue: true,
    });
    expect(p.hostCanWake).toBe(true);
    expect(p.autoBackgroundBash).toBe(true);
    expect(p.exposeTaskStart).toBe(true);
    expect(p.exposeMonitor).toBe(true);
    expect(p.codemodeActive).toBe(false);
    expect(p.promptBody).toContain("Use task_start by default");
    expect(p.promptBody).toContain("Complete any separate task the user explicitly asked for");
    expect(p.promptBody).toContain("Wakes are delivered only after your turn ends");
    expect(p.promptBody).not.toContain("never moves to the background automatically");
    expect(p.promptBody).not.toContain("await every shell call");
  });

  it("forces autoBackgroundBash=false in focus mode while keeping explicit task_start/monitor", () => {
    const p = resolveSessionPolicy({
      identity: "parent",
      workMode: "focus",
      codemodeMode: "on",
      canContinue: true,
    });
    expect(p.hostCanWake).toBe(true);
    expect(p.autoBackgroundBash).toBe(false);
    expect(p.exposeTaskStart).toBe(true);
    expect(p.exposeMonitor).toBe(true);
    expect(p.codemodeActive).toBe(true);
    expect(p.promptBody).toContain("never moves to the background automatically");
    expect(p.promptBody).toContain("await every shell call");
  });

  it("disables background tools and promises in codemode only", () => {
    const p = resolveSessionPolicy({
      identity: "parent",
      workMode: "orchestrate",
      codemodeMode: "only",
      canContinue: true,
    });
    expect(p.hostCanWake).toBe(false);
    expect(p.autoBackgroundBash).toBe(false);
    expect(p.exposeTaskStart).toBe(false);
    expect(p.exposeMonitor).toBe(false);
    expect(p.codemodeOnly).toBe(true);
    expect(p.promptBody).not.toContain("Use task_start");
    expect(p.promptBody).toContain("await every shell call");
  });

  it.each(["print", "json"])("exposes no background tools and no auto-background timer in %s mode", (mode) => {
    const p = resolveSessionPolicy({
      identity: "parent",
      workMode: "orchestrate",
      codemodeMode: "off",
      canContinue: detectCanContinue(mode, {}, ["node", "pi"]),
    });
    expect(p.exposeTaskStart).toBe(false);
    expect(p.exposeMonitor).toBe(false);
    expect(p.autoBackgroundBash).toBe(false);
  });

  it("disables background tools and wake promises without continuation (print mode)", () => {
    expect(detectCanContinue("print", {})).toBe(false);
    expect(detectCanContinue("interactive", { PI_FAMULUS_NO_CONTINUATION: "1" })).toBe(false);
    expect(detectCanContinue("interactive", {})).toBe(true);
    const p = resolveSessionPolicy({
      identity: "parent",
      workMode: "orchestrate",
      codemodeMode: "off",
      canContinue: false,
    });
    expect(p.hostCanWake).toBe(false);
    expect(p.autoBackgroundBash).toBe(false);
    expect(p.exposeTaskStart).toBe(false);
    expect(p.exposeMonitor).toBe(false);
    expect(p.promptBody).not.toContain("notification");
  });

  it("isolates child identity independently of work_mode and contact_supervisor visibility", () => {
    const p = resolveSessionPolicy({
      identity: "child",
      workMode: "orchestrate",
      codemodeMode: "off",
      canContinue: true,
    });
    expect(p.hostCanWake).toBe(false);
    expect(p.autoBackgroundBash).toBe(false);
    expect(p.exposeTaskStart).toBe(false);
    expect(p.exposeMonitor).toBe(false);
    expect(p.promptBody).toContain("return the result to your supervisor");
  });

  it("reads work_mode precedence: env > pane metadata > branch > config > default", () => {
    const home = mkdtempSync(join(tmpdir(), "pf-policy-"));
    try {
      const dir = join(home, "messaging", "work-modes");
      mkdirSync(dir, { recursive: true });
      writeFileSync(join(dir, "p1.json"), JSON.stringify({ pane_id: "p1", work_mode: "focus" }));

      expect(readPaneWorkMode(home, { HERDR_PANE_ID: "p1" })).toBe("focus");
      expect(readPaneWorkMode(home, { HERDR_PANE_ID: "../evil" })).toBeUndefined();

      const branch = [{ type: "custom", customType: POLICY_ENTRY_TYPE, data: { workMode: "focus" } }];
      expect(readPersistedWorkMode(branch)).toBe("focus");

      expect(resolveEffectiveWorkMode({ home, configWorkMode: "focus", env: { PI_FAMULUS_WORK_MODE: "orchestrate" } })).toBe("orchestrate");
      expect(resolveEffectiveWorkMode({ home, configWorkMode: "orchestrate", env: { HERDR_PANE_ID: "p1" } })).toBe("focus");
      expect(resolveEffectiveWorkMode({ home, branch, configWorkMode: "orchestrate", env: {} })).toBe("focus");
      expect(resolveEffectiveWorkMode({ home, configWorkMode: "focus", env: {} })).toBe("focus");
      expect(resolveEffectiveWorkMode({ home, env: {} })).toBe("orchestrate");
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
  });

  it("resolves config/env helpers for work_mode and codemode.mode", () => {
    expect(resolveWorkMode(DEFAULT_CONFIG, {})).toBe("orchestrate");
    expect(resolveWorkMode({ ...DEFAULT_CONFIG, workMode: "focus" }, {})).toBe("focus");
    expect(resolveWorkMode({ ...DEFAULT_CONFIG, workMode: "focus" }, { PI_FAMULUS_WORK_MODE: "orchestrate" })).toBe("orchestrate");

    expect(resolveCodemodeMode(DEFAULT_CONFIG, {})).toBe("off");
    expect(resolveCodemodeMode({ ...DEFAULT_CONFIG, codemode: { mode: "on" } }, {})).toBe("on");
    expect(resolveCodemodeMode({ ...DEFAULT_CONFIG, codemode: { mode: "on" } }, { PI_FAMULUS_CODEMODE: "only" })).toBe("only");
  });

  it("shares the exact same resolver between before_agent_start and idempotent context_with_system", () => {
    const handlers = new Map<string, Function>();
    let currentText = "mode-focus";
    registerBehaviorGuidelines(
      { on: (event: string, fn: Function) => { handlers.set(event, fn); } } as never,
      () => currentText,
    );
    const startOpts: { sections?: Record<string, string> } = {};
    handlers.get("before_agent_start")!({ systemPromptOptions: startOpts });
    expect(startOpts.sections?.[BEHAVIOR_GUIDELINES_SECTION]).toBe("mode-focus");

    const ctxMessages = [{
      role: "system",
      content: "",
      sections: { [BEHAVIOR_GUIDELINES_SECTION]: `<${BEHAVIOR_GUIDELINES_SECTION}>\nmode-focus\n</${BEHAVIOR_GUIDELINES_SECTION}>` },
      timestamp: 1,
    }];
    // Idempotent: no repair appended when section already matches.
    expect(handlers.get("context_with_system")!({ messages: ctxMessages })).toBeUndefined();

    // Stale/missing: repairs with exact resolved text.
    currentText = "mode-orchestrate";
    const repaired = handlers.get("context_with_system")!({ messages: ctxMessages });
    expect(repaired.messages.at(-1).sections[BEHAVIOR_GUIDELINES_SECTION]).toBe(
      `<${BEHAVIOR_GUIDELINES_SECTION}>\nmode-orchestrate\n</${BEHAVIOR_GUIDELINES_SECTION}>`,
    );
  });
});

describe("Candidate B (task_start) & deferred .output path exposure (§1.3–§1.4)", () => {
  it("exposes task_start as model-only and omits .output path from queued and running receipts", async () => {
    const startCalls: unknown[] = [];
    const client = {
      ensureAvailable: async () => true,
      start: async (req: unknown) => {
        startCalls.push(req);
        return { task_id: "sh_queued1", pid: 0, queued: true };
      },
    };
    const marked: string[] = [];
    const tool = createTaskStartTool({
      getClient: () => client as never,
      home: "/tmp/pf-home",
      sessionId: () => "sess_1",
      sessionEnv: () => ({}),
      trackTask: () => {},
      markNotifyOnExit: (id) => marked.push(id),
    });
    expect(tool.exposure).toBe("model-only");
    expect("additionalProperties" in tool.parameters).toBe(true);

    const queuedRes = await tool.execute("c1", { command: "cargo test" }, undefined, undefined, makeFakeCtx());
    const queuedText = (queuedRes.content[0] as { text: string }).text;
    expect(queuedText).toContain("sh_queued1");
    expect(queuedText).toContain("queued");
    expect(queuedText).not.toContain(".output");
    expect(queuedText).not.toContain("/tmp/pf-home");
    expect(queuedRes.details?.fullOutputPath).toContain("sh_queued1.output");
    expect(marked).toEqual(["sh_queued1"]);
    expect((startCalls[0] as { shell?: { path: string } }).shell?.path).toBeTruthy();

    client.start = async () => ({ task_id: "sh_run1", pid: 4242, queued: false });
    const runRes = await tool.execute("c2", { command: "cargo build" }, undefined, undefined, makeFakeCtx());
    const runText = (runRes.content[0] as { text: string }).text;
    expect(runText).toContain("sh_run1");
    expect(runText).toContain("started and is now running in the background");
    expect(runText).not.toContain(".output");
  });

  it("omits .output path in bash auto-background notice and distinguishes queued vs running", () => {
    const queuedText = formatBackgroundNotice("sh_q1", "cargo test", "/secret/path/sh_q1.output", { queued: true, elapsedMs: 20_000 });
    expect(queuedText).toContain("is queued after 20s");
    expect(queuedText).toContain("end your turn right now with one brief plain-text status sentence (zero tool calls)");
    expect(queuedText).not.toContain(".output");
    expect(queuedText).not.toContain("/secret/path");

    const runText = formatBackgroundNotice("sh_r1", "cargo test", "/secret/path/sh_r1.output", { queued: false, elapsedMs: 20_000 });
    expect(runText).toContain("continues in the background after 20s");
    expect(runText).toContain("No output captured yet.");
    expect(runText).toContain("end your turn right now with one brief plain-text status sentence (zero tool calls)");
    expect(runText).not.toContain(".output");
    expect(runText).not.toContain("/secret/path");

    const withPartial = formatBackgroundNotice("sh_r2", "cargo test", "/secret/path/sh_r2.output", {
      queued: false,
      elapsedMs: 20_000,
      outputSoFar: "Output captured so far:\nCompiling foo v0.1",
    });
    expect(withPartial).toContain("Output captured so far:\nCompiling foo v0.1");
    expect(withPartial).not.toContain(".output");
    expect(withPartial).not.toContain("/secret/path");
  });

  it("includes bounded partial output in bash auto-bg receipt when written and never leaks outputPath", async () => {
    const home = mkdtempSync(join(tmpdir(), "pf-autobg-"));
    try {
      const taskDir = join(home, "sessions", "sess", "tasks");
      mkdirSync(taskDir, { recursive: true });
      const client = {
        ensureAvailable: async () => true,
        start: async () => ({ task_id: "sh_partial1", pid: 4242, queued: false }),
        wait: async () => ({ done: false, exit_code: null, queued: false }),
        stop: async () => ({ alreadyEnded: null }),
      };
      const bash = createBashOverride({
        getClient: () => client as never,
        config: { ...DEFAULT_CONFIG, foregroundBudgetMs: 20_000 },
        home,
        sessionId: () => "sess",
        sessionEnv: () => ({}),
        trackTask: () => {},
        markNotifyOnExit: () => {},
        getPolicy: () => ({ autoBackgroundBash: true, hostCanWake: true }),
        clock: makeClock(),
      });

      // Empty/missing output file -> "No output captured yet."
      const emptyRes = await bash.execute("c1", { command: "long-cmd" }, undefined, undefined, makeFakeCtx());
      const emptyText = (emptyRes.content[0] as { text: string }).text;
      expect(emptyText).toContain("No output captured yet.");
      expect(emptyText).not.toContain("sh_partial1.output");
      expect(emptyText).not.toContain(home);

      // Whitespace-only output file -> D6 distinguishes "(whitespace only)."
      writeFileSync(join(taskDir, "sh_partial1.output"), "   \n\t\n");
      const wsRes = await bash.execute("c2", { command: "long-cmd" }, undefined, undefined, makeFakeCtx());
      expect((wsRes.content[0] as { text: string }).text).toContain("Output captured so far: (whitespace only).");

      // Multi-line output -> capped to last 5 lines / 400 chars, no file path leaked.
      const lines = Array.from({ length: 10 }, (_, i) => `line-${i + 1}: progress`).join("\n");
      writeFileSync(join(taskDir, "sh_partial1.output"), lines);
      const partialRes = await bash.execute("c3", { command: "long-cmd" }, undefined, undefined, makeFakeCtx());
      const partialText = (partialRes.content[0] as { text: string }).text;
      expect(partialText).toContain("Output captured so far (truncated tail):\n");
      expect(partialText).toContain("line-10: progress");
      expect(partialText).toContain("line-6: progress");
      expect(partialText).not.toContain("line-5: progress");
      expect(partialText).not.toContain("sh_partial1.output");
      expect(partialText).not.toContain(home);
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
  });

  it("omits .output path from task_list for running/queued tasks and shows it only when terminal", async () => {
    const client = {
      isAvailable: () => true,
      ensureAvailable: async () => true,
      list: async () => [
        {
          task_id: "sh_run",
          session_id: "sess",
          kind: "shell",
          command: "cargo test",
          cwd: "/tmp",
          pid: 123,
          status: "running",
          exit_code: null,
          signal: null,
          started_at: 1000,
          ended_at: null,
          output_path: "/secret/sh_run.output",
          output_size: 42,
        },
        {
          task_id: "sh_done",
          session_id: "sess",
          kind: "shell",
          command: "echo ok",
          cwd: "/tmp",
          pid: 124,
          status: "completed",
          exit_code: 0,
          signal: null,
          started_at: 1000,
          ended_at: 2000,
          output_path: "/secret/sh_done.output",
          output_size: 3,
        },
      ],
    };
    const index = {
      get: (id: string) =>
        id === "sh_run"
          ? { id, kind: "shell", status: "running", title: "cargo test", startedAt: 1000 }
          : id === "sh_done"
            ? { id, kind: "shell", status: "completed", title: "echo ok", startedAt: 1000, endedAt: 2000 }
            : undefined,
      list: () => [],
    };
    const tool = createTaskListTool({
      getClient: () => client as never,
      getIndex: () => index as never,
    });
    const res = await tool.execute("c1", { all: true }, undefined, undefined, makeFakeCtx());
    const text = (res.content[0] as { text: string }).text;
    expect(text).toContain("sh_run");
    expect(text).not.toContain("/secret/sh_run.output");
    // Finished tasks are listed with status/output path when retrieved via task_list({ all: true }) for non-indexed records
    expect(text).toContain("sh_done");
  });

  it("reports empty task_list cleanly and cancelled-queued in task_stop", async () => {
    const client = {
      isAvailable: () => true,
      ensureAvailable: async () => true,
      list: async () => [],
      stop: async () => ({ alreadyEnded: null }),
    };
    const listTool = createTaskListTool({ getClient: () => client as never });
    const empty = await listTool.execute("c1", {}, undefined, undefined, makeFakeCtx());
    expect((empty.content[0] as { text: string }).text).toBe("No active tasks in this session.");

    const stopTool = createTaskStopTool({
      getClient: () => client as never,
      getIndex: () => ({ get: () => ({ queued: true }) }) as never,
    });
    const stopped = await stopTool.execute("c2", { task_id: "sh_q1" }, undefined, undefined, makeFakeCtx());
    expect((stopped.content[0] as { text: string }).text).toBe("Task sh_q1 cancelled before it started.");
  });

  it("omits run_in_background from bash public schema and disables auto-backgrounding in focus mode", async () => {
    const waitCalls: number[] = [];
    const client = {
      ensureAvailable: async () => true,
      start: async () => ({ task_id: "sh_focus1", pid: 99, queued: false }),
      wait: async (_id: string, budgetMs: number) => {
        waitCalls.push(budgetMs);
        if (waitCalls.length === 1) return { done: false, exit_code: null, queued: true, queue_ms: 500 };
        return { done: true, exit_code: 0, queued: false, queue_ms: 500 };
      },
      output: async () => ({ chunk: "ok\n", next_cursor: 3, status: "completed", exit_code: 0, total_size: 3 }),
      stop: async () => ({ alreadyEnded: null }),
    };
    const marked: string[] = [];
    const bash = createBashOverride({
      getClient: () => client as never,
      config: { ...DEFAULT_CONFIG, foregroundBudgetMs: 20_000 },
      home: "/tmp/pf",
      sessionId: () => "sess",
      sessionEnv: () => ({}),
      trackTask: () => {},
      markNotifyOnExit: (id) => marked.push(id),
      getPolicy: () => ({ autoBackgroundBash: false, hostCanWake: true }),
      clock: makeClock(),
    });
    expect("run_in_background" in (bash.parameters.properties ?? {})).toBe(false);

    const res = await bash.execute("c1", { command: "echo ok" }, undefined, undefined, makeFakeCtx());
    expect(waitCalls.length).toBe(2);
    expect(waitCalls[0]).toBe(60_000); // NOT 20_000!
    expect(marked).toEqual([]);
    expect(res.structuredContent).toMatchObject({ exit_code: 0, output: "ok\n", queued_seconds: 0.5 });
  });
});

describe("Codemode thin adapter (§2) & script lease lifecycle (§3)", () => {
  it("validates tools.bash args strictly and rejects run_in_background and unknown keys", () => {
    expect(validateCodemodeBashArgs({ command: "echo hi" })).toEqual({ command: "echo hi" });
    expect(validateCodemodeBashArgs({ command: "echo hi", timeout: 10 })).toEqual({ command: "echo hi", timeout: 10 });
    expect(() => validateCodemodeBashArgs({ command: "echo hi", run_in_background: true })).toThrow(/run_in_background/);
    expect(() => validateCodemodeBashArgs({ command: "echo hi", bogus: 1 })).toThrow(/unknown field "bogus"/);
  });

  it("hides task_start and monitor from projected script tools and reshapes bash", () => {
    const tools = [
      { name: "bash", description: "old", parameters: { old: true }, promptGuidelines: ["old rule"] },
      { name: "task_start", description: "bg" },
      { name: "monitor", description: "mon" },
      { name: "read", description: "read file" },
    ];
    const projected = projectScriptTools(tools, "Bash 5.3 (non-interactive)");
    expect(projected.map((t) => t.name)).toEqual(["bash", "read"]);
    const bash = projected[0] as { description: string; promptGuidelines: string[]; outputSchema?: unknown };
    expect(bash.description).toContain("Bash 5.3 (non-interactive)");
    expect(bash.description).toContain("non-zero exit resolves with exit_code");
    expect(bash.promptGuidelines).toEqual([]);
    expect(bash.outputSchema).toBeTruthy();
    expect(BLOCKED_IN_CODEMODE.has("task_start")).toBe(true);
    expect(BLOCKED_IN_CODEMODE.has("monitor")).toBe(true);
  });

  it("resolves non-zero exit_code normally inside Codemode script calls and revokes lease on exit", async () => {
    const capturedStarts: Array<{ script_lease?: string }> = [];
    const revoked: string[] = [];
    const client = {
      isAvailable: () => true,
      ensureAvailable: async () => true,
      start: async (req: { script_lease?: string }) => {
        capturedStarts.push(req);
        return { task_id: "sh_cm1", pid: 77, queued: false };
      },
      wait: async () => ({ done: true, exit_code: 1, queued: false }),
      output: async () => ({ chunk: "FAILED\n", next_cursor: 7, status: "failed", exit_code: 1, total_size: 7 }),
      revokeScriptLease: async (leaseId: string) => {
        revoked.push(leaseId);
        return { cancelled_queued: 0, stopped_running: 0 };
      },
    };
    const tracker = new ScriptCallTracker();
    const handlers = new Map<string, Function>();
    let registeredCodemode: { execute: Function } | undefined;
    const fakePi = {
      registerTool: (def: { name: string; description?: string; parameters?: unknown; execute: Function }) => {
        if (def.name === "codemode") registeredCodemode = def;
      },
      getAllTools: () => [{ name: "bash" }, { name: "task_start" }, { name: "monitor" }],
      getActiveTools: () => ["bash", "task_start", "monitor"],
      on: (event: string, fn: Function) => { handlers.set(event, fn); },
    };

    const bash = createBashOverride({
      getClient: () => client as never,
      config: DEFAULT_CONFIG,
      home: "/tmp/pf",
      sessionId: () => "sess_1",
      sessionEnv: () => ({}),
      trackTask: () => {},
      markNotifyOnExit: () => { throw new Error("script bash must never markNotifyOnExit"); },
      getScriptLease: (id) => (id === "cm1/1" ? tracker.lookup("sess_1", "cm1")?.leaseId : undefined),
      clock: makeClock(),
    });

    const fakeFactory = () => (pi: typeof fakePi) => {
      pi.registerTool({
        name: "codemode",
        description: "base",
        parameters: {},
        execute: async (_id: string, _params: unknown, _sig: unknown, _upd: unknown, ctx: { tools: Array<{ name: string }> }) => {
          expect(ctx.tools.map((t) => t.name)).toEqual(["bash"]);
          // Simulate runtime guard check for monitor & bash run_in_background.
          const blockedMon = await handlers.get("tool_call")!({ toolName: "monitor", parentToolCallId: "cm1", input: {} });
          expect(blockedMon?.block).toBe(true);
          const blockedBg = await handlers.get("tool_call")!({ toolName: "bash", parentToolCallId: "cm1", input: { command: "ls", run_in_background: true } });
          expect(blockedBg?.block).toBe(true);

          // Valid script call with non-zero exit resolves with structuredContent.
          const res = await bash.execute("cm1/1", { command: "exit 1" }, undefined, undefined, makeFakeCtx());
          expect(res.structuredContent).toMatchObject({ exit_code: 1, output: "FAILED\n" });
          return res;
        },
      });
    };

    registerCodemodeAdapter(fakePi as never, {
      mode: "on",
      tracker,
      getSessionKey: () => "sess_1",
      getClient: () => client as never,
      factory: fakeFactory as never,
    });

    await registeredCodemode!.execute("cm1", { code: "" }, undefined, undefined, { tools: [{ name: "bash" }, { name: "task_start" }, { name: "monitor" }] });
    expect(capturedStarts[0]?.script_lease).toMatch(/^script_/);
    expect(revoked).toEqual([capturedStarts[0]?.script_lease]);
    // After exit, tracker entry is cleared.
    expect(tracker.lookup("sess_1", "cm1")).toBeUndefined();
  });

  it("revokes script lease even when the codemode call throws", async () => {
    const revoked: string[] = [];
    const client = {
      isAvailable: () => true,
      revokeScriptLease: async (id: string) => {
        revoked.push(id);
        return { cancelled_queued: 0, stopped_running: 1 };
      },
    };
    const tracker = new ScriptCallTracker();
    let registeredCodemode: { execute: Function } | undefined;
    const fakePi = {
      registerTool: (def: { name: string; description?: string; parameters?: unknown; execute: Function }) => {
        if (def.name === "codemode") registeredCodemode = def;
      },
      getAllTools: () => [],
      getActiveTools: () => [],
      on: vi.fn(),
    };
    const fakeFactory = () => (pi: typeof fakePi) => {
      pi.registerTool({
        name: "codemode",
        description: "base",
        parameters: {},
        execute: async () => { throw new Error("script boom"); },
      });
    };
    registerCodemodeAdapter(fakePi as never, {
      mode: "only",
      tracker,
      getSessionKey: () => "sess_x",
      getClient: () => client as never,
      factory: fakeFactory as never,
    });
    await expect(registeredCodemode!.execute("cm_err", { code: "" }, undefined, undefined, { tools: [] })).rejects.toThrow("script boom");
    expect(revoked).toHaveLength(1);
    expect(tracker.lookup("sess_x", "cm_err")).toBeUndefined();
  });
});

describe("shell dialect resolution (§1.1 & §3)", () => {
  it("resolves default shell and fails loudly on missing explicit shellPath", () => {
    const resolved = resolveSessionShell(undefined);
    expect(resolved.spec.path.length).toBeGreaterThan(0);
    expect(resolved.dialect).toContain("non-interactive");
    expect(() => resolveSessionShell("/nonexistent/pi-shell-xyz")).toThrow(/not executable/);
    expect(safeShellDialect("/nonexistent/pi-shell-xyz")).toContain("unavailable");
  });

  it("keeps prompts and PROMPT_SEGMENTS valid and populated", () => {
    expect(PROMPTS["guidelines.role.parent.orchestrate"]).toBeTruthy();
    expect(PROMPTS["guidelines.role.parent.focus"]).toBeTruthy();
    expect(PROMPTS["guidelines.role.parent.foreground"]).toBeTruthy();
    expect(PROMPTS["guidelines.role.child"]).toBeTruthy();
    expect(PROMPTS["guidelines.codemode.shell"]).toBeTruthy();
    expect(Object.keys(PROMPT_SEGMENTS).length).toBeGreaterThan(20);
    expect(PROMPT_SEGMENTS["result.sleep-block-advice"]).toBeTruthy();
  });

  it("uses foreground-only bare-sleep refusal inside codemode scripts and non-waking sessions", async () => {
    const client = {
      isAvailable: () => true,
      ensureAvailable: async () => true,
      start: vi.fn(),
    };
    const wakeBash = createBashOverride({
      getClient: () => client as never,
      config: DEFAULT_CONFIG,
      home: "/tmp/pf",
      sessionId: () => "sess",
      sessionEnv: () => ({}),
      trackTask: () => {},
      markNotifyOnExit: () => {},
      getPolicy: () => ({ autoBackgroundBash: true, hostCanWake: true }),
    });
    await expect(wakeBash.execute("c1", { command: "sleep 30" }, undefined, undefined, makeFakeCtx()))
      .rejects.toThrow(/task_start/);

    const fgBash = createBashOverride({
      getClient: () => client as never,
      config: DEFAULT_CONFIG,
      home: "/tmp/pf",
      sessionId: () => "sess",
      sessionEnv: () => ({}),
      trackTask: () => {},
      markNotifyOnExit: () => {},
      getPolicy: () => ({ autoBackgroundBash: false, hostCanWake: false }),
    });
    const fgErr = await fgBash.execute("c2", { command: "sleep 30" }, undefined, undefined, makeFakeCtx()).catch((e: Error) => e.message);
    expect(fgErr).toContain("Refusing to run a bare sleep/idle-loop command");
    expect(fgErr).not.toMatch(/monitor|task_start|background|wake/i);

    const scriptBash = createBashOverride({
      getClient: () => client as never,
      config: DEFAULT_CONFIG,
      home: "/tmp/pf",
      sessionId: () => "sess",
      sessionEnv: () => ({}),
      trackTask: () => {},
      markNotifyOnExit: () => {},
      getPolicy: () => ({ autoBackgroundBash: true, hostCanWake: true }),
      getScriptLease: (id) => (id === "cm/1" ? "script_lease_1" : undefined),
    });
    const scriptErr = await scriptBash.execute("cm/1", { command: "sleep 30" }, undefined, undefined, makeFakeCtx()).catch((e: Error) => e.message);
    expect(scriptErr).toContain("Refusing to run a bare sleep/idle-loop command");
    expect(scriptErr).not.toMatch(/monitor|task_start|background|wake/i);
  });

  it("tailors wait-guard refusals to orchestrate, focus, codemode scripts, and non-waking sessions", async () => {
    const setupGuard = (getContext: Parameters<typeof installWaitGuard>[1]["getContext"]) => {
      let handler: ((event: unknown) => Promise<{ block: boolean; reason: string } | undefined>) | undefined;
      installWaitGuard(
        { on: (_event: string, fn: typeof handler) => { handler = fn; } } as never,
        { enabled: true, getContext },
      );
      return (command: string, parentToolCallId?: string) =>
        handler!({ toolName: "bash", toolCallId: "t1", parentToolCallId, input: { command } });
    };

    const orchCall = setupGuard(() => ({ hostCanWake: true, autoBackgroundBash: true, isScriptCall: false }));
    expect((await orchCall("sleep 30"))?.reason).toMatch(/monitor.*persistent:true/i);
    expect((await orchCall("nohup ./run.sh &"))?.reason).toMatch(/moves a long command to the background/i);

    const focusCall = setupGuard(() => ({ hostCanWake: true, autoBackgroundBash: false, isScriptCall: false }));
    const focusDetach = (await focusCall("nohup ./run.sh &"))?.reason ?? "";
    expect(focusDetach).toMatch(/task_start/);
    expect(focusDetach).not.toMatch(/moves a long command to the background/i);

    const scriptCall = setupGuard(({ parentToolCallId }) => ({
      hostCanWake: true,
      autoBackgroundBash: true,
      isScriptCall: parentToolCallId === "cm_1",
    }));
    const scriptWait = (await scriptCall("sleep 30", "cm_1"))?.reason ?? "";
    const scriptDetach = (await scriptCall("nohup ./run.sh &", "cm_1"))?.reason ?? "";
    expect(scriptWait).not.toMatch(/monitor|task_start|background|wake/i);
    expect(scriptDetach).not.toMatch(/monitor|task_start|wake/i);
    expect(scriptDetach).toMatch(/not available in this context/i);

    const fgCall = setupGuard(() => ({ hostCanWake: false, autoBackgroundBash: false, isScriptCall: false }));
    expect((await fgCall("sleep 30"))?.reason).not.toMatch(/monitor|task_start|background|wake/i);
    expect((await fgCall("nohup ./run.sh &"))?.reason).not.toMatch(/monitor|task_start|wake/i);
  });

  it("D1: waits for terminal timeout when timeout <= foregroundBudgetMs and probes settled exits", async () => {
    const startCalls: Array<{ timeout_ms?: number | null }> = [];
    const waitBudgets: number[] = [];
    let pollCount = 0;
    const client = {
      isAvailable: () => true,
      ensureAvailable: async () => true,
      start: async (req: { timeout_ms?: number | null }) => {
        startCalls.push(req);
        return { task_id: "sh_d1", pid: 55, queued: false };
      },
      wait: async (_id: string, budgetMs: number) => {
        waitBudgets.push(budgetMs);
        pollCount += 1;
        // First wait expires at deadline while still running (kill in flight);
        // second returns terminal killed (null exit_code).
        if (pollCount === 1) return { done: false, exit_code: null, queued: false };
        return { done: true, exit_code: null, queued: false };
      },
      output: async () => ({ chunk: "partial", next_cursor: 7, status: "killed", exit_code: null, total_size: 7 }),
      list: async () => [{ task_id: "sh_d1", end_reason: "timeout", signal: "SIGKILL" }],
      stop: async () => ({ alreadyEnded: null }),
    };
    const marked: string[] = [];
    const clock = makeClock(1_000);
    const bash = createBashOverride({
      getClient: () => client as never,
      config: { ...DEFAULT_CONFIG, foregroundBudgetMs: 20_000 },
      home: "/tmp/pf",
      sessionId: () => "sess",
      sessionEnv: () => ({}),
      trackTask: () => {},
      markNotifyOnExit: (id) => marked.push(id),
      getPolicy: () => ({ autoBackgroundBash: true, hostCanWake: true }),
      clock,
    });
    await expect(bash.execute("c1", { command: "long-cmd", timeout: 20 }, undefined, undefined, makeFakeCtx()))
      .rejects.toThrow(/timed out/i);
    expect(startCalls[0]?.timeout_ms).toBe(20_000);
    expect(waitBudgets[0]).toBe(20_000); // foreground timeout loop, not auto-bg!
    expect(marked).toEqual([]);

    // Race recheck on auto-bg path: timeout > budget, wait returns done:false, probe shows completed.
    const raceClient = {
      isAvailable: () => true,
      ensureAvailable: async () => true,
      start: async () => ({ task_id: "sh_race", pid: 56, queued: false }),
      wait: async () => ({ done: false, exit_code: null, queued: false }),
      output: async () => ({ chunk: "finished-inline\n", next_cursor: 16, status: "completed", exit_code: 0, total_size: 16 }),
      stop: async () => ({ alreadyEnded: null }),
    };
    const raceBash = createBashOverride({
      getClient: () => raceClient as never,
      config: { ...DEFAULT_CONFIG, foregroundBudgetMs: 20_000 },
      home: "/tmp/pf",
      sessionId: () => "sess",
      sessionEnv: () => ({}),
      trackTask: () => {},
      markNotifyOnExit: (id) => marked.push(id),
      getPolicy: () => ({ autoBackgroundBash: true, hostCanWake: true }),
      clock,
    });
    const raceRes = await raceBash.execute("c2", { command: "cmd", timeout: 60 }, undefined, undefined, makeFakeCtx());
    expect((raceRes.content[0] as { text: string }).text).toContain("finished-inline");
    expect((raceRes.content[0] as { text: string }).text).not.toContain("continues in the background");
    expect(marked).toEqual([]);
  });

  it("D2: detects print/json CLI flags without false-positives on rpc, no-session, or quoted args", () => {
    expect(detectCanContinue(undefined, {}, ["node", "pi", "-p", "hi"])).toBe(false);
    expect(detectCanContinue(undefined, {}, ["node", "pi", "--print", "hi"])).toBe(false);
    expect(detectCanContinue(undefined, {}, ["node", "pi", "--mode", "print"])).toBe(false);
    expect(detectCanContinue(undefined, {}, ["node", "pi", "--mode=print"])).toBe(false);
    expect(detectCanContinue(undefined, {}, ["node", "pi", "--mode", "json"])).toBe(false);
    expect(detectCanContinue(undefined, {}, ["node", "pi", "--mode=json"])).toBe(false);
    expect(detectCanContinue(undefined, {}, ["node", "pi", "--mode", "rpc", "--no-session"])).toBe(true);
    expect(detectCanContinue(undefined, {}, ["node", "pi", "--model", "-p"])).toBe(true);
    expect(detectCanContinue(undefined, {}, ["node", "pi", "--", "-p"])).toBe(true);
    expect(detectCanContinue("print", {}, ["node", "pi"])).toBe(false);
    expect(detectCanContinue("interactive", {}, ["node", "pi", "-p"])).toBe(true);
  });

  it("D6: scrubs control/ANSI bytes, separates output from instruction with newline, marks truncation, and distinguishes errors", () => {
    const dir = mkdtempSync(join(tmpdir(), "pf-d6-"));
    try {
      expect(readPartialOutputSnippet(join(dir, "missing.output"))).toBe("No output captured yet.");
      const empty = join(dir, "empty.output");
      writeFileSync(empty, "");
      expect(readPartialOutputSnippet(empty)).toBe("No output captured yet.");

      const ws = join(dir, "ws.output");
      writeFileSync(ws, "   \n\t\r\n");
      expect(readPartialOutputSnippet(ws)).toBe("Output captured so far: (whitespace only).");

      // Directory instead of file triggers read error (EISDIR).
      expect(readPartialOutputSnippet(dir)).toBe("Captured output unavailable.");

      const ansi = join(dir, "ansi.output");
      writeFileSync(ansi, "\x1b[31mstep 1\x1b[0m\x00\r\nstep 2\n");
      const cleaned = readPartialOutputSnippet(ansi);
      expect(cleaned).toBe("Output captured so far:\nstep 1\nstep 2");
      expect(cleaned).not.toContain("\x1b");
      expect(cleaned).not.toContain("\x00");

      const longLine = join(dir, "long.output");
      writeFileSync(longLine, "x".repeat(450));
      const trunc = readPartialOutputSnippet(longLine);
      expect(trunc.startsWith("Output captured so far (truncated tail):\n")).toBe(true);
      expect(trunc.split("\n")[1]!.length).toBe(400);

      const multi = join(dir, "multi.output");
      writeFileSync(multi, "l1\nl2\nl3\nl4\nl5\nl6\n");
      expect(readPartialOutputSnippet(multi)).toBe("Output captured so far (truncated tail):\nl2\nl3\nl4\nl5\nl6");

      // Newline separates outputSoFar from instruction; queued receipt includes stop anchor.
      const notice = formatBackgroundNotice("sh_1", "cmd", "/x.output", {
        elapsedMs: 12_000,
        outputSoFar: "Output captured so far:\nstep 1",
      });
      expect(notice).toContain("after 12s.");
      expect(notice).toContain("step 1\nThe command is running normally");

      const queued = formatBackgroundNotice("sh_q", "cmd", "/x.output", { queued: true, elapsedMs: 7_000 });
      expect(queued).toContain("is queued after 7s ");
      expect(queued).toContain("end your turn right now with one brief plain-text status sentence (zero tool calls)");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it("D8: ManagerClient.wait does not overflow setTimeout for huge foreground budgets", async () => {
    const client = Object.create(ManagerClient.prototype) as unknown as {
      wait: ManagerClient["wait"];
      clock: ReturnType<typeof makeClock>;
      socket: { write: (b: unknown) => void };
      state: string;
      pending: Map<string, unknown>;
      queuedRequests: Set<unknown>;
      request: (msg: Record<string, unknown>, timeoutMs?: number) => Promise<Record<string, unknown>>;
    };
    const delays: number[] = [];
    client.clock = {
      ...makeClock(),
      setTimeout: (_cb: () => void, ms: number) => {
        delays.push(ms);
        return 1;
      },
    };
    client.socket = { write: () => {} };
    client.state = "connected";
    client.pending = new Map();
    client.queuedRequests = new Set();

    // Verify request skips overflowing timers and wait clamps <= 2_147_483_647.
    let capturedTimeout: number | undefined;
    const origRequest = client.request;
    client.request = async (_msg, timeoutMs) => {
      capturedTimeout = timeoutMs;
      return { done: true, exit_code: 0 };
    };
    await client.wait("sh_big", Number.MAX_SAFE_INTEGER);
    expect(capturedTimeout).toBe(2_147_483_647);

    // Calling real request() with > MAX_TIMER_DELAY_MS must not arm a 1ms overflowing timer.
    client.request = origRequest;
    const pendingPromise = client.request({ type: "wait", task_id: "sh_big", budget_ms: 100 }, Number.MAX_SAFE_INTEGER);
    expect(delays).toEqual([]);
    const first = [...client.pending.values()][0] as { resolve: (v: unknown) => void };
    first.resolve({ ok: true, done: true });
    await pendingPromise;
  });

  it("D9 & D10: codemode omits task_start when exposeTaskStart is false; child-bash rejects unknown fields", async () => {
    expect(() => validateCodemodeBashArgs({ command: "ls", run_in_background: true }, { exposeTaskStart: false }))
      .not.toThrow(/task_start/);
    expect(() => validateCodemodeBashArgs({ command: "ls", run_in_background: true }, { exposeTaskStart: true }))
      .toThrow(/task_start/);

    const handlers = new Map<string, Function>();
    let cmDef: { description: string; execute: Function } | undefined;
    const tracker = new ScriptCallTracker();
    const fakePi = {
      registerTool: (def: { name: string; description: string; execute: Function }) => {
        if (def.name === "codemode") cmDef = def;
      },
      getAllTools: () => [],
      getActiveTools: () => [],
      on: (event: string, fn: Function) => { handlers.set(event, fn); },
    };
    registerCodemodeAdapter(fakePi as never, {
      mode: "on",
      exposeTaskStart: false,
      tracker,
      getSessionKey: () => "s1",
      getClient: () => null,
      factory: (() => (pi: typeof fakePi) => {
        pi.registerTool({ name: "codemode", description: "base", execute: async () => ({}) });
      }) as never,
    });
    expect(cmDef?.description).not.toContain("task_start");
    tracker.enter("s1", "cm_call", "lease_1");
    const blocked = await handlers.get("tool_call")!({ toolName: "monitor", parentToolCallId: "cm_call", input: {} });
    expect(blocked.block).toBe(true);
    expect(blocked.reason).not.toContain("task_start");

    const childBash = createChildBashTool({
      getClient: () => null,
      home: "/tmp/pf",
      sessionId: () => "s1",
      sessionEnv: () => ({}),
      trackTask: () => {},
    });
    expect((childBash.parameters as { additionalProperties?: boolean }).additionalProperties).toBe(false);
  });

  it("D2 & D11 integration: index.ts strips print-mode tools and refreshes bash description on focus resume", async () => {
    const origArgv = process.argv;
    const origHome = process.env.PI_FAMULUS_HOME;
    const home = mkdtempSync(join(tmpdir(), "pf-idx-"));
    try {
      process.env.PI_FAMULUS_HOME = home;
      const makeMockPi = () => {
        const tools = new Map<string, { name: string; description: string; promptSnippet?: string }>();
        const handlers = new Map<string, Function[]>();
        let activeTools = ["bash", "task_start", "monitor"];
        const pi = {
          registerTool: (def: { name: string; description: string; promptSnippet?: string }) => { tools.set(def.name, def); },
          registerCommand: () => {},
          registerMessageRenderer: () => {},
          registerEntryRenderer: () => {},
          registerShortcut: () => {},
          appendEntry: () => {},
          sendMessage: () => {},
          getActiveTools: () => activeTools,
          setActiveTools: (next: string[]) => { activeTools = next; },
          getAllTools: () => [...tools.values()],
          getSettings: () => ({}),
          events: { emit: () => {}, on: () => () => {} },
          on: (ev: string, fn: Function) => {
            const list = handlers.get(ev) ?? [];
            list.push(fn);
            handlers.set(ev, list);
          },
        };
        return { pi, tools, handlers, getActive: () => activeTools };
      };

      // 1) Print flag at load time omits task_start and monitor immediately.
      process.argv = ["node", "pi", "-p", "hello"];
      const printHost = makeMockPi();
      famulusExtension(printHost.pi as never);
      expect(printHost.tools.has("task_start")).toBe(false);
      expect(printHost.tools.has("monitor")).toBe(false);
      expect(printHost.tools.get("bash")?.description).toContain("No automatic handoff");

      // 2) Normal argv, then session_start with ctx.mode="print" deactivates them & updates bash desc.
      process.argv = ["node", "pi"];
      const latePrint = makeMockPi();
      famulusExtension(latePrint.pi as never);
      expect(latePrint.tools.has("task_start")).toBe(true);
      expect(latePrint.tools.has("monitor")).toBe(true);
      for (const fn of latePrint.handlers.get("session_start") ?? []) {
        await fn({ reason: "startup" }, {
          cwd: home,
          hasUI: false,
          mode: "print",
          sessionManager: { getSessionId: () => "s_print", getSessionFile: () => undefined, getBranch: () => [] },
          isIdle: () => true,
          isProjectTrusted: () => true,
          modelRegistry: {},
          scopedModels: [],
        });
      }
      expect(latePrint.getActive()).toEqual(["bash"]);
      expect(latePrint.tools.get("bash")?.description).toContain("No automatic handoff");
      for (const fn of latePrint.handlers.get("session_shutdown") ?? []) await fn({ reason: "exit" }, {});

      // 3) Resuming a focus session updates bash description and <pi-famulus> section (D11).
      const focusHost = makeMockPi();
      famulusExtension(focusHost.pi as never);
      for (const fn of focusHost.handlers.get("session_start") ?? []) {
        await fn({ reason: "resume" }, {
          cwd: home,
          hasUI: false,
          mode: "interactive",
          sessionManager: {
            getSessionId: () => "s_focus",
            getSessionFile: () => undefined,
            getBranch: () => [{ type: "custom", customType: POLICY_ENTRY_TYPE, data: { workMode: "focus" } }],
          },
          isIdle: () => true,
          isProjectTrusted: () => true,
          modelRegistry: {},
          scopedModels: [],
        });
      }
      expect(focusHost.tools.get("bash")?.description).toContain("No automatic handoff");
      const promptOpts: { sections?: Record<string, string> } = {};
      for (const fn of focusHost.handlers.get("before_agent_start") ?? []) {
        await fn({ systemPromptOptions: promptOpts }, {});
      }
      expect(promptOpts.sections?.[BEHAVIOR_GUIDELINES_SECTION]).toContain("never moves to the background automatically");
      for (const fn of focusHost.handlers.get("session_shutdown") ?? []) await fn({ reason: "exit" }, {});
    } finally {
      process.argv = origArgv;
      if (origHome === undefined) delete process.env.PI_FAMULUS_HOME;
      else process.env.PI_FAMULUS_HOME = origHome;
      rmSync(home, { recursive: true, force: true });
    }
  });

  it("auto-bg abort stops task and forwards elapsedMs to receipt", async () => {
    const stopped: string[] = [];
    const client = {
      isAvailable: () => true,
      ensureAvailable: async () => true,
      start: async () => ({ task_id: "sh_ab", pid: 88, queued: false }),
      wait: async () => new Promise<never>(() => {}),
      stop: async (id: string) => {
        stopped.push(id);
        return { alreadyEnded: null };
      },
    };
    const ac = new AbortController();
    const bash = createBashOverride({
      getClient: () => client as never,
      config: { ...DEFAULT_CONFIG, foregroundBudgetMs: 20_000 },
      home: "/tmp/pf",
      sessionId: () => "sess",
      sessionEnv: () => ({}),
      trackTask: () => {},
      markNotifyOnExit: () => {},
      getPolicy: () => ({ autoBackgroundBash: true, hostCanWake: true }),
      clock: makeClock(10_000),
    });
    const p = bash.execute("c_ab", { command: "sleep-cmd" }, ac.signal, undefined, makeFakeCtx());
    ac.abort();
    await expect(p).rejects.toThrow(/aborted/i);
    expect(stopped).toEqual(["sh_ab"]);

    const clock = makeClock(10_000);
    const slowClient = {
      isAvailable: () => true,
      ensureAvailable: async () => true,
      start: async () => ({ task_id: "sh_el", pid: 89, queued: false }),
      wait: async () => {
        clock.advance(17_000);
        return { done: false, exit_code: null, queued: false };
      },
      output: async () => ({ chunk: "", next_cursor: 0, status: "running", exit_code: null, total_size: 0 }),
      stop: async () => ({ alreadyEnded: null }),
    };
    const slowBash = createBashOverride({
      getClient: () => slowClient as never,
      config: { ...DEFAULT_CONFIG, foregroundBudgetMs: 20_000 },
      home: "/tmp/pf",
      sessionId: () => "sess",
      sessionEnv: () => ({}),
      trackTask: () => {},
      markNotifyOnExit: () => {},
      getPolicy: () => ({ autoBackgroundBash: true, hostCanWake: true }),
      clock,
    });
    const res = await slowBash.execute("c_el", { command: "slow" }, undefined, undefined, makeFakeCtx());
    expect((res.content[0] as { text: string }).text).toContain("after 17s.");
  });
});
