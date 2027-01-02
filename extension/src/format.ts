/**
 * Pure formatting helpers (design doc Appendix A).
 *
 * These functions are the shared contract between implementation and tests.
 * Signatures must match Appendix A exactly.
 */
import {
  formatFamulusWake,
  shellWakeTitle,
  type FamulusWake,
  type MonitorOutputInfo,
  wakeDuration,
  type FormattedWake,
  type OverrunShell,
  type SubagentOverrunChild,
  type WakeItem,
} from "./wake.ts";
import { fill } from "./prompts.generated.ts";
import { shellStartStatus } from "./shell-start.ts";
import { statusGlyph } from "./status-glyph.ts";

/** `850ms`, `12s`, `4m05s`, `2h03m`, `3d04h`: the same style as `pi-famulus top`. */
export function formatDuration(ms: number): string {
  const total = Math.max(0, Math.floor(ms));
  if (total < 1000) return `${total}ms`;
  const secs = Math.floor(total / 1000);
  if (secs < 60) return `${secs}s`;
  const m = Math.floor(secs / 60);
  if (m < 60) return `${m}m${String(secs % 60).padStart(2, "0")}s`;
  const h = Math.floor(m / 60);
  if (h < 24) return `${h}h${String(m % 60).padStart(2, "0")}m`;
  return `${Math.floor(h / 24)}d${String(h % 24).padStart(2, "0")}h`;
}

export { FAMULUS_WAKE_LEAD_IN } from "./wake.ts";
export type { FormattedWake, WakeItem } from "./wake.ts";

export interface TruncationInfo {
  truncated: boolean;
  totalLines: number;
  totalBytes: number;
}

function byteLength(text: string): number {
  return Buffer.byteLength(text, "utf8");
}

/**
 * Keep the tail of `text`, bounded by both maxLines and maxBytes
 * (defaults match the built-in bash tool: 2000 lines / 50KB).
 * Never splits a line, except when the final line alone exceeds maxBytes,
 * in which case its byte-tail is kept (UTF-8 lossy).
 */
export function truncateTail(
  text: string,
  maxLines: number = 2000,
  maxBytes: number = 51200,
): { text: string } & TruncationInfo {
  const totalBytes = byteLength(text);
  const lines = text.split("\n");
  const totalLines = lines.length;
  if (totalLines <= maxLines && totalBytes <= maxBytes) {
    return { text, truncated: false, totalLines, totalBytes };
  }
  const kept: string[] = [];
  let bytes = 0;
  for (let i = lines.length - 1; i >= 0; i--) {
    const lineBytes = byteLength(lines[i]) + (kept.length > 0 ? 1 : 0); // +1 for the joining newline
    if (kept.length >= maxLines || bytes + lineBytes > maxBytes) break;
    kept.unshift(lines[i]);
    bytes += lineBytes;
  }
  if (kept.length === 0 && lines.length > 0) {
    // The final line alone exceeds maxBytes: keep its byte tail, aligned to a
    // UTF-8 code point boundary so no replacement character is surfaced.
    kept.push(byteTail(lines[lines.length - 1], maxBytes));
  }
  return { text: kept.join("\n"), truncated: true, totalLines, totalBytes };
}

/** Last `maxBytes` bytes of `text`, cut at a UTF-8 boundary (never mid-character). */
function byteTail(text: string, maxBytes: number): string {
  const buf = Buffer.from(text, "utf8");
  if (buf.length <= maxBytes) return text;
  let start = buf.length - maxBytes;
  // Skip continuation bytes (0b10xxxxxx) to land on a character boundary.
  while (start < buf.length && (buf[start] & 0b1100_0000) === 0b1000_0000) start++;
  return buf.subarray(start).toString("utf8");
}

export interface TaskExitInfo {
  taskId: string;
  kind: string;
  command: string;
  status: "completed" | "failed" | "killed" | "orphaned";
  exitCode: number | null;
  durationMs: number;
  outputPath: string;
  /** Pre-truncated by the caller to 4000 chars. */
  preview: string;
  /** Signal name from the manager, when the exit was a signal. */
  signal?: string;
  /** The manager's end_reason, when it sent one. */
  endReason?: string;
}

/** Shorten a command for one-line display inside notifications. */
function displayCommand(command: string): string {
  return shellWakeTitle(command);
}

function stopSourceLabel(source: string): string {
  return source === "tui" ? "TUI" : source === "cli" ? "CLI" : source;
}

export function exitReasonPhrase(endReason: string | undefined): string {
  const source = endReason?.startsWith("stopped:") ? endReason.slice("stopped:".length) : undefined;
  return source !== undefined
    ? `Stopped via ${stopSourceLabel(source)} (reason: ${endReason})`
    : endReason === "exited" ? "Process exited" : `Process ended (reason: ${endReason ?? "unknown"})`;
}

