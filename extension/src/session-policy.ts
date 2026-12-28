/**
 * Unified 4-dimension session policy resolver (§1.1).
 *
 * Dimensions:
 *   1. identity: "parent" | "child"
 *   2. workMode: "orchestrate" | "focus"
 *   3. codemodeMode: "off" | "on" | "only"
 *   4. canContinue: whether the host can resume the session on wake messages
 *
 * Shared by:
 *   - before_agent_start & context_with_system (idempotent section repair)
 *   - tool registration & exposure (task_start, monitor, bash)
 *   - execution guards (auto-backgrounding, script/codemode isolation)
 *   - intercom session registration metadata (work_mode, background_capable)
 */
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { PROMPTS } from "./prompts.generated.ts";

export type SessionIdentity = "parent" | "child";
export type WorkMode = "orchestrate" | "focus";
export type CodemodeMode = "off" | "on" | "only";

export const POLICY_ENTRY_TYPE = "pi-famulus-policy";

export interface PolicyEntryData {
  workMode: WorkMode;
}

export interface SessionPolicyInput {
  identity: SessionIdentity;
  workMode: WorkMode;
  codemodeMode: CodemodeMode;
  canContinue: boolean;
}

export interface ResolvedSessionPolicy {
  identity: SessionIdentity;
  workMode: WorkMode;
  codemodeMode: CodemodeMode;
  canContinue: boolean;
  /** Parent Direct session on a continuing host outside Codemode `only`. */
  hostCanWake: boolean;
  /** Whether Direct `bash` installs the 20s foreground auto-background timer. */
  autoBackgroundBash: boolean;
  /** Whether `task_start` is exposed (`exposure: "model-only"`). */
  exposeTaskStart: boolean;
  /** Whether `monitor` is exposed (`exposure: "model-only"`). */
  exposeMonitor: boolean;
  /** Whether Codemode adapter is active (`on` or `only`). */
  codemodeActive: boolean;
  /** Whether Codemode is exclusive (`only`). */
  codemodeOnly: boolean;
  /** Rendered `<pi-famulus>` system prompt body (no XML tags). */
  promptBody: string;
}

export function parseWorkMode(value: unknown): WorkMode | undefined {
  if (value === "orchestrate" || value === "focus") return value;
  return undefined;
}

export function parseCodemodeMode(value: unknown): CodemodeMode | undefined {
  if (value === "off" || value === "on" || value === "only") return value;
  return undefined;
}

/** Read controlled launch metadata written by the daemon's `start_session`. */
export function readPaneWorkMode(
  home: string,
  env: NodeJS.ProcessEnv = process.env,
): WorkMode | undefined {
  const pane = env.HERDR_PANE_ID?.trim();
  if (!pane || !/^[A-Za-z0-9_-]+$/.test(pane)) return undefined;
  const candidates = [
    join(home, "messaging", "work-modes", `${pane}.json`),
    join(home, "work-modes", `${pane}.json`),
  ];
  for (const file of candidates) {
    try {
      const raw = JSON.parse(readFileSync(file, "utf8")) as { work_mode?: unknown };
      const parsed = parseWorkMode(raw?.work_mode);
      if (parsed) return parsed;
    } catch {
      // Missing or unreadable metadata file; try next source.
    }
  }
  return undefined;
}

/** Read the persisted `workMode` from a session branch so resumes/compaction keep it. */
export function readPersistedWorkMode(branch: readonly unknown[]): WorkMode | undefined {
  for (let i = branch.length - 1; i >= 0; i--) {
    const entry = branch[i] as { type?: string; customType?: string; data?: { workMode?: unknown } } | null;
    if (entry?.type === "custom" && entry.customType === POLICY_ENTRY_TYPE) {
      const parsed = parseWorkMode(entry.data?.workMode);
      if (parsed) return parsed;
    }
  }
  return undefined;
}

/** Pi CLI flags that consume the following argv token as a value. */
const VALUE_TAKING_CLI_FLAGS = new Set([
  "--provider",
  "--model",
  "--api-key",
  "--system-prompt",
  "--append-system-prompt",
  "--name",
  "-n",
  "--session",
  "--session-id",
  "--fork",
  "--session-dir",
  "--models",
  "--tools",
  "-t",
  "--exclude-tools",
  "-xt",
  "--thinking",
  "--export",
  "--extension",
  "-e",
]);

/** Scan argv (stopping at `--`) for Pi flags that run non-waking one-shot print/json mode. */
export function isPrintModeArgv(argv: readonly string[] = process.argv): boolean {
  const args = argv.slice(2);
  for (let i = 0; i < args.length; i++) {
    const arg = args[i]!;
    if (arg === "--") break;
    if (arg === "-p" || arg === "--print") return true;
    if (arg === "--mode=print" || arg === "--mode=json") return true;
    if (arg === "--mode") {
      const next = args[i + 1];
      if (next === "print" || next === "json") return true;
      if (next !== undefined && !next.startsWith("-")) i++;
      continue;
    }
    if (VALUE_TAKING_CLI_FLAGS.has(arg)) {
      i++;
    }
  }
  return false;
}

/**
 * pi's one-shot modes: process the input, then exit. A one-shot process does
 * not use the daemon at all.
 */
export function isOneShotMode(mode: string | undefined): boolean {
  return mode === "print" || mode === "json";
}

/**
 * Determine whether the current host supports wake-triggered follow-up turns.
 * One-shot print/json mode (from runtime `mode` or load-time CLI `argv`) and explicit
 * opt-out disable background tools and promises.
 */
