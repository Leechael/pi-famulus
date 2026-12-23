/**
 * Extension configuration loading (design doc §4.9).
 *
 * Config file: <famulus-home>/config.json
 * Base directory resolution: PI_FAMULUS_HOME env > ~/.pi/agent/pi-famulus
 */
import { accessSync, constants, existsSync, readFileSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { delimiter, isAbsolute, join, win32 } from "node:path";
import { describeNativeLookup, resolveNativeManagerPath } from "./native-manager.js";

export interface FamulusConfig {
  /** Foreground budget for bash before auto-backgrounding (ms). */
  foregroundBudgetMs: number;
  /** Foreground budget for subagent runs (ms). Reserved for M3. */
  subagentBudgetMs: number;
  /** Explicit path to the pi-famulus binary, or null for auto-resolution. */
  managerPath: string | null;
  logLevel: "debug" | "info" | "warn" | "error";
  /** Cross-session messaging, as effectiveMessagingEnabled reads it. `autoEnable`: `localOnly`, `relay`, `mcpListen` or `endpoints` is set. */
  messaging?: { enabled?: boolean; stateDir?: string; autoEnable?: boolean };
  /** End a run that keeps making only no-op/status calls (src/idle-turn-guard.ts). */
  idleTurnGuard?: boolean;
  /** Block bash that waits (`sleep N`, sleep loops) or detaches (`&`, nohup); src/wait-guard.ts. */
  waitGuard?: boolean;
  /** Block task_output/task_list that only check on running work (src/poll-guard.ts). */
  pollGuard?: boolean;
  /** Require local user confirmation for consequential steps requested by cross-session peers (default false: execute end to end). */
  peerApproval?: boolean;
  /** Optional M3 subagent tuning section (design doc §4.6 limits). */
  subagent?: FamulusSubagentConfig;
  /** Session lifecycle: detach background work instead of tearing it down. */
  session?: FamulusSessionConfig;
}

/** Optional `session` section of config.json. */
export interface FamulusSessionConfig {
  /**
   * Close the manager socket on shutdown without aborting hosted children or
   * stopping shells/monitors. A later process can rebind the same session_id.
   * Also `PI_FAMULUS_DETACH_ON_SHUTDOWN=1`.
   */
  detachOnShutdown?: boolean;
}

/** Optional `subagent` section of config.json; every field defaults (see resolveSubagentConfig). */
export interface FamulusSubagentConfig {
  /** Sync-wait budget before a run is moved to background (ms). Overrides top-level subagentBudgetMs. */
  budgetMs?: number;
  /**
   * Default per-child soft budget per turn (ms). Reaching it wakes the parent
   * (subagent-overrun); the child keeps running.
   */
  timeoutMs?: number;
  /** Repeat interval of the overrun wake while a child stays past its budget (ms). Default 10 min. */
  overrunRepeatMs?: number;
  /** Opt-in ceiling per turn that aborts the child (ms). 0 or absent = off (default). */
  hardTimeoutMs?: number;
  /** Stall watchdog: abort a child with no events for this long (ms). Paused during tools and need_decision. */
  stallMs?: number;
  /** Auto-resume attempts after a stall before the run settles failed (stalled). Default 1. */
  stallRetries?: number;
  /** Pause between the stall abort and the retry prompt (ms). Default 5000. */
  stallRetryDelayMs?: number;
  /** need_decision wait for the parent (ms). Independent of stallMs and timeoutMs. */
  decisionTimeoutMs?: number;
  /** pi command for hosted subagents: a path, or a JSON argv array. */
  piCommand?: string;
}

/** Subagent settings with every field resolved (design doc §4.6 defaults). */
export interface ResolvedSubagentConfig {
  budgetMs: number;
  timeoutMs: number;
  overrunRepeatMs: number;
  /** 0 = no hard ceiling. */
  hardTimeoutMs: number;
  stallMs: number;
  stallRetries: number;
  stallRetryDelayMs: number;
  decisionTimeoutMs: number;
  piCommand: string | null;
}

/**
 * Largest delay (ms) Node's setTimeout accepts without overflow. Larger
 * configured values would clamp to ~1ms and fire immediately — cap instead.
 */
export const MAX_TIMER_DELAY_MS = 2_147_483_647;

function capTimerDelay(value: number): number {
  return Math.min(Math.floor(value), MAX_TIMER_DELAY_MS);
}

export const DEFAULT_SUBAGENT_CONFIG: ResolvedSubagentConfig = {
  budgetMs: 45000,
  timeoutMs: 1_800_000,
  overrunRepeatMs: 600_000,
  hardTimeoutMs: 0,
  stallMs: 300_000,
  stallRetries: 1,
  stallRetryDelayMs: 5_000,
  decisionTimeoutMs: 600_000,
  piCommand: null,
};

/** Merge defaults <- top-level subagentBudgetMs <- subagent section. */
export function resolveSubagentConfig(config: FamulusConfig): ResolvedSubagentConfig {
  const section = config.subagent ?? {};
  const resolved = { ...DEFAULT_SUBAGENT_CONFIG };
  resolved.budgetMs = config.subagentBudgetMs > 0 ? config.subagentBudgetMs : resolved.budgetMs;
  if (typeof section.budgetMs === "number" && section.budgetMs > 0) resolved.budgetMs = section.budgetMs;
  if (typeof section.timeoutMs === "number" && section.timeoutMs > 0) resolved.timeoutMs = section.timeoutMs;
  if (typeof section.overrunRepeatMs === "number" && section.overrunRepeatMs > 0) {
    resolved.overrunRepeatMs = capTimerDelay(section.overrunRepeatMs);
  }
  if (typeof section.hardTimeoutMs === "number" && section.hardTimeoutMs >= 0) {
    resolved.hardTimeoutMs = capTimerDelay(section.hardTimeoutMs);
  }
  if (typeof section.stallMs === "number" && section.stallMs > 0) {
    resolved.stallMs = capTimerDelay(section.stallMs);
  }
  if (typeof section.stallRetries === "number" && section.stallRetries >= 0) {
    resolved.stallRetries = Math.floor(section.stallRetries);
  }
  if (typeof section.stallRetryDelayMs === "number" && section.stallRetryDelayMs >= 0) {
    resolved.stallRetryDelayMs = capTimerDelay(section.stallRetryDelayMs);
  }
  if (typeof section.decisionTimeoutMs === "number" && section.decisionTimeoutMs > 0) {
    resolved.decisionTimeoutMs = section.decisionTimeoutMs;
  }
  if (typeof section.piCommand === "string" && section.piCommand.trim()) {
    resolved.piCommand = section.piCommand.trim();
  }
  return resolved;
}

export const DEFAULT_CONFIG: FamulusConfig = {
  foregroundBudgetMs: 20000,
  subagentBudgetMs: 45000,
  managerPath: null,
  logLevel: "info",
  messaging: {},
  idleTurnGuard: true,
  waitGuard: true,
  pollGuard: true,
  peerApproval: false,
};

/** Resolve the pi-famulus base directory. PI_FAMULUS_HOME overrides the default. */
export function getFamulusHome(env: NodeJS.ProcessEnv = process.env): string {
  const override = env.PI_FAMULUS_HOME;
  if (override && override.trim().length > 0) return override;
  return join(homedir(), ".pi", "agent", "pi-famulus");
}

/** FNV-1a 64-bit over UTF-8 bytes — must match manager `sys::fnv1a64`. */
export function fnv1a64(input: string): string {
  let h = 0xcbf29ce484222325n;
  for (const byte of Buffer.from(input, "utf8")) {
    h ^= BigInt(byte);
    h = (h * 0x0100000001b3n) & 0xffffffffffffffffn;
  }
  return h.toString(16);
}

/**
 * Named-pipe identity of a home — must match manager `lifecycle::windows_pipe_ident`.
 * The home is made absolute lexically (`path.win32.resolve` against `cwd`):
 * `.` / `..` and repeated separators collapse, symlinks and junctions are
 * not expanded. One spelling per directory (backslashes, no trailing
 * separator except a drive root, lower case). The same relative home from
 * two working directories must not share a pipe.
 */
export function windowsHomeKey(home: string, cwd: string = process.cwd()): string {
  let s = win32.resolve(cwd, home);
  while (s.length > 3 && s.endsWith("\\")) s = s.slice(0, -1);
  return s.toLowerCase();
}

export function windowsPipeName(home: string, cwd: string = process.cwd()): string {
  return `\\\\.\\pipe\\pi-famulus-${fnv1a64(windowsHomeKey(home, cwd))}`;
}

/** Well-known paths inside the pi-famulus home directory (design doc §3.1). */
export function famulusPaths(home: string, platform: NodeJS.Platform = process.platform) {
  const socket =
    platform === "win32"
      ? windowsPipeName(home)
      : join(home, "manager.sock");
  return {
    home,
    socket,
    pidFile: join(home, "manager.pid"),
    spawnLock: join(home, "manager.spawn.lock"),
    log: join(home, "manager.log"),
    config: join(home, "config.json"),
    sessionsDir: join(home, "sessions"),
  };
}

/** Full-output file path for a task (design doc §3.1 layout). */
export function taskOutputPath(home: string, sessionId: string, taskId: string): string {
  return join(home, "sessions", sessionId, "tasks", `${taskId}.output`);
}

/** Load config.json, tolerating missing/malformed files and unknown fields. */
export function loadConfig(home: string = getFamulusHome()): FamulusConfig {
  const path = famulusPaths(home).config;
  let raw: unknown;
  try {
    raw = JSON.parse(readFileSync(path, "utf8"));
  } catch {
    return { ...DEFAULT_CONFIG };
  }
  if (typeof raw !== "object" || raw === null) return { ...DEFAULT_CONFIG };
  const obj = raw as Record<string, unknown>;
  const config = { ...DEFAULT_CONFIG };
  if (typeof obj.messaging === "object" && obj.messaging !== null && !Array.isArray(obj.messaging)) {
    const { enabled, stateDir, localOnly, relay, mcpListen, endpoints } = obj.messaging as Record<string, unknown>;
    const messaging: NonNullable<FamulusConfig["messaging"]> = {};
    if (typeof enabled === "boolean") messaging.enabled = enabled;
    if (typeof stateDir === "string" && stateDir.length > 0) messaging.stateDir = stateDir;
    const autoEnable =
      localOnly === true ||
      (relay !== undefined && relay !== null) ||
      (typeof mcpListen === "string" && mcpListen.length > 0) ||
      (Array.isArray(endpoints) && endpoints.length > 0);
    if (autoEnable) messaging.autoEnable = true;
    config.messaging = messaging;
  }
  if (obj.idleTurnGuard === false) config.idleTurnGuard = false;
  if (obj.waitGuard === false) config.waitGuard = false;
  if (obj.pollGuard === false) config.pollGuard = false;
  if (obj.peerApproval === true) config.peerApproval = true;
  if (typeof obj.foregroundBudgetMs === "number" && obj.foregroundBudgetMs > 0) {
    config.foregroundBudgetMs = obj.foregroundBudgetMs;
  }
  if (typeof obj.subagentBudgetMs === "number" && obj.subagentBudgetMs > 0) {
    config.subagentBudgetMs = obj.subagentBudgetMs;
  }
  if (typeof obj.managerPath === "string" && obj.managerPath.length > 0) {
    config.managerPath = obj.managerPath;
  }
  if (
    obj.logLevel === "debug" ||
    obj.logLevel === "info" ||
    obj.logLevel === "warn" ||
    obj.logLevel === "error"
  ) {
    config.logLevel = obj.logLevel;
  }
  if (typeof obj.session === "object" && obj.session !== null) {
    const section = obj.session as Record<string, unknown>;
    if (section.detachOnShutdown === true) {
      config.session = { detachOnShutdown: true };
    }
  }
  if (typeof obj.subagent === "object" && obj.subagent !== null) {
    const section = obj.subagent as Record<string, unknown>;
    const subagent: FamulusSubagentConfig = {};
    if (typeof section.budgetMs === "number" && section.budgetMs > 0) subagent.budgetMs = section.budgetMs;
    if (typeof section.timeoutMs === "number" && section.timeoutMs > 0) subagent.timeoutMs = section.timeoutMs;
    if (typeof section.overrunRepeatMs === "number" && section.overrunRepeatMs > 0) {
      subagent.overrunRepeatMs = capTimerDelay(section.overrunRepeatMs);
    }
    if (typeof section.hardTimeoutMs === "number" && section.hardTimeoutMs >= 0) {
      subagent.hardTimeoutMs = capTimerDelay(section.hardTimeoutMs);
    }
    if (typeof section.stallMs === "number" && section.stallMs > 0) {
      subagent.stallMs = capTimerDelay(section.stallMs);
    }
    if (typeof section.stallRetries === "number" && section.stallRetries >= 0) {
      subagent.stallRetries = Math.floor(section.stallRetries);
    }
    if (typeof section.stallRetryDelayMs === "number" && section.stallRetryDelayMs >= 0) {
      subagent.stallRetryDelayMs = capTimerDelay(section.stallRetryDelayMs);
    }
    if (typeof section.decisionTimeoutMs === "number" && section.decisionTimeoutMs > 0) {
      subagent.decisionTimeoutMs = section.decisionTimeoutMs;
    }
    if (Array.isArray(section.piCommand) && section.piCommand.length > 0 && section.piCommand.every((part) => typeof part === "string" && part.length > 0)) {
      subagent.piCommand = JSON.stringify(section.piCommand);
    } else if (typeof section.piCommand === "string" && section.piCommand.trim()) {
      subagent.piCommand = section.piCommand.trim();
    } else if ("piCommand" in section) {
      // Present but not a usable command. An empty argv makes spawn fail
      // instead of quietly using whichever pi is running this session.
      subagent.piCommand = "[]";
    }
    config.subagent = subagent;
  }
  return config;
}

/** File name of the manager in <home>/bin and on PATH: Windows only starts `.exe` images. */
export const MANAGER_FILE_NAME = process.platform === "win32" ? "pi-famulus.exe" : "pi-famulus";

/** Return why a candidate is unusable, or null for an executable regular file. */
function managerCandidateProblem(path: string): string | null {
  try {
    if (!statSync(path).isFile()) return "not a regular file";
    accessSync(path, constants.X_OK);
    return null;
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code === "ENOENT" || code === "ENOTDIR") return "missing";
    if (code === "EACCES" || code === "EPERM") return "not executable";
    return "inaccessible";
  }
}

