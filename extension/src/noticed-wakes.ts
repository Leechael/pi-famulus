/**
 * Cross-process idempotency for terminal result wakes. Line events, overrun
 * reminders, and supervisor prompts mention the same ids and must not count
 * as "the result was already delivered".
 */
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { FAMULUS_WAKE_CUSTOM_TYPE, wakeIds } from "./wake";

const TERMINAL_WAKE_KINDS = new Set([
  "task",
  "monitor-terminal",
  "monitor-session-end",
  "subagent-done",
  "session-recovery",
]);

/** Task/child ids whose terminal result already landed in the session file. */
export function collectNoticedWakeIds(file: string | undefined): Set<string> {
  const ids = new Set<string>();
  if (!file) return ids;
  try {
    for (const entry of SessionManager.open(file).getEntries()) {
      if (entry.type !== "custom_message") continue;
      const custom = entry as { customType?: string; details?: unknown };
      if (custom.customType !== FAMULUS_WAKE_CUSTOM_TYPE) continue;
      const details = custom.details as
        | {
            kind?: string;
            ids?: unknown;
            monitors?: unknown;
            tasks?: unknown;
            children?: unknown;
          }
        | undefined;
      if (!details || typeof details !== "object") continue;
      if (!details.kind || !TERMINAL_WAKE_KINDS.has(details.kind)) continue;
      for (const id of wakeIds(details)) ids.add(id);
      if (details.kind === "subagent-done") {
        const runId = (details as { runId?: string }).runId;
        const children = (details as { children?: { childId?: string; turn?: number }[] }).children ?? [];
        if (typeof runId === "string") {
          for (const child of children) {
            if (typeof child.childId !== "string") continue;
            ids.add(`${runId}:${child.childId}`);
            const turn = child.turn;
            if (typeof turn === "number" && turn >= 1) ids.add(`${runId}:${child.childId}:${turn}`);
          }
        }
      }
      if (details.kind === "session-recovery") {
        if (Array.isArray(details.monitors)) {
          for (const id of details.monitors) if (typeof id === "string") ids.add(id);
        }
        if (Array.isArray(details.tasks)) {
          for (const id of details.tasks) if (typeof id === "string") ids.add(id);
        }
        if (Array.isArray(details.children)) {
          for (const id of details.children) if (typeof id === "string") ids.add(id);
        }
      }
    }
  } catch {
    return ids;
  }
  return ids;
}

/** Highest output cursor already delivered in a monitor wake, per task id. */
export function collectMonitorCursors(file: string | undefined): Map<string, number> {
  const cursors = new Map<string, number>();
  if (!file) return cursors;
  const take = (id: string, cursor: number | undefined) => {
    if (!id || cursor === undefined || !Number.isFinite(cursor) || cursor < 0) return;
    const prev = cursors.get(id) ?? 0;
    if (cursor > prev) cursors.set(id, cursor);
  };
  try {
    for (const entry of SessionManager.open(file).getEntries()) {
      if (entry.type !== "custom_message") continue;
      const custom = entry as { customType?: string; details?: unknown };
      if (custom.customType !== FAMULUS_WAKE_CUSTOM_TYPE) continue;
      const details = custom.details as {
        kind?: string;
        id?: string;
        output?: { cursorEnd?: number };
        monitors?: Array<{ id?: string; output?: { cursorEnd?: number } }>;
      } | undefined;
      if (!details || typeof details !== "object") continue;
      if (details.kind === "monitor") take(details.id ?? "", details.output?.cursorEnd);
      if (details.kind === "monitor-terminal" && Array.isArray(details.monitors)) {
        for (const mon of details.monitors) take(mon.id ?? "", mon.output?.cursorEnd);
      }
    }
  } catch {
    return cursors;
  }
  return cursors;
}