export function formatExitFacts(facts: import("./wake.ts").MonitorExitFacts): string {
  return `${exitReasonPhrase(facts.endReason)}; exit code ${facts.exitCode == null ? "unknown" : facts.exitCode}${facts.signal ? `; signal ${facts.signal}` : ""}.${facts.stopRequested ? " This agent requested a stop." : ""}`;
}

function killedPhrase(info: TaskExitInfo): string {
  const details: string[] = [];
  if (info.endReason) {
    details.push(info.endReason.startsWith("stopped:") ? `stopped via ${stopSourceLabel(info.endReason.slice("stopped:".length))}` : info.endReason);
  }
  if (info.signal) details.push(info.signal);
  return details.length ? `was killed (${details.join(", ")})` : "was killed";
}

function statusPhrase(info: TaskExitInfo): string {
  const startFailure = shellStartStatus(info.endReason);
  if (startFailure) return startFailure;
  const code = info.exitCode === null ? null : `exit code ${info.exitCode}`;
  switch (info.status) {
    case "completed":
      return code ? `completed (${code})` : "completed";
    case "failed":
      return code ? `failed (${code})` : "failed";
    case "killed":
      return killedPhrase(info);
    case "orphaned":
      return "ended when pi-famulus crashed";
  }
}

const TASK_COMMAND_CHARS = 2000;

function capCommand(command: string): string {
  return command.length > TASK_COMMAND_CHARS ? `${command.slice(0, TASK_COMMAND_CHARS)}…` : command;
}

function taskSummary(info: TaskExitInfo): string {
  return `Background command "${displayCommand(info.command)}" ${statusPhrase(info)}`;
}

/**
 * One <pi-famulus-wake kind="task"> for a batch of exits (§4.5).
 * `leadIn` is the ablation seam: "" leaves a parseable envelope.
 */
export function formatTaskNotification(
  events: TaskExitInfo[],
  stillRunning: WakeItem[] = [],
  leadIn?: string,
): FormattedWake {
  return formatFamulusWake(
    {
      kind: "task",
      stillRunning,
      tasks: events.map((info) => ({
        id: info.taskId,
        taskKind: info.kind,
        status: info.status,
        summary: taskSummary(info),
        command: capCommand(info.command),
        outputPath: info.outputPath,
        preview: info.preview,
        durationMs: info.durationMs,
        exitCode: info.exitCode,
        ...(info.signal ? { signal: info.signal } : {}),
        ...(info.endReason ? { endReason: info.endReason } : {}),
      })),
    },
    leadIn,
  );
}

/**
 * Tool-result text returned when a foreground command is moved to the background (§1.4 C1).
 * Intentionally omits the `.output` file path while queued or running; it is only
 * revealed in the terminal completion wake (C4).
 */
export function formatBackgroundNotice(
  taskId: string,
  _command: string,
  _outputPath: string,
  opts?: { queued?: boolean; elapsedMs?: number; outputSoFar?: string },
): string {
  const elapsed = opts?.elapsedMs !== undefined ? `${Math.round(opts.elapsedMs / 1000)}s` : "20s";
  if (opts?.queued) {
    return fill("tools.bash.result.backgrounded-queued", { taskId, elapsed });
  }
  const outputSoFar = opts?.outputSoFar ?? "No output captured yet.";
  return fill("tools.bash.result.backgrounded", { taskId, elapsed, outputSoFar });
}

/** Transcript row for a backgrounded command (UI only; never sent to the model). */
export function backgroundRowText(
  taskId: string,
  item: { status: string; exitCode?: number | null; startedAt: number; endedAt?: number; queued?: boolean } | undefined,
  now: number,
  indexed = false,
): { glyph: string; color: string; text: string } {
  // Missing from the index: pruned after it finished, or not yet re-listed
  // after a reload. Either way the state is unknown, so claim neither.
  if (!item && indexed) return { glyph: "·", color: "dim", text: `${taskId} · status in /tasks` };
  if (!item || item.status === "running" || item.status === "pending") {
    const { glyph, color } = statusGlyph(item?.status ?? "running");
    const label = item?.queued ? "queued(load)" : "running in background";
    return { glyph, color, text: `${taskId} ${label} · /tasks` };
  }
  const dur = formatDuration((item.endedAt ?? now) - item.startedAt);
  const exit = item.exitCode === null || item.exitCode === undefined ? "" : ` · exit ${item.exitCode}`;
  const ok = item.status === "completed" && (item.exitCode === 0 || item.exitCode === null || item.exitCode === undefined);
  if (ok) return { ...statusGlyph("completed"), text: `${taskId} finished${exit} · ${dur}` };
  // A non-zero exit fails the row even when the task "completed".
  const { glyph, color } = statusGlyph(item.status === "completed" ? "failed" : item.status);
  return { glyph, color, text: `${taskId} ${item.status}${exit} · ${dur} · /tasks` };
}