export function detectCanContinue(
  mode: string | undefined,
  env: NodeJS.ProcessEnv = process.env,
  argv: readonly string[] = process.argv,
): boolean {
  const flag = env.PI_FAMULUS_NO_CONTINUATION;
  if (flag === "1" || flag === "true") return false;
  if (mode !== undefined) return !isOneShotMode(mode);
  if (isPrintModeArgv(argv)) return false;
  return true;
}

/**
 * Resolve effective `workMode`:
 *   1. PI_FAMULUS_WORK_MODE env var
 *   2. Daemon-written pane metadata file (start_session)
 *   3. Persisted session branch entry
 *   4. config.json workMode
 *   5. Default "orchestrate"
 */
export function resolveEffectiveWorkMode(opts: {
  home: string;
  configWorkMode?: WorkMode;
  branch?: readonly unknown[];
  env?: NodeJS.ProcessEnv;
}): WorkMode {
  const env = opts.env ?? process.env;
  return (
    parseWorkMode(env.PI_FAMULUS_WORK_MODE) ??
    readPaneWorkMode(opts.home, env) ??
    (opts.branch ? readPersistedWorkMode(opts.branch) : undefined) ??
    parseWorkMode(opts.configWorkMode) ??
    "orchestrate"
  );
}

/**
 * Build the exact `<pi-famulus>` prompt body from the resolved policy.
 * Always picks exactly ONE role block; appends shared events only when
 * continuing host supports wakes; appends codemode increment when active.
 */
export function buildPolicyPromptBody(input: {
  identity: SessionIdentity;
  workMode: WorkMode;
  codemodeMode: CodemodeMode;
  hostCanWake: boolean;
  canContinue: boolean;
}): string {
  const parts: string[] = [];
  if (input.identity === "child") {
    parts.push(PROMPTS["guidelines.role.child"]);
  } else if (!input.hostCanWake) {
    parts.push(PROMPTS["guidelines.role.parent.foreground"]);
  } else if (input.workMode === "focus") {
    parts.push(PROMPTS["guidelines.role.parent.focus"]);
  } else {
    parts.push(PROMPTS["guidelines.role.parent.orchestrate"]);
  }
  if (input.identity === "parent" && input.canContinue) {
    parts.push(PROMPTS["guidelines.shared.events"]);
  }
  if (input.codemodeMode !== "off") {
    parts.push(PROMPTS["guidelines.codemode.shell"]);
  }
  return parts.join("\n\n");
}

export function resolveSessionPolicy(input: SessionPolicyInput): ResolvedSessionPolicy {
  const codemodeActive = input.codemodeMode !== "off";
  const codemodeOnly = input.codemodeMode === "only";
  const hostCanWake = input.identity === "parent" && input.canContinue && !codemodeOnly;
  const autoBackgroundBash = hostCanWake && input.workMode === "orchestrate";
  const promptBody = buildPolicyPromptBody({
    identity: input.identity,
    workMode: input.workMode,
    codemodeMode: input.codemodeMode,
    hostCanWake,
    canContinue: input.canContinue,
  });
  return {
    identity: input.identity,
    workMode: input.workMode,
    codemodeMode: input.codemodeMode,
    canContinue: input.canContinue,
    hostCanWake,
    autoBackgroundBash,
    exposeTaskStart: hostCanWake,
    exposeMonitor: hostCanWake,
    codemodeActive,
    codemodeOnly,
    promptBody,
  };
}

// ---------------------------------------------------------------------------
// Per-session active Codemode script call & lease tracking
// ---------------------------------------------------------------------------

export interface ActiveScriptLease {
  sessionKey: string;
  codemodeCallId: string;
  leaseId: string;
  startedAt: number;
}

/**
 * Tracks active `codemode` tool calls per session so nested tool calls
 * (`tool_call.parentToolCallId`) can be verified as genuinely originating from
 * a Codemode script and bound to that script's exact Rust shell lease.
 *
 * `parentToolCallId` alone only proves nesting — it only identifies Codemode
 * when matched against an active entry in this tracker for the same session.
 */
export class ScriptCallTracker {
  private readonly bySession = new Map<string, Map<string, ActiveScriptLease>>();

  enter(sessionKey: string, codemodeCallId: string, leaseId: string, startedAt = Date.now()): ActiveScriptLease {
    let map = this.bySession.get(sessionKey);
    if (!map) {
      map = new Map();
      this.bySession.set(sessionKey, map);
    }
    const entry: ActiveScriptLease = { sessionKey, codemodeCallId, leaseId, startedAt };
    map.set(codemodeCallId, entry);
    return entry;
  }

  leave(sessionKey: string, codemodeCallId: string): ActiveScriptLease | undefined {
    const map = this.bySession.get(sessionKey);
    if (!map) return undefined;
    const entry = map.get(codemodeCallId);
    map.delete(codemodeCallId);
    if (map.size === 0) this.bySession.delete(sessionKey);
    return entry;
  }

  lookup(sessionKey: string, parentToolCallId: string | undefined): ActiveScriptLease | undefined {
    if (!parentToolCallId) return undefined;
    return this.bySession.get(sessionKey)?.get(parentToolCallId);
  }

  /** Fallback lookup when a tool hook does not carry a session id (checks exact call id). */
  lookupAny(parentToolCallId: string | undefined): ActiveScriptLease | undefined {
    if (!parentToolCallId) return undefined;
    for (const map of this.bySession.values()) {
      const hit = map.get(parentToolCallId);
      if (hit) return hit;
    }
    return undefined;
  }

  /** Clear all leases for a session on shutdown. */
  clearSession(sessionKey: string): ActiveScriptLease[] {
    const map = this.bySession.get(sessionKey);
    if (!map) return [];
    const entries = [...map.values()];
    this.bySession.delete(sessionKey);
    return entries;
  }
}
