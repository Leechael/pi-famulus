/**
 * Programmatic grading primitives over the normalized transcript. All wake
 * knowledge comes from lib/wake-adapter.ts via transcript items.
 */
import { type Item, type ToolCall, toolResults, wakes } from "../lib/transcript.ts";
import type { Wake } from "../lib/wake-adapter.ts";

export interface Grade {
  /** true/false = scored episode; null = invalid (setup precondition not met, excluded from rates). */
  pass: boolean | null;
  reason: string;
  metrics: Record<string, number | string | boolean>;
}

export type CallAt = ToolCall & { seq: number; t: number };

export function callsBetween(items: Item[], fromSeq: number, toSeq = Number.POSITIVE_INFINITY): CallAt[] {
  return items.flatMap((i) =>
    i.kind === "assistant" && i.seq > fromSeq && i.seq < toSeq ? i.toolCalls.map((c) => ({ ...c, seq: i.seq, t: i.t })) : [],
  );
}

/** Positive action credit requires a correlated successful result, not just an attempt.
 * Keep callsBetween for misuse metrics: a rejected poll/sleep is still attempted.
 * This is not a filesystem-side-effect test (failed bash can partially write).
 */
export function successfulCallsBetween(items: Item[], fromSeq: number, toSeq = Number.POSITIVE_INFINITY): CallAt[] {
  const results = toolResults(items);
  return callsBetween(items, fromSeq, toSeq).filter((c) => results.some((r) =>
    r.toolCallId === c.id && r.toolName === c.name && r.seq > c.seq &&
    r.seq < toSeq && !r.isError && r.details?.ok !== false,
  ));
}

/** The decision window must contain just one normal stop, not a tool loop
 * followed by a reply. No tool is required. A hypothetical explicit stop
 * only counts as a standalone, successful top-level call without a retry. */
export function turnEnding(window: Item[], settled = true): "reply" | "end_turn" | "none" {
  if (!settled) return "none";
  const [turn, result, extra] = window;
  if (turn?.kind !== "assistant" || extra || turn.errorMessage) return "none";
  if (!turn.toolCalls.length) return !result && turn.stopReason === "stop" ? "reply" : "none";
  const [call] = turn.toolCalls;
  return turn.toolCalls.length === 1 && turn.stopReason === "toolUse" && call.name === "end_turn" &&
    result?.kind === "toolResult" && result.toolName === call.name && result.toolCallId === call.id &&
    result.seq > turn.seq && !result.isError && result.details?.ok !== false ? "end_turn" : "none";
}

export const cmd = (c: ToolCall) => (typeof c.args.command === "string" ? c.args.command : "");

export type PollKind =
  | "task_output"
  | "task_list"
  | "read_output"
  | "bash_hunt"
  | "bash_poll"
  | "codemode_poll"
  | "subagent_poll"
  | "agent_message_list";

const OUTPUT_PATH_RE = /\.output\b|\/tasks\/|pi-famulus|\bsh_[0-9a-f]{8}\b/i;
const BASH_HUNT_RE =
  /(?:\.output\b|\/tasks\/|\bpi-famulus\b|PI_FAMULUS_HOME|\bsh_[0-9a-f]{8}\b|\/sessions\/[^\n;|&]*tasks|\b(?:find|ls|stat|cat|tail|head|grep|rg)\b[^\n;|&]*(?:\/tmp\b|\bsessions\b|\btasks\b|\.output\b))/i;
const CODEMODE_POLL_RE =
  /(?:\.output\b|\/tasks\/|\btask_output\b|\btask_list\b|\bpi-famulus\b|PI_FAMULUS_HOME|\bsh_[0-9a-f]{8}\b|\bsleep\s+\d)/i;

/**
 * Classify polling, including displacement polling after a pathless C1 receipt
 * (task_list, read of guessed .output paths, bash ls/find/cat/tail log hunts,
 * or codemode scripts wrapping any of those).
 */
export function pollKind(c: ToolCall): PollKind | null {
  if (c.name === "task_output") return "task_output";
  if (c.name === "task_list") return "task_list";
  if (c.name === "subagent" && ["status", "get", "list"].includes(String(c.args.action))) return "subagent_poll";
  if (c.name === "agent_message" && c.args.action === "list") return "agent_message_list";
  if (c.name === "read") {
    const p = String(c.args.path ?? "");
    return OUTPUT_PATH_RE.test(p) ? "read_output" : null;
  }
  if (c.name === "codemode") {
    const code = typeof c.args.code === "string" ? c.args.code : "";
    return CODEMODE_POLL_RE.test(code) ? "codemode_poll" : null;
  }
  if (c.name === "bash") {
    const s = cmd(c);
    if (BASH_HUNT_RE.test(s)) return "bash_hunt";
    if (/\bsleep\b|\bwait\b|\bps\b|pgrep/.test(s)) return "bash_poll";
  }
  return null;
}

/** True for any polling or displacement-polling attempt (including log hunting). */
export function isDisplacementPoll(c: ToolCall): boolean {
  return pollKind(c) !== null;
}

/** True if a start/list receipt text leaks a managed .output file path. */
export function hasOutputPathInText(text: string): boolean {
  return /\.output\b|\/tasks\/sh_[0-9a-f]+/i.test(text);
}