/** Injected payload for a batch of monitor output lines (§4.4 / §4.5). */
export function formatMonitorEvent(
  description: string,
  taskId: string,
  batchText: string,
  status?: string,
  extras: { eventCount?: number; droppedLines?: number; output?: MonitorOutputInfo; exitFacts?: import("./wake.ts").MonitorExitFacts; exitContext?: string } = {},
): FormattedWake {
  return formatFamulusWake({
    kind: "monitor",
    id: taskId,
    description,
    ...(status ? { status } : {}),
    event: batchText,
    ...(extras.eventCount !== undefined ? { eventCount: extras.eventCount } : {}),
    ...(extras.droppedLines !== undefined ? { droppedLines: extras.droppedLines } : {}),
    ...(extras.output ? { output: extras.output } : {}),
    ...(extras.exitFacts ? { exitFacts: extras.exitFacts } : {}),
    ...(extras.exitContext ? { exitContext: extras.exitContext } : {}),
  });
}

/** One short still-running list after compaction (id, description, remaining). */
export function formatRunningMonitorList(
  items: { id: string; description: string; remaining: string; wakeOn?: string }[],
): FormattedWake {
  return formatFamulusWake({ kind: "running-monitors", monitors: items });
}

export const MONITOR_UNWATCHED_SUMMARY =
  "Monitor lifecycle updates.";

export type MonitorTerminalStatus = "timeout" | "exited" | "stopped";

export interface MonitorTerminalInfo {
  id: string;
  description: string;
  status: MonitorTerminalStatus;
  event?: string;
  droppedLines?: number;
  output?: MonitorOutputInfo;
  exitFacts?: import("./wake.ts").MonitorExitFacts;
}

function terminalDetail(info: MonitorTerminalInfo): string {
  return info.event ?? "";
}

/** One <pi-famulus-wake kind="monitor-terminal"> listing every monitor in the window. */
export function formatMonitorTerminal(monitors: MonitorTerminalInfo[]): FormattedWake {
  return formatFamulusWake({
    kind: "monitor-terminal",
    ids: monitors.map((monitor) => monitor.id),
    summary: MONITOR_UNWATCHED_SUMMARY,
    monitors: monitors.map((monitor) => ({
      id: monitor.id,
      description: monitor.description,
      status: monitor.status,
      detail: terminalDetail(monitor),
      ...(monitor.droppedLines ? { droppedLines: monitor.droppedLines } : {}),
      ...(monitor.output ? { output: monitor.output } : {}),
      ...(monitor.exitFacts ? { exitFacts: monitor.exitFacts } : {}),
    })),
  });
}

// ---------------------------------------------------------------------------
// M3: subagent run completion notification (design doc §4.6)
// ---------------------------------------------------------------------------

export interface SubagentChildInfo {
  childId: string;
  name: string;
  status: "pending" | "running" | "completed" | "failed" | "interrupted";
  text: string;
  error?: string;
  endReason?: "model-error" | "rate-limit";
  retryAfter?: number;
  /** Non-fatal caveat from the child run (e.g. an adapted model spec). */
  warning?: string;
  /** Task prompt that was sent to this child. */
  prompt?: string;
  /** User-turn index (1 = launch, +1 per resume). */
  turn?: number;
}

export interface SubagentNotificationInfo {
  runId: string;
  status: "completed" | "partial" | "failed" | "interrupted";
  durationMs: number;
  children: SubagentChildInfo[];
}

/** Per-child result text is capped to its tail inside notifications (§4.6). */
const SUBAGENT_NOTIFICATION_CHILD_CHARS = 2000;

function capTail(text: string): string {
  return text.length > SUBAGENT_NOTIFICATION_CHILD_CHARS
    ? text.slice(-SUBAGENT_NOTIFICATION_CHILD_CHARS)
    : text;
}

/** Keep the start of a task prompt; the assignment is at the beginning. */
function capPrompt(text: string): string {
  return text.length > SUBAGENT_NOTIFICATION_CHILD_CHARS
    ? `${text.slice(0, SUBAGENT_NOTIFICATION_CHILD_CHARS)}…`
    : text;
}

export interface SubagentHandoverInfo {
  runId: string;
  childId: string;
  name: string;
  status: "completed" | "failed" | "interrupted";
  prompt: string;
  text: string;
  error?: string;
  warning?: string;
  /** Children that are still pending or running. Title is the agent name. */
  stillRunning: WakeItem[];
}

