/**
 * Cross-process idempotency for wakes: which task/child ids already landed
 * in the session file as a <pi-famulus-wake>. A new pi process uses this so
 * reconnect does not inject the same result twice.
 */
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { FAMULUS_WAKE_CUSTOM_TYPE, wakeIds } from "./wake";

/** Task ids (shell/monitor) and child ids (subagent) already delivered. */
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