/**
 * Human-readable account of the manager search locations for the degraded-startup
 * warning, including why explicit and home/bin candidates are ignored.
 */
export function describeManagerSearch(
  config: FamulusConfig,
  home: string = getFamulusHome(),
  env: NodeJS.ProcessEnv = process.env,
): string {
  const describeCandidate = (path: string): string => {
    const problem = managerCandidateProblem(path);
    return `${path}${problem ? ` (${problem}, ignored)` : ""}`;
  };
  const tried: string[] = [];
  if (config.managerPath) tried.push(`config managerPath ${describeCandidate(config.managerPath)}`);
  if (env.PI_FAMULUS_MANAGER_PATH) tried.push(`PI_FAMULUS_MANAGER_PATH ${describeCandidate(env.PI_FAMULUS_MANAGER_PATH)}`);
  tried.push(describeNativeLookup());
  tried.push(describeCandidate(join(home, "bin", MANAGER_FILE_NAME)));
  tried.push("pi-famulus on PATH");
  return tried.join("; ");
}

/**
 * Resolve an executable regular pi-famulus binary, or null if none is usable.
 * Priority: config.managerPath > PI_FAMULUS_MANAGER_PATH env > npm native package > <home>/bin/pi-famulus > PATH
 * (`pi-famulus.exe` on Windows).
 */
