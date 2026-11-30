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
  "subagent-handover",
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