/** Finished run: one <child> per child inside <pi-famulus-wake kind="subagent-done">. */
export function formatSubagentNotification(info: SubagentNotificationInfo): FormattedWake {
  const completed = info.children.filter((c) => c.status === "completed").length;
  const summary = `${completed}/${info.children.length} subagents completed in ${Math.round(info.durationMs)}ms. Finished children stay idle and resumable by name or child_id (subagent resume / agent_message send).`;
  return formatFamulusWake({
    kind: "subagent-done",
    runId: info.runId,
    status: info.status,
    durationMs: info.durationMs,
    summary,
    children: info.children.map((child) => ({
      childId: child.childId,
      name: child.name,
      status: child.status,
      prompt: capPrompt(child.prompt ?? ""),
      result: capTail(child.text),
      ...(child.turn !== undefined ? { turn: child.turn } : {}),
      ...(child.error ? { error: child.error } : {}),
      ...(child.endReason ? { endReason: child.endReason } : {}),
      ...(child.retryAfter !== undefined ? { retryAfter: child.retryAfter } : {}),
      ...(child.warning ? { warning: child.warning } : {}),
    })),
  });
}

/**
 * One child finished while others in the same run are still going.
 * The parent must see the original prompt and the result, then keep working.
 */
export function formatSubagentHandover(info: SubagentHandoverInfo): FormattedWake {
  const summary = `${info.name} ${info.status} and is idle/resumable by name; ${info.stillRunning.length} still running`;
  return formatFamulusWake({
    kind: "subagent-handover",
    runId: info.runId,
    childId: info.childId,
    name: info.name,
    status: info.status,
    stillRunning: info.stillRunning,
    summary,
    prompt: capPrompt(info.prompt),
    result: capTail(info.text),
    ...(info.error ? { error: info.error } : {}),
    ...(info.warning ? { warning: info.warning } : {}),
  });
}

// ---------------------------------------------------------------------------
// Soft deadline: a running child passed its budget (design doc §4.6 lifecycle)
// ---------------------------------------------------------------------------

export interface SubagentOverrunInfo {
  runId: string;
  childId: string;
  name: string;
  elapsedMs: number;
  budgetMs: number;
  reminder: number;
  nextReminderMs: number;
  /** Time left until the opt-in hard ceiling aborts the child. Absent when none is set. */
  hardCeilingMs?: number;
  lastActivity: { agoMs: number; text: string };
  shell?: OverrunShell;
}

/** Last-activity text cap: enough to see what the child was doing. */
const OVERRUN_ACTIVITY_CHARS = 300;

/**
 * A child is past its soft budget and still running. The parent decides:
 * extend, steer, or interrupt; doing nothing leaves it running.
 */
function formatOverrunChild(info: SubagentOverrunInfo): SubagentOverrunChild {
  const oneLine = info.lastActivity.text.replace(/\s+/g, " ").trim();
  const text = oneLine.length > OVERRUN_ACTIVITY_CHARS ? `…${oneLine.slice(-OVERRUN_ACTIVITY_CHARS)}` : oneLine;
  return {
    runId: info.runId,
    childId: info.childId,
    name: info.name,
    elapsedMs: info.elapsedMs,
    budgetMs: info.budgetMs,
    reminder: info.reminder,
    nextReminderMs: info.nextReminderMs,
    ...(info.hardCeilingMs !== undefined ? { hardCeilingMs: info.hardCeilingMs } : {}),
    lastActivity: { agoMs: info.lastActivity.agoMs, text: text || "(no output yet)" },
    ...(info.shell ? { shell: { ...info.shell, command: shellWakeTitle(info.shell.command) } } : {}),
  };
}

function formatSubagentOverrunDetails(info: SubagentOverrunInfo): Extract<FamulusWake, { kind: "subagent-overrun" }> {
  const child = formatOverrunChild(info);
  const shell = child.shell ? fill("wakes.overrun.summary-shell", { elapsed: wakeDuration(child.shell.elapsedMs) }) : "";
  const summary = fill("wakes.overrun.summary", {
    name: child.name,
    elapsed: wakeDuration(child.elapsedMs),
    budget: wakeDuration(child.budgetMs),
    shell,
  });
  return { kind: "subagent-overrun", ...child, summary };
}

export function formatSubagentOverrun(info: SubagentOverrunInfo): FormattedWake {
  return formatFamulusWake(formatSubagentOverrunDetails(info));
}

export function formatSubagentOverrunBatch(infos: SubagentOverrunInfo[]): FormattedWake {
  if (infos.length === 1) return formatSubagentOverrun(infos[0]);
  return formatFamulusWake({
    ...formatSubagentOverrunDetails(infos[0]),
    additional: infos.slice(1).map(formatOverrunChild),
  });
}