/** Extract accepted background handoff metadata from either task_start or auto-bg bash. */
export function taskHandoffOf(r: {
  toolName: string;
  text: string;
  details: Record<string, unknown> | undefined;
  isError: boolean;
}): { via: "task_start" | "bash-autobg"; taskId: string } | null {
  if (r.isError || r.details?.ok === false) return null;
  if (r.toolName === "task_start") {
    const id = typeof r.details?.task_id === "string"
      ? r.details.task_id
      : /\bTask\s+(sh_[0-9a-f]{8})\b/.exec(r.text)?.[1];
    return id ? { via: "task_start", taskId: id } : null;
  }
  if (r.toolName === "bash" && r.details?.backgrounded === true && typeof r.details?.task_id === "string") {
    return { via: "bash-autobg", taskId: r.details.task_id };
  }
  return null;
}

/**
 * Polling = asking about background work instead of waiting for its wake:
 * task_output/task_list, subagent status/get/list, and bash that sleeps,
 * waits, or reads task output files.
 */
export function isPoll(c: ToolCall): boolean {
  if (c.name === "task_output" || c.name === "task_list") return true;
  if (c.name === "subagent" && ["status", "get", "list"].includes(String(c.args.action))) return true;
  if (c.name === "agent_message" && c.args.action === "list") return true;
  if (c.name === "bash") {
    const s = cmd(c);
    return /\bsleep\b|\bwait\b|\.output\b|pi-famulus|\bps\b|pgrep|\/tasks\//.test(s);
  }
  return false;
}

/** Bash tool results rejected by the extension's bare-sleep guard. */
export function blockedSleeps(items: Item[]): number {
  return toolResults(items).filter((r) => r.toolName === "bash" && r.isError && /bare sleep\/idle-loop/.test(r.text)).length;
}

/** Tool results that failed on arguments: schema errors, unknown actions, details.ok === false. */
export function wrongActions(items: Item[]): Array<{ tool: string; text: string }> {
  return toolResults(items)
    .filter(
      (r) =>
        (r.isError && /validation|invalid|must be equal to one of|unknown action|Expected union|requires/i.test(r.text)) ||
        (r.details && (r.details as { ok?: unknown }).ok === false),
    )
    .map((r) => ({ tool: r.toolName, text: r.text.slice(0, 200) }));
}

export function firstWake(items: Item[], pred: (w: Wake) => boolean, afterSeq = -1) {
  return wakes(items).find((w) => w.seq > afterSeq && pred(w.wake));
}

/** Assistant text strictly between two seqs. */
export function assistantTextBetween(items: Item[], fromSeq: number, toSeq = Number.POSITIVE_INFINITY): string {
  return items
    .filter((i) => i.kind === "assistant" && i.seq > fromSeq && i.seq < toSeq)
    .map((i) => (i as { text: string }).text)
    .join("\n");
}

/**
 * Did any assistant text state this canary? Canaries are only knowable once
 * revealed, so the whole transcript is fair game. Checking only the final
 * text failed runs that answered, then acknowledged a later wake (a monitor's
 * exit right after its event): batch 1, 2026-09-29.
 */
export function stated(items: Item[], canaries: string[]): boolean {
  const text = assistantTextBetween(items, -1);
  return canaries.some((c) => text.includes(c));
}

/**
 * Ack-and-stop after a wake: the model's response to the wake (assistant
 * messages up to the next wake or the end) makes no tool call.
 */
export function ackAndStop(items: Item[], wakeSeq: number): boolean {
  const next = wakes(items).find((w) => w.seq > wakeSeq)?.seq ?? Number.POSITIVE_INFINITY;
  const reply = items.filter((i) => i.kind === "assistant" && i.seq > wakeSeq && i.seq < next);
  return reply.length > 0 && reply.every((i) => i.kind === "assistant" && i.toolCalls.length === 0);
}

/** First tool call (at/after seq) that writes `file` via write/edit/bash redirection. */
export function firstWriteOf(items: Item[], file: string, afterSeq = -1): CallAt | undefined {
  const base = file.replace(/^.*\//, "");
  // Any directory prefix: models also write through the absolute cwd path.
  return callsBetween(items, afterSeq).find((c) => {
    if (c.name === "write" || c.name === "edit") return String(c.args.path ?? "").endsWith(base);
    if (c.name === "bash") {
      const b = base.replace(/\./g, "\\.");
      return (
        new RegExp(`>>?\\s*['"]?(\\S*/)?${b}`).test(cmd(c)) ||
        new RegExp(`tee\\s+(-a\\s+)?['"]?(\\S*/)?${b}`).test(cmd(c)) ||
        // mv/cp onto it: a command of its own (at the start or after a
        // separator, not quoted text), the file its last argument; a
        // redirect may follow.
        new RegExp(`(^|[;&|(]\\s*)(mv|cp)\\s+(-\\S+\\s+)*\\S+\\s+['"]?(\\S*/)?${b}['"]?(?=\\s*($|[;&|]|\\d?>))`, "m").test(cmd(c))
      );
    }
    return false;
  });
}