export function resolveManagerPath(
  config: FamulusConfig,
  home: string = getFamulusHome(),
  env: NodeJS.ProcessEnv = process.env,
): string | null {
  if (config.managerPath && managerCandidateProblem(config.managerPath) === null) return config.managerPath;
  const envPath = env.PI_FAMULUS_MANAGER_PATH;
  if (envPath && managerCandidateProblem(envPath) === null) return envPath;
  const native = resolveNativeManagerPath();
  if (native) return native;
  const bundled = join(home, "bin", MANAGER_FILE_NAME);
  if (managerCandidateProblem(bundled) === null) return bundled;
  for (const dir of (env.PATH ?? "").split(delimiter)) {
    if (!dir) continue;
    const candidate = join(dir, MANAGER_FILE_NAME);
    if (managerCandidateProblem(candidate) === null) return candidate;
  }
  return null;
}

/** Mesh identity files in `<stateDir>/mesh`; must equal MEMBERSHIP_FILE / ROOT_KEY_FILE in manager/src/intercom/mesh/identity.rs. */
export const MESH_MEMBERSHIP_FILE = "mesh-membership.bin";
export const MESH_ROOT_KEY_FILE = "mesh-root.pk8";

/**
 * Mirror manager's Config::effective_enabled(): an explicit `enabled` wins; otherwise on once a mesh identity
 * exists in the state directory (`<home>/messaging` unless `stateDir` moves it) or `autoEnable` is set.
 * Nothing auto-enables on Windows: the manager runs no bridge there (bridge_config in manager/src/intercom/mod.rs).
 */
export function effectiveMessagingEnabled(
  home: string,
  config: FamulusConfig,
  platform: NodeJS.Platform = process.platform,
): boolean {
  const messaging = config.messaging;
  if (messaging?.enabled !== undefined) return messaging.enabled;
  if (platform === "win32") return false;
  const stateDir = messaging?.stateDir && isAbsolute(messaging.stateDir) ? messaging.stateDir : join(home, "messaging");
  const meshDir = join(stateDir, "mesh");
  return (
    existsSync(join(meshDir, MESH_MEMBERSHIP_FILE)) ||
    existsSync(join(meshDir, MESH_ROOT_KEY_FILE)) ||
    messaging?.autoEnable === true
  );
}

/** Close the socket on shutdown without aborting hosted work or stopping tasks. */
export function shouldDetachOnShutdown(
  config: FamulusConfig,
  env: NodeJS.ProcessEnv = process.env,
): boolean {
  const flag = env.PI_FAMULUS_DETACH_ON_SHUTDOWN;
  if (flag === "1" || flag === "true") return true;
  if (flag === "0" || flag === "false") return false;
  return config.session?.detachOnShutdown === true;
}
