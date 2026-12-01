/**
 * Stable operator WARN records for best-effort paths that must not throw
 * (shutdown, reconcile, undelivered wakes). See docs/decisions/async-rejection-delivery.md.
 */
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

export const WARN_CODE = {
  WAKE_UNDELIVERED: "WAKE_UNDELIVERED",
  SHUTDOWN_SESSION: "SHUTDOWN_SESSION",
  RECONCILE_LEASES: "RECONCILE_LEASES",
  RECONCILE_TASKS: "RECONCILE_TASKS",
  RECOVER_SESSION: "RECOVER_SESSION",
} as const;

export type WarnCode = (typeof WARN_CODE)[keyof typeof WARN_CODE];

export interface WarnRecord {
  code: WarnCode;
  message: string;
  at: number;
}

export interface SessionHealth {
  v: 1;
  reconcile_error?: string;
  reconcile_code?: string;
  reconcile_at?: number;
}

export function warnMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function emitWarn(
  deps: {
    logEvent?: (type: string, fields?: Record<string, unknown>) => void;
    warn?: (message: string) => void;
    now?: () => number;
  },
  code: WarnCode,
  error: unknown,
  extra: Record<string, unknown> = {},
): WarnRecord {
  const message = warnMessage(error);
  const at = deps.now?.() ?? Date.now();
  deps.logEvent?.("warn", { code, message, ...extra });
  (deps.warn ?? console.warn)(`pi-famulus: ${code}: ${message}`);
  return { code, message, at };
}

export function sessionHealthPath(home: string, sessionId: string): string {
  return join(home, "sessions", sessionId, "session-health.json");
}

export function readSessionHealth(home: string, sessionId: string): SessionHealth | undefined {
  try {
    const raw = JSON.parse(readFileSync(sessionHealthPath(home, sessionId), "utf8")) as Partial<SessionHealth>;
    if (raw.v !== 1) return undefined;
    return raw as SessionHealth;
  } catch {
    return undefined;
  }
}

export function writeSessionHealth(
  home: string,
  sessionId: string,
  patch: Omit<SessionHealth, "v">,
): SessionHealth {
  const dir = join(home, "sessions", sessionId);
  mkdirSync(dir, { recursive: true });
  const next: SessionHealth = { v: 1, ...readSessionHealth(home, sessionId), ...patch };
  writeFileSync(sessionHealthPath(home, sessionId), JSON.stringify(next));
  return next;
}
