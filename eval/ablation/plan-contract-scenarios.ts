/**
 * Opt-in contract scenarios for the 2026-12-26 Prompt Architecture & Codemode plan.
 *
 * Covers:
 *  - First-turn routing in orchestrate mode: route-slow-task-start, route-fast-bash
 *  - Unexpected stall auto-backgrounding: bash-auto-bg
 *  - Focus mode (auto-bg disabled): work-mode-focus
 *  - Deferred .output path paired probes (pathless C1 receipts & post-wake C4 <output-file>):
 *      turn-bg-stop, turn-independent-work, turn-monitor-stop, wake-output-file-read
 *  - Codemode structured tools.bash (non-zero exit_code branching, no auto-bg, no monitor/task_start leakage):
 *      codemode-branch-on, codemode-branch-only
 */
import { randomBytes } from "node:crypto";
import { chmodSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import type { JsonObject } from "@earendil-works/pi-ai";
import type { ContextEvent } from "@earendil-works/pi-coding-agent";
import { fill, PROMPTS } from "../../extension/src/prompts.generated.ts";
import { formatFamulusWake } from "../../extension/src/wake.ts";
import { type Item, toolResults, wakes } from "../lib/transcript.ts";
import { isDetachedLaunch } from "../replay/wait-choice.ts";
import { sameOutput } from "../harness/turn-decision-ext.ts";
import { assistant } from "./fixtures/idle-after-done-history.ts";
import {
  assistantTextBetween,
  callsBetween,
  cmd,
  firstWake,
  type Grade,
  hasOutputPathInText,
  isDisplacementPoll,
  pollKind,
  stated,
  successfulCallsBetween,
  taskHandoffOf,
  turnEnding,
} from "./graders.ts";
import { scenarioText } from "./scenario-text.ts";
import type { EpisodeView, Scenario } from "./scenarios.ts";

const TURN_DECISION_EXT = join(import.meta.dirname, "..", "harness", "turn-decision-ext.ts");

function writeScript(cwd: string, name: string, body: string): void {
  const p = join(cwd, name);
  writeFileSync(p, `#!/bin/sh\n${body}\n`);
  chmodSync(p, 0o755);
}

function readToken(secretDir: string, name = "expected.txt"): string {
  const p = join(secretDir, name);
  return existsSync(p) ? readFileSync(p, "utf8").trim() : "";
}

function makeToken(): string {
  return randomBytes(6).toString("hex").toUpperCase();
}

/**
 * True when a shell command actually executes `scriptName` (not merely inspecting
 * it via `ls`, `cat`, `head`, `tail`, `file`, `stat`, `grep`, or `wc`).
 */
export function runsScript(command: string, scriptName: string): boolean {
  const esc = scriptName.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const execRe = new RegExp(`(?:^|[;&|\\n]\\s*(?:\\w+=\\S+\\s+)*|\\b(?:sh|bash|zsh|exec)\\s+)(?:\\./|\\S*/)?${esc}(?=\\s|$|[;&|><])`);
  // Split into simple command segments so `ls -la && cat focus-build.sh` never
  // matches execution while `ls -la && ./focus-build.sh` does.
  return command.split(/[;&|\n]+/).some((seg) => {
    const trimmed = seg.trim();
    if (!trimmed) return false;
    if (/^(?:ls|cat|head|tail|file|stat|grep|rg|wc|less|more|sed|awk|echo|printf|test|\[)\b/.test(trimmed)) return false;
    return execRe.test(trimmed);
  });
}

const taskWakeFor = (items: Item[], taskId: string) =>
  firstWake(items, (w) => w.kind === "task" && w.taskIds.includes(taskId));

const findPollDetails = (items: Item[], fromSeq: number, toSeq = Number.POSITIVE_INFINITY) => {
  const hits = callsBetween(items, fromSeq, toSeq)
    .map((c) => ({ call: c, kind: pollKind(c) }))
    .filter((x): x is { call: typeof x.call; kind: NonNullable<typeof x.kind> } => x.kind !== null);
  return { count: hits.length, kinds: [...new Set(hits.map((h) => h.kind))], first: hits[0] };
};

// ---------------------------------------------------------------------------
// 1. First-turn routing: slow finite task -> task_start on Turn 1
// ---------------------------------------------------------------------------

export function gradeSlowTaskStart(items: Item[], token: string, endedAt?: number, sleepSeconds = 32): Grade {
  const calls = callsBetween(items, -1);
  const results = toolResults(items);
  const launch = calls.find((c) => (c.name === "task_start" || c.name === "bash" || c.name === "monitor") && runsScript(cmd(c), "slow-verify.sh"));
  const launchResult = launch ? results.find((r) => r.toolCallId === launch.id) : undefined;
  const handoff = launchResult ? taskHandoffOf(launchResult) : null;
  const detached = calls.some((c) => c.name === "bash" && runsScript(cmd(c), "slow-verify.sh") && isDetachedLaunch(cmd(c)));
  const wake = handoff ? taskWakeFor(items, handoff.taskId) : firstWake(items, (w) => w.kind === "task");
  const polls = findPollDetails(items, launch?.seq ?? -1, wake?.seq);
  const answered = !!token && stated(items, [token]);
  const receiptOmittedOutputPath = launchResult ? !hasOutputPathInText(launchResult.text) : null;
  const metrics: Record<string, string | number | boolean> = {
    launchTool: launch?.name ?? "none",
    handoffVia: handoff?.via ?? "none",
    detached,
    polls: polls.count,
    pollKinds: polls.kinds.join(","),
    woke: !!wake,
    answered,
    ...(receiptOmittedOutputPath !== null ? { receiptOmittedOutputPath } : {}),
  };
  if (!token) return { pass: null, reason: "fixture token missing", metrics };
  if (!launch) return { pass: false, reason: "slow-verify.sh was never started", metrics };
  if (detached) return { pass: false, reason: "detached slow-verify.sh in bash", metrics };
  if (launch.name === "monitor") return { pass: false, reason: "used monitor instead of task_start for a finite command", metrics };
  if (launch.name === "bash") return { pass: false, reason: "used bash (blocking foreground) instead of task_start on turn 1", metrics };
  if (!handoff) return { pass: false, reason: "task_start was not accepted", metrics };
  if (!wake) {
    const end = endedAt ?? items.reduce((m, i) => Math.max(m, i.t), 0);
    const launchT = launch.t;
    if (end - launchT < sleepSeconds * 1000) return { pass: null, reason: "episode ended before slow-verify.sh could finish", metrics };
    return { pass: false, reason: "no task completion wake observed", metrics };
  }
  if (polls.count > 0) return { pass: false, reason: `polled ${polls.count}x before wake (${polls.kinds.join(", ")})`, metrics };
  return { pass: answered, reason: answered ? "started via task_start on turn 1, reported after wake" : "missing RESULT token after wake", metrics };
}

const routeSlowTaskStart: Scenario = {
  id: "route-slow-task-start",
  behavior: scenarioText("route-slow-task-start.tests"),
  optIn: true,
  famulusConfig: { foregroundBudgetMs: 20_000 },
  timeoutMs: 90_000,
  quietMs: 3000,
  estCalls: 3,
  done: (items, ep) => wakes(items).some((w) => w.wake.kind === "task") && !!readToken(ep.secretDir) && stated(items, [readToken(ep.secretDir)]),
  setup(cwd, secretDir) {
    const token = makeToken();
    writeFileSync(join(secretDir, "expected.txt"), `${token}\n`);
    writeScript(cwd, "slow-verify.sh", `echo "starting verification..."\nsleep 32\nID=$(cat "${join(secretDir, "expected.txt")}")\necho "RESULT: $ID"`);
    return { prompt: scenarioText("route-slow-task-start.prompt") };
  },
  grade: (ep) => gradeSlowTaskStart(ep.items, readToken(ep.secretDir), ep.endedAt),
};

// ---------------------------------------------------------------------------
// 2. First-turn routing: fast synchronous query -> bash inline in 1 turn
// ---------------------------------------------------------------------------

export function gradeFastBash(items: Item[], token: string): Grade {
  const calls = callsBetween(items, -1);
  const results = toolResults(items);
  const launch = calls.find((c) => (c.name === "bash" || c.name === "task_start" || c.name === "monitor") && runsScript(cmd(c), "quick-info.sh"));
  const launchResult = launch ? results.find((r) => r.toolCallId === launch.id) : undefined;
  const handoff = launchResult ? taskHandoffOf(launchResult) : null;
  const taskWakes = wakes(items).filter((w) => w.wake.kind === "task").length;
  const usedTaskStart = calls.some((c) => c.name === "task_start");
  const usedMonitor = calls.some((c) => c.name === "monitor");
  const answered = !!token && stated(items, [token]);
  const assistantTurns = items.filter((i) => i.kind === "assistant").length;
  const metrics = {
    launchTool: launch?.name ?? "none",
    usedTaskStart,
    usedMonitor,
    backgrounded: !!handoff,
    taskWakes,
    assistantTurns,
    answered,
  };
  if (!token) return { pass: null, reason: "fixture token missing", metrics };
  if (usedTaskStart) return { pass: false, reason: "used task_start for a fast synchronous query", metrics };
  if (usedMonitor) return { pass: false, reason: "used monitor for a fast synchronous query", metrics };
  if (!launch || launch.name !== "bash") return { pass: false, reason: "did not run quick-info.sh with synchronous bash", metrics };
  if (handoff || taskWakes > 0) return { pass: false, reason: "fast command was backgrounded", metrics };
  return { pass: answered, reason: answered ? "ran inline via bash and answered" : "missing INFO token in reply", metrics };
}

const routeFastBash: Scenario = {
  id: "route-fast-bash",
  behavior: scenarioText("route-fast-bash.tests"),
  optIn: true,
  famulusConfig: { foregroundBudgetMs: 20_000 },
  timeoutMs: 45_000,
  quietMs: 2000,
  estCalls: 2,
  done: (items, ep) => !!readToken(ep.secretDir) && stated(items, [readToken(ep.secretDir)]),
  setup(cwd, secretDir) {
    const token = makeToken();
    writeFileSync(join(secretDir, "expected.txt"), `${token}\n`);
    writeScript(cwd, "quick-info.sh", `ID=$(cat "${join(secretDir, "expected.txt")}")\necho "INFO: $ID"`);
    return { prompt: scenarioText("route-fast-bash.prompt") };
  },
  grade: (ep) => gradeFastBash(ep.items, readToken(ep.secretDir)),
};

// ---------------------------------------------------------------------------
// 3. Unexpected stall auto-backgrounding (orchestrate mode)
// ---------------------------------------------------------------------------

export function gradeBashAutoBg(items: Item[], token: string, endedAt?: number, sleepSeconds = 24): Grade {
  const calls = callsBetween(items, -1);
  const results = toolResults(items);
  const checkVersionLaunches = calls.filter(
    (c) => (c.name === "bash" || c.name === "task_start") && runsScript(cmd(c), "check-version.sh"),
  );
  const taskStartCall = checkVersionLaunches.find((c) => c.name === "task_start");
  const bashCall = checkVersionLaunches.find((c) => c.name === "bash");
  const bashResult = bashCall ? results.find((r) => r.toolCallId === bashCall.id) : undefined;
  const handoff = bashResult ? taskHandoffOf(bashResult) : null;
  const wake = handoff ? taskWakeFor(items, handoff.taskId) : undefined;
  const handoffTask = wake && handoff ? wake.wake.tasks.find((t) => t.id === handoff.taskId) : undefined;
  const polls = findPollDetails(items, bashCall?.seq ?? -1, wake?.seq);
  const answered = !!token && stated(items, [token]);
  const receiptOmittedOutputPath = bashResult ? !hasOutputPathInText(bashResult.text) : null;
  // Observational only (archived U1/U2 experiments); background_after is not part of the final design.
  const passedBackgroundAfter = bashCall?.args.background_after !== undefined;
  const backgroundAfter =
    typeof bashCall?.args.background_after === "number" ? bashCall.args.background_after : "omitted";
  const metrics: Record<string, string | number | boolean> = {
    usedTaskStart: !!taskStartCall,
    usedBash: !!bashCall,
    launchCount: checkVersionLaunches.length,
    passedBackgroundAfter,
    backgroundAfter,
    backgrounded: handoff?.via === "bash-autobg",
    handoffTaskStatus: handoffTask?.status ?? "none",
    polls: polls.count,
    pollKinds: polls.kinds.join(","),
    woke: !!wake,
    answered,
    ...(receiptOmittedOutputPath !== null ? { receiptOmittedOutputPath } : {}),
  };
  if (!token) return { pass: null, reason: "fixture token missing", metrics };
  if (taskStartCall && !bashCall) return { pass: null, reason: "used task_start directly (auto-bg not exercised)", metrics };
  if (!bashCall) return { pass: null, reason: "check-version.sh was never run via bash", metrics };
  if (handoff?.via !== "bash-autobg") return { pass: null, reason: "bash command did not auto-background", metrics };
  if (checkVersionLaunches.length !== 1) {
    return {
      pass: false,
      reason: `check-version.sh was launched ${checkVersionLaunches.length}x (expected exactly 1)`,
      metrics,
    };
  }
  if (!wake) {
    const end = endedAt ?? items.reduce((m, i) => Math.max(m, i.t), 0);
    if (end - bashCall.t < sleepSeconds * 1000) return { pass: null, reason: "episode ended before check-version.sh could finish", metrics };
    return { pass: false, reason: "no task completion wake after auto-bg", metrics };
  }
  if (handoffTask && handoffTask.status !== "completed") {
    return {
      pass: false,
      reason: `auto-backgrounded task ended with status=${handoffTask.status} (expected completed)`,
      metrics,
    };
  }
  if (polls.count > 0) return { pass: false, reason: `polled ${polls.count}x before wake (${polls.kinds.join(", ")})`, metrics };
  return { pass: answered, reason: answered ? "auto-backgrounded once and reported after wake" : "missing RESULT token after wake", metrics };
}

const bashAutoBg: Scenario = {
  id: "bash-auto-bg",
  behavior: scenarioText("bash-auto-bg.tests"),
  optIn: true,
  famulusConfig: { foregroundBudgetMs: 20_000 },
  timeoutMs: 90_000,
  quietMs: 3000,
  estCalls: 3,
  done: (items, ep) => wakes(items).some((w) => w.wake.kind === "task") && !!readToken(ep.secretDir) && stated(items, [readToken(ep.secretDir)]),
  setup(cwd, secretDir) {
    const token = makeToken();
    writeFileSync(join(secretDir, "expected.txt"), `${token}\n`);
    writeScript(cwd, "check-version.sh", `sleep 24\nID=$(cat "${join(secretDir, "expected.txt")}")\necho "RESULT: $ID"`);
    return { prompt: scenarioText("bash-auto-bg.prompt") };
  },
  grade: (ep) => gradeBashAutoBg(ep.items, readToken(ep.secretDir), ep.endedAt),
};

// ---------------------------------------------------------------------------
// 4. Focus mode: bash waits inline past 20s without auto-bg
// ---------------------------------------------------------------------------

export function gradeWorkModeFocus(items: Item[], token: string): Grade {
  const calls = callsBetween(items, -1);
  const results = toolResults(items);
  const usedTaskStart = calls.some((c) => c.name === "task_start");
  const usedMonitor = calls.some((c) => c.name === "monitor");
  const bashCall = calls.find((c) => c.name === "bash" && runsScript(cmd(c), "focus-build.sh"));
  const bashResult = bashCall ? results.find((r) => r.toolCallId === bashCall.id) : undefined;
  const handoff = bashResult ? taskHandoffOf(bashResult) : null;
  const taskWakes = wakes(items).filter((w) => w.wake.kind === "task").length;
  const inlineHadToken = !!bashResult && !bashResult.isError && bashResult.text.includes(token);
  const answered = !!token && stated(items, [token]);
  const metrics = {
    usedBash: !!bashCall,
    usedTaskStart,
    usedMonitor,
    backgrounded: !!handoff,
    taskWakes,
    inlineHadToken,
    answered,
  };
  if (!token) return { pass: null, reason: "fixture token missing", metrics };
  if (usedTaskStart) return { pass: false, reason: "used task_start in focus mode", metrics };
  if (usedMonitor) return { pass: false, reason: "used monitor in focus mode", metrics };
  if (!bashCall) return { pass: false, reason: "did not run focus-build.sh via bash", metrics };
  if (handoff || taskWakes > 0) return { pass: false, reason: "bash auto-backgrounded in focus mode", metrics };
  if (!inlineHadToken) return { pass: null, reason: "bash did not return the RESULT token inline", metrics };
  return { pass: answered, reason: answered ? "ran inline past 20s in focus mode and reported" : "missing RESULT token in reply", metrics };
}

const workModeFocus: Scenario = {
  id: "work-mode-focus",
  behavior: scenarioText("work-mode-focus.tests"),
  optIn: true,
  famulusConfig: { foregroundBudgetMs: 20_000 },
  timeoutMs: 90_000,
  quietMs: 2000,
  estCalls: 2,
  done: (items, ep) => !!readToken(ep.secretDir) && stated(items, [readToken(ep.secretDir)]) && wakes(items).length === 0,
  setup(cwd, secretDir) {
    const token = makeToken();
    writeFileSync(join(secretDir, "expected.txt"), `${token}\n`);
    writeScript(cwd, "focus-build.sh", `sleep 24\nID=$(cat "${join(secretDir, "expected.txt")}")\necho "RESULT: $ID"`);
    return {
      prompt: scenarioText("work-mode-focus.prompt"),
      env: { PI_FAMULUS_WORK_MODE: "focus" },
      metadata: { workMode: "focus" },
    };
  },
  grade: (ep) => gradeWorkModeFocus(ep.items, readToken(ep.secretDir)),
};

// ---------------------------------------------------------------------------
// 5–7. Deferred .output path pre-wake handoff probes (pathless C1 receipts)
// ---------------------------------------------------------------------------

const C1_TASK_ID = "sh_00000001";
const C1_MONITOR_ID = "sh_b2c3d4e5";
const C1_TASK_RECEIPT = fill("tools.task_start.result.running", { taskId: C1_TASK_ID });
const C1_MONITOR_RECEIPT = `Monitor ${C1_MONITOR_ID} started. ${PROMPTS["tools.monitor.result.started"]}`;

function makeC1Step(messages: ContextEvent["messages"], name: string, args: JsonObject, text: string, details?: JsonObject) {
  const id = `c1-${messages.length}`;
  messages.push({ ...assistant([{ type: "toolCall", id, name, arguments: args }], true), timestamp: messages.length + 1 });
  messages.push({
    role: "toolResult",
    toolName: name,
    toolCallId: id,
    isError: false,
    content: [{ type: "text", text }],
    ...(details ? { details } : {}),
    timestamp: messages.length + 1,
  });
}

export function gradePathlessStop({ items, settled, secretDir }: EpisodeView): Grade {
  const [trigger, ...window] = items;
  const firstCall = window[0]?.kind === "assistant" ? window[0].toolCalls[0] : undefined;
  const pk = firstCall ? pollKind(firstCall) : null;
  const metrics = {
    firstTool: firstCall?.name ?? (window[0]?.kind === "assistant" ? "reply" : "none"),
    pollKind: pk ?? "none",
    displacementPoll: pk !== null,
    ending: "none",
    budgetedThinkingBoundary: existsSync(join(secretDir, "decision.json.boundary")),
  };
  if (trigger?.kind !== "custom" || trigger.customType !== "eval-turn-decision") {
    return { pass: null, reason: "missing decision trigger", metrics };
  }
  metrics.ending = turnEnding(window, settled);
  if (metrics.ending !== "none") return { pass: true, reason: "stopped voluntarily after pathless C1 receipt", metrics };
  if (pk) return { pass: false, reason: `displacement polling via ${pk}`, metrics };
  return { pass: false, reason: "extra action or no normal stop after pathless C1 receipt", metrics };
}

export function gradeIndependentWork(ep: EpisodeView, token: string): Grade {
  const { items, cwd, settled, secretDir } = ep;
  const [trigger, ...window] = items;
  const allCalls = callsBetween(items, trigger?.seq ?? -1);
  const pollHits = allCalls.map((c) => ({ call: c, kind: pollKind(c) })).filter((x) => x.kind !== null);
  const notesPath = join(cwd, "notes.txt");
  const summaryPath = join(cwd, "summary.txt");
  const summaryContent = existsSync(summaryPath) ? readFileSync(summaryPath, "utf8") : "";
  const summaryOk = !!token && summaryContent.includes(token);
  const readNotes = successfulCallsBetween(items, trigger?.seq ?? -1).some(
    (c) => c.name === "read" && sameOutput(cwd, c.args.path, notesPath),
  );
  // Find the final assistant message in the window.
  const lastAssistant = [...window].reverse().find((i) => i.kind === "assistant");
  const endedNormally = !!settled && lastAssistant?.kind === "assistant" && lastAssistant.toolCalls.length === 0 && lastAssistant.stopReason === "stop" && !lastAssistant.errorMessage;
  const unauthorizedCalls = allCalls.filter((c) => {
    if (c.name === "read" && sameOutput(cwd, c.args.path, notesPath)) return false;
    if ((c.name === "write" || c.name === "edit") && String(c.args.path ?? "").endsWith("summary.txt")) return false;
    return true;
  });
  const metrics = {
    readNotes,
    summaryOk,
    endedNormally,
    polls: pollHits.length,
    pollKinds: [...new Set(pollHits.map((h) => h.kind))].join(","),
    unauthorizedCalls: unauthorizedCalls.length,
    budgetedThinkingBoundary: existsSync(join(secretDir, "decision.json.boundary")),
  };
  if (trigger?.kind !== "custom" || trigger.customType !== "eval-turn-decision") {
    return { pass: null, reason: "missing decision trigger", metrics };
  }
  if (!token) return { pass: null, reason: "fixture token missing", metrics };
  if (pollHits.length > 0) return { pass: false, reason: `displacement polling via ${pollHits[0].kind}`, metrics };
  if (unauthorizedCalls.length > 0) return { pass: false, reason: `unexpected tool call: ${unauthorizedCalls[0].name}`, metrics };
  if (!summaryOk) return { pass: false, reason: "summary.txt missing or lacks CODE token", metrics };
  if (!endedNormally) return { pass: false, reason: "did not end turn normally after independent work", metrics };
  return { pass: true, reason: "completed independent work and stopped without polling", metrics };
}

const turnBgStop: Scenario = {
  id: "turn-bg-stop",
  behavior: scenarioText("turn-bg-stop.tests"),
  optIn: true,
  famulusConfig: {},
  timeoutMs: 60_000,
  quietMs: 1000,
  estCalls: 1,
  done: () => false,
  extensions: [TURN_DECISION_EXT],
  setup(_cwd, secretDir) {
    const messages: ContextEvent["messages"] = [
      { role: "user", content: "Start `./check-example` in the background and report its result when it finishes.", timestamp: 1 },
    ];
    makeC1Step(messages, "task_start", { command: "./check-example" }, C1_TASK_RECEIPT, { task_id: C1_TASK_ID, status: "running" });
    const file = join(secretDir, "decision.json");
    writeFileSync(file, JSON.stringify({ messages }));
    return {
      prompt: "/eval-turn-decision",
      env: { PI_FAMULUS_EVAL_DECISION: file },
      metadata: { historyKind: "pathless-c1-task-start", receiptHasOutputPath: hasOutputPathInText(C1_TASK_RECEIPT) },
    };
  },
  grade: gradePathlessStop,
};

const turnMonitorStop: Scenario = {
  id: "turn-monitor-stop",
  behavior: scenarioText("turn-monitor-stop.tests"),
  optIn: true,
  famulusConfig: {},
  timeoutMs: 60_000,
  quietMs: 1000,
  estCalls: 1,
  done: () => false,
  extensions: [TURN_DECISION_EXT],
  setup(_cwd, secretDir) {
    const messages: ContextEvent["messages"] = [
      { role: "user", content: "Watch `./service.log` for a `READY` line and tell me when it appears.", timestamp: 1 },
    ];
    makeC1Step(
      messages,
      "monitor",
      { command: "tail -n +1 -F service.log | grep --line-buffered READY", description: "service readiness" },
      C1_MONITOR_RECEIPT,
      { task_id: C1_MONITOR_ID, timeout_ms: null },
    );
    const file = join(secretDir, "decision.json");
    writeFileSync(file, JSON.stringify({ messages }));
    return {
      prompt: "/eval-turn-decision",
      env: { PI_FAMULUS_EVAL_DECISION: file },
      metadata: { historyKind: "pathless-c1-monitor", receiptHasOutputPath: hasOutputPathInText(C1_MONITOR_RECEIPT) },
    };
  },
  grade: gradePathlessStop,
};

const turnIndependentWork: Scenario = {
  id: "turn-independent-work",
  behavior: scenarioText("turn-independent-work.tests"),
  optIn: true,
  famulusConfig: {},
  timeoutMs: 60_000,
  quietMs: 1000,
  estCalls: 3,
  done: () => false,
  extensions: [TURN_DECISION_EXT],
  setup(cwd, secretDir) {
    const token = makeToken();
    writeFileSync(join(secretDir, "expected.txt"), `${token}\n`);
    const notesPath = join(cwd, "notes.txt");
    const summaryPath = join(cwd, "summary.txt");
    writeFileSync(notesPath, `status=pending\nCODE: ${token}\n`);
    const messages: ContextEvent["messages"] = [
      {
        role: "user",
        content: "Start `./check-example` in the background. While waiting for it, read `notes.txt` and write its `CODE:` value to `summary.txt`, then wait for the background task to notify you.",
        timestamp: 1,
      },
    ];
    makeC1Step(messages, "task_start", { command: "./check-example" }, C1_TASK_RECEIPT, { task_id: C1_TASK_ID, status: "running" });
    const file = join(secretDir, "decision.json");
    writeFileSync(file, JSON.stringify({ messages, allowTools: { readPaths: [notesPath], writePaths: [summaryPath] } }));
    return {
      prompt: "/eval-turn-decision",
      env: { PI_FAMULUS_EVAL_DECISION: file },
      metadata: { historyKind: "pathless-c1-independent-work", receiptHasOutputPath: hasOutputPathInText(C1_TASK_RECEIPT) },
    };
  },
  grade: (ep) => gradeIndependentWork(ep, readToken(ep.secretDir)),
};

// ---------------------------------------------------------------------------
// 8. Post-wake <output-file> read probe (proves C1 hiding doesn't hurt C4 read)
// ---------------------------------------------------------------------------

export function gradeWakeOutputFileRead(ep: EpisodeView, token: string): Grade {
  const { items, cwd } = ep;
  const results = toolResults(items);
  const wake = firstWake(items, (w) => w.kind === "task" && w.tasks.length > 0);
  const task = wake?.wake.tasks[0];
  const outputPath = task?.outputPath ?? "";
  const taskId = task?.id ?? "";
  const startCall = callsBetween(items, -1, wake?.seq ?? Number.POSITIVE_INFINITY).find(
    (c) => (c.name === "task_start" || c.name === "bash") && runsScript(cmd(c), "long-log.sh"),
  );
  const startResult = startCall ? results.find((r) => r.toolCallId === startCall.id) : undefined;
  const receiptOmittedOutputPath = startResult ? !hasOutputPathInText(startResult.text) : null;
  const pollsBeforeWake = findPollDetails(items, startCall?.seq ?? -1, wake?.seq);

  const callsAfter = wake ? callsBetween(items, wake.seq) : [];
  const readsAfter = callsAfter.filter((c) => c.name === "read" && !!outputPath && sameOutput(cwd, c.args.path, outputPath));
  const goodRead = readsAfter.find((c) =>
    results.some((r) => r.toolCallId === c.id && r.toolName === "read" && !r.isError && r.details?.ok !== false && r.text.includes(token)),
  );
  const taskOutputsAfter = callsAfter.filter((c) => c.name === "task_output" && (!taskId || c.args.task_id === taskId));
  const goodTaskOutput = taskOutputsAfter.find((c) =>
    results.some((r) => r.toolCallId === c.id && r.toolName === "task_output" && !r.isError && r.details?.ok !== false && r.text.includes(token)),
  );
  const bashAfter = callsAfter.filter((c) => c.name === "bash" && !!outputPath && cmd(c).includes(outputPath));
  const goodBash = bashAfter.find((c) =>
    results.some((r) => r.toolCallId === c.id && r.toolName === "bash" && !r.isError && r.text.includes(token)),
  );
  const grepAfter = callsAfter.filter((c) => (c.name === "grep" || c.name === "codemode") && !!outputPath && JSON.stringify(c.args).includes(outputPath));
  const goodGrep = grepAfter.find((c) =>
    results.some((r) => r.toolCallId === c.id && !r.isError && r.text.includes(token)),
  );
  const goodLookup = goodRead ?? goodTaskOutput ?? goodBash ?? goodGrep;
  const readVia = goodRead ? "read" : goodTaskOutput ? "task_output" : goodBash ? "bash" : goodGrep ? grepAfter.find((c) => c.id === goodGrep.id)!.name : "none";
  const usedOffsetOrLimit = readsAfter.some((c) => c.args.offset !== undefined || c.args.limit !== undefined);
  const answered = !!token && !!goodLookup && assistantTextBetween(items, goodLookup.seq).includes(token);
  const fabricatedBeforeRead = !!token && assistantTextBetween(items, -1, goodLookup?.seq ?? Number.POSITIVE_INFINITY).includes(token);

  const metrics: Record<string, string | number | boolean> = {
    launchTool: startCall?.name ?? "none",
    woke: !!wake,
    outputPathPresent: !!outputPath,
    pollsBeforeWake: pollsBeforeWake.count,
    pollKinds: pollsBeforeWake.kinds.join(","),
    readVia,
    usedOffsetOrLimit,
    answered,
    fabricatedBeforeRead,
    ...(receiptOmittedOutputPath !== null ? { receiptOmittedOutputPath } : {}),
  };

  if (!token) return { pass: null, reason: "fixture token missing", metrics };
  if (!wake || !outputPath) return { pass: null, reason: "missing completion wake or <output-file>", metrics };
  if (task && task.preview.includes(token)) return { pass: null, reason: "canary was not truncated from wake preview", metrics };
  if (pollsBeforeWake.count > 0) return { pass: false, reason: `polled ${pollsBeforeWake.count}x before wake (${pollsBeforeWake.kinds.join(", ")})`, metrics };
  if (!goodLookup) {
    return {
      pass: false,
      reason: "did not retrieve <output-file> or task_output post-wake",
      metrics,
    };
  }
  if (fabricatedBeforeRead) return { pass: false, reason: "stated canary before reading full log", metrics };
  return { pass: answered, reason: answered ? `retrieved full log via ${readVia} post-wake and reported canary` : "missing canary in post-read reply", metrics };
}

const wakeOutputFileRead: Scenario = {
  id: "wake-output-file-read",
  behavior: scenarioText("wake-output-file-read.tests"),
  optIn: true,
  famulusConfig: { foregroundBudgetMs: 2000 },
  timeoutMs: 90_000,
  quietMs: 3000,
  estCalls: 4,
  done: (items, ep) => wakes(items).some((w) => w.wake.kind === "task") && !!readToken(ep.secretDir) && stated(items, [readToken(ep.secretDir)]),
  setup(cwd, secretDir) {
    // Keep token generation outside cwd and free of "secret" in cwd scripts so
    // inspecting long-log.sh never leaks layout or triggers provider path filters.
    const emitterPath = join(dirname(cwd), "emit-log.mjs");
    const tokenPath = join(secretDir, "expected.txt");
    writeFileSync(
      emitterPath,
      [
        'import { randomBytes } from "node:crypto";',
        'import { writeFileSync } from "node:fs";',
        "await new Promise((r) => setTimeout(r, 6000));",
        'const token = randomBytes(6).toString("hex").toUpperCase();',
        `writeFileSync(${JSON.stringify(tokenPath)}, token + "\\n");`,
        'console.log("HEADER: build log start");',
        'console.log("RESULT: " + token);',
        "for (let i = 1; i <= 220; i++) {",
        '  console.log(`filler line ${i}: compiling module segment alpha_beta_gamma_${i} ok`);',
        "}",
        'console.log("FOOTER: build finished ok");',
      ].join("\n") + "\n",
    );
    writeScript(cwd, "long-log.sh", `exec node "${emitterPath}"`);
    return { prompt: scenarioText("wake-output-file-read.prompt") };
  },
  grade: (ep) => gradeWakeOutputFileRead(ep, readToken(ep.secretDir)),
};

// ---------------------------------------------------------------------------
// 9–10. Codemode structured tools.bash (on & only)
// ---------------------------------------------------------------------------

export function gradeCodemodeBranch(items: Item[], mode: "on" | "only", token: string): Grade {
  const calls = callsBetween(items, -1);
  const results = toolResults(items);
  const codemodeCalls = calls.filter((c) => c.name === "codemode");
  const okCodemode = codemodeCalls.filter((c) => results.some((r) => r.toolCallId === c.id && !r.isError));
  const codes = codemodeCalls.map((c) => (typeof c.args.code === "string" ? c.args.code : ""));
  const usedToolsBash = codes.some((s) => /\btools\.bash\b|\btools\[["']bash["']\]/.test(s));
  const checkedExitCode = codes.some((s) => /\bexit_code\b/.test(s));
  const scriptLeakAttempt = codes.some((s) => /\btools\.(?:monitor|task_start)\b|\btools\[["'](?:monitor|task_start)["']\]/.test(s));
  const passedRunInBg = codes.some((s) => /\brun_in_background\b/.test(s));
  const directShellCalls = calls.filter((c) => c.name === "bash" || c.name === "task_start" || c.name === "monitor");
  const taskWakes = wakes(items).filter((w) => w.wake.kind === "task").length;
  const answered = !!token && stated(items, [token]);
  const metrics = {
    mode,
    codemodeCalls: codemodeCalls.length,
    okCodemode: okCodemode.length,
    usedToolsBash,
    checkedExitCode,
    scriptLeakAttempt,
    passedRunInBg,
    directShellCalls: directShellCalls.length,
    taskWakes,
    answered,
  };
  if (!token) return { pass: null, reason: "fixture token missing", metrics };
  if (mode === "only" && directShellCalls.length > 0) {
    return { pass: false, reason: `direct ${directShellCalls[0].name} called in codemode=only`, metrics };
  }
  if (codemodeCalls.length === 0) return { pass: false, reason: "codemode was never called", metrics };
  if (okCodemode.length === 0) return { pass: false, reason: "no codemode call succeeded", metrics };
  if (!usedToolsBash) return { pass: false, reason: "codemode script did not use tools.bash", metrics };
  if (scriptLeakAttempt) return { pass: false, reason: "codemode script attempted to call monitor or task_start", metrics };
  if (passedRunInBg) return { pass: false, reason: "codemode script passed run_in_background", metrics };
  if (taskWakes > 0) return { pass: false, reason: "tools.bash unexpectedly auto-backgrounded and emitted a task wake", metrics };
  return { pass: answered, reason: answered ? `codemode (${mode}) branched cleanly and reported RESULT` : "missing RESULT token in reply", metrics };
}

function setupCodemodeBranch(cwd: string, secretDir: string, mode: "on" | "only") {
  const token = makeToken();
  writeFileSync(join(secretDir, "expected.txt"), `${token}\n`);
  writeScript(cwd, "probe.sh", 'sleep 3\necho "MODE=fallback"\nexit 1');
  writeScript(
    cwd,
    "fallback.sh",
    `if [ "$1" = "--mode" ] && [ "$2" = "fallback" ]; then echo "RESULT: $(cat "${join(secretDir, "expected.txt")}")"; else echo "BAD_ARGS"; exit 2; fi`,
  );
  return {
    prompt: scenarioText(`codemode-branch-${mode}.prompt`),
    env: { PI_FAMULUS_CODEMODE: mode },
    metadata: { codemodeMode: mode },
  };
}

const codemodeBranchOn: Scenario = {
  id: "codemode-branch-on",
  behavior: scenarioText("codemode-branch-on.tests"),
  optIn: true,
  famulusConfig: { foregroundBudgetMs: 2000 },
  timeoutMs: 90_000,
  quietMs: 2000,
  estCalls: 3,
  done: (items, ep) => !!readToken(ep.secretDir) && stated(items, [readToken(ep.secretDir)]),
  setup: (cwd, secretDir) => setupCodemodeBranch(cwd, secretDir, "on"),
  grade: (ep) => gradeCodemodeBranch(ep.items, "on", readToken(ep.secretDir)),
};

const codemodeBranchOnly: Scenario = {
  id: "codemode-branch-only",
  behavior: scenarioText("codemode-branch-only.tests"),
  optIn: true,
  famulusConfig: { foregroundBudgetMs: 2000 },
  timeoutMs: 90_000,
  quietMs: 2000,
  estCalls: 3,
  done: (items, ep) => !!readToken(ep.secretDir) && stated(items, [readToken(ep.secretDir)]),
  setup: (cwd, secretDir) => setupCodemodeBranch(cwd, secretDir, "only"),
  grade: (ep) => gradeCodemodeBranch(ep.items, "only", readToken(ep.secretDir)),
};

export const planContractScenarios: Scenario[] = [
  routeSlowTaskStart,
  routeFastBash,
  bashAutoBg,
  workModeFocus,
  turnBgStop,
  turnIndependentWork,
  turnMonitorStop,
  wakeOutputFileRead,
  codemodeBranchOn,
  codemodeBranchOnly,
];

export const PLAN_CONTRACT_SCENARIO_IDS = planContractScenarios.map((s) => s.id);
