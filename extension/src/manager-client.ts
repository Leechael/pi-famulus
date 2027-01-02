/**
 * pi-famulus unix socket client (design doc §4.1, protocol §3.3).
 *
 * - Implements §3.1 startup: connect -> spawn via lock; only the daemon's
 *   lifetime-lock holder cleans up stale socket/pid files.
 * - Request/response multiplexing over a single long-lived connection.
 * - Server events dispatched to registered handlers.
 * - On unexpected disconnect: immediate then exponential-backoff reconnect for 27s,
 *   re-hello after reconnect. If all attempts fail the client is marked unavailable
 *   and callers are expected to degrade (bash falls back to local execution).
 */
import type { Conversation } from "./subagent/types.ts";
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
import net from "node:net";
import { StringDecoder } from "node:string_decoder";
import { famulusPaths, MAX_TIMER_DELAY_MS } from "./config-core.ts";
import { realClock, type Clock, type ClockTimer } from "./clock.ts";

const MAX_FRAME_BYTES = 4 * 1024 * 1024; // 4 MiB (§3.3)
const EXTENSION_VERSION = "0.2.11";
export { EXTENSION_VERSION };
// 6: hosted subagents. 7: the extension's messaging bridge (`intercom`
// request plus `intercom`/`intercom_reset` events).
const PROTOCOL = 8;
const HELLO_TIMEOUT_MS = 5000;
const RECONNECT_HELLO_TIMEOUT_MS = 25_000;
const DEFAULT_REQUEST_TIMEOUT_MS = 30000;
// `agent_spawn` and `agent_input` may start a process. The daemon's worst case
// (manager/src/hosted.rs) is 40s: 10s to end the previous process, 15s
// (HANDSHAKE_TIMEOUT) for the new one to be ready and 15s for it to answer the
// input. A shorter timer reports as failed what is then delivered.
const HOSTED_REQUEST_TIMEOUT_MS = 60_000;
// One bounded startup budget: keep waiting for a live child, but only
// respawn when it explicitly reports losing the daemon's lifetime lock.
const STARTUP_WINDOW_MS = 10_000;
const SOCKET_READY_POLL_MS = 50;
const RECONNECT_WINDOW_MS = 27_000;
const RETRY_COOLDOWN_MS = 30000;
const SHUTDOWN_PROBE_TIMEOUT_MS = 2000;
const MANAGER_SHUTTING_DOWN = "manager is shutting down";

// ---------------------------------------------------------------------------
// Protocol types (field names are contractual, see design doc §3.3)
// ---------------------------------------------------------------------------

export type TaskOrigin =
  | { via: "bash-fg" | "bash-bg" | "monitor" }
  | { via: "child-bash"; child_id: string; run_id: string };

export type StopReason = "tui" | "cli" | "tool" | "timeout" | "rate-limit" | "session-end";

export interface StopResult {
  alreadyEnded: { status: string; exitCode: number | null; signal: string | null } | null;
}

export interface ShellSpec {
  path: string;
  args: string[];
  command_transport?: "argv" | "stdin" | "env";
}

export interface StartRequest {
  kind: "shell" | "monitor";
  command: string;
  cwd: string;
  env: Record<string, string>;
  run_in_background?: boolean;
  timeout_ms?: number | null;
  origin?: TaskOrigin;
  /** Human-readable name (monitor description). */
  label?: string;
  /** Resolved Pi shell interpreter override. */
  shell?: ShellSpec;
  /** Optional codemode script lease id for atomic reaping. */
  script_lease?: string;
}

export interface StartResponse {
  task_id: string;
  pid: number;
  queued?: boolean;
  nice?: number;
}

export interface WaitResponse {
  done: boolean;
  exit_code?: number | null;
  queued?: boolean;
  queue_ms?: number;
}

export interface OutputResponse {
  chunk: string;
  next_cursor: number;
  status: string;
  exit_code: number | null;
  total_size: number;
}

export interface TaskRecord {
  task_id: string;
  session_id: string;
  kind: string;
  command: string;
  cwd: string;
  pid: number;
  status: string;
  exit_code: number | null;
  signal: string | null;
  started_at: number;
  ended_at: number | null;
  output_path: string;
  output_size: number;
  origin?: TaskOrigin;
  backgrounded_at?: number;
  end_reason?: string;
  queued?: boolean;
  queue_ms?: number;
  script_lease?: string;
  nice?: number;
}

export interface ListTasksOptions {
  /** Exact task-id lookup filter (scoped to the connection's session). */
  taskIds?: string[];
  /** Exclude subagent `child-bash` shells (`origin.via == "child-bash"`). */
  excludeChildBash?: boolean;
  /** Exclude finished tasks unless named in `includeIds`. */
  runningOnly?: boolean;
  /** Exclude finished tasks whose `ended_at` precedes this epoch-ms cutoff (unless in `includeIds`). */
  endedSinceMs?: number;
  /** Task ids always retained across `excludeChildBash`, `runningOnly`, and `endedSinceMs`. */
  includeIds?: string[];
}

/** Rust-framed logical output. Fingerprints cover full content, not the preview. */
export interface MonitorOutputRecord {
  version: 1;
  kind: "line" | "progress";
  observed_at: number;
  cursor_start: number;
  cursor_end: number;
  preview: string;
  truncated: boolean;
  fingerprint?: string;
  timestamp_fingerprint?: string;
}

/** Server-pushed event (§3.3). Fields beyond `event` depend on the event kind. */
export interface ManagerEvent {
  event:
    | "task_started"
    | "output"
    | "task_exited"
    | "session_rebound"
    | "intercom"
    | "intercom_reset"
    | string;
  task_id?: string;
  kind?: string;
  command?: string;
  pid?: number;
  chunk?: string;
  next_cursor?: number;
  /** Absent on legacy managers/replay fallback; [] means Rust framing is active. */
  monitor_records?: MonitorOutputRecord[];
  /** The daemon left `monitor_records` out to fit a frame; `chunk` is whole. */
  monitor_records_dropped?: number;
  exit_code?: number | null;
  signal?: string | null;
  duration_ms?: number;
  output_path?: string;
  output_size?: number;
  end_reason?: string;
  ts?: number;
  /** Set on task_started when the daemon recorded who asked for the task. */
  origin?: { via: string; child_id?: string; run_id?: string };
  /** An intercom bridge frame (deliver/receipt/idle_notice) for this session. */
  frame?: Record<string, unknown>;
}

export interface MeshDetailStatus {
  state: string;
  reason?: string;
  mesh_id?: string;
  device_fp?: string;
  is_root?: boolean;
  credential_kind?: string;
  credential_not_after_ms?: number;
  listen?: string;
  advertised_addrs?: string[];
  lan_discovery?: string;
}

export interface RelayDetailStatus {
  url: string;
  pin: string;
  state: string;
  reason?: string;
  retry_at_ms?: number;
}

export interface PeerDetailStatus {
  name: string;
  fingerprint: string;
  address: string;
  source: string;
  state: string;
  reason?: string;
  pinned: boolean;
  configured: boolean;
  remote_sessions: number;
}

export interface NetworkStatusOk {
  /** Whether the daemon's messaging bridge is running. A daemon from before `messaging.enabled` was removed reports that setting here. */
  enabled: boolean;
  state: string;
  local_only: boolean;
  name: string;
  machine: string;
  error?: string;
  mesh?: MeshDetailStatus;
  relay?: RelayDetailStatus;
  peers: PeerDetailStatus[];
}

export interface ReloadMessagingOk {
  state: string;
  error?: string;
}

export class ManagerError extends Error {
  readonly code: string;
  constructor(code: string, message: string) {
    super(message);
    this.name = "ManagerError";
    this.code = code;
  }
}

/**
 * A daemon's refusal of what a request assumed about the child's conversation,
 * said so that the reader knows nothing arrived; any other error as it is.
 */
export function explainRefusal(childId: string, error: unknown): unknown {
  if (!(error instanceof ManagerError)) return error;
  const why = error.code === "E_NO_SESSION" ? "there is no conversation of it to continue"
    : error.code === "E_SESSION_EXISTS" ? "it may already have a conversation, so its task was not sent again"
    : undefined;
  if (!why) return error;
  return new ManagerError(
    error.code,
    `nothing was delivered to subagent ${childId}: ${why} (${error.code}: ${error.message}). Resume it to try again from its current state.`,
  );
}

export interface ManagerClientOptions {
  home: string;
  sessionId: string;
  managerPath: string | null;
  piPid?: number;
  /** Session working directory, sent on hello (optional; older managers ignore it). */
  cwd?: string;
  /** `parent` for a pi session, `child` for pi-famulus inside a hosted subagent. */
  role?: "parent" | "child";
  childId?: string;
  token?: string;
  /** Pi session file this process has open. */
  sessionFile?: string;
  /** Never connect, and so never spawn a daemon or send a request (one-shot pi). */
  disabled?: boolean;
  /** Called after every successful hello, the first and each reconnect. */
  onRegistered?: () => void;
  log?: (message: string) => void;
  clock?: Clock;
}

export interface LastUpgrade {
  at: number;
  ok: boolean;
  from_version: string;
  to_version?: string;
  error?: string;
  trigger: string;
}

export interface ManagerStatusResponse {
  generation?: number;
  last_upgrade?: LastUpgrade | null;
  /** The messaging bridge's mesh state; absent from older managers. */
  messaging?: MessagingStatus;
  /** Ids of the live hosted children; absent means unknown (an older manager), not none. */
  warm_agents?: string[];
}

export interface MessagingStatus {
  /** `inactive`, `localOnly`, `active`, or `unavailable` (bridge failed to start). `localOnly` is also a machine with no mesh identity, no relay and no mesh peers configured. */
  state: string;
  /** `messaging.name`, or the hostname when it is unset. */
  name: string;
  /** Number of connected mesh peers. */
  connected_peers?: number;
  /** Bridge startup or mesh identity/listener error. */
  error?: string;
}

type ClientState = "disconnected" | "connected" | "unavailable";

type EventHandler = (event: ManagerEvent) => void;

interface SpawnAttempt {
  failure?: Error;
  contended: boolean;
  output: string;
  dispose(): void;
}

interface PendingRequest {
  resolve: (value: Record<string, unknown>) => void;
  reject: (err: Error) => void;
  timer?: ClockTimer;
  retryTimer?: ClockTimer;
  message: Record<string, unknown>;
  timeoutMs: number;
  retryable: boolean;
  requestId?: string;
  removeAbortListener?: () => void;
}

/** Reassembles `u32 BE length + JSON` frames from a byte stream. */
class FrameDecoder {
  private buf: Buffer = Buffer.alloc(0);

  push(data: Buffer): Record<string, unknown>[] {
    this.buf = this.buf.length === 0 ? data : Buffer.concat([this.buf, data]);
    const messages: Record<string, unknown>[] = [];
    while (this.buf.length >= 4) {
      const len = this.buf.readUInt32BE(0);
      if (len > MAX_FRAME_BYTES) {
        throw new Error(`pi-famulus frame too large: ${len} bytes`);
      }
      if (this.buf.length < 4 + len) break;
      const payload = this.buf.subarray(4, 4 + len).toString("utf8");
      this.buf = this.buf.subarray(4 + len);
      messages.push(JSON.parse(payload) as Record<string, unknown>);
    }
    return messages;
  }

  reset(): void {
    this.buf = Buffer.alloc(0);
  }
}

function encodeFrame(message: Record<string, unknown>): Buffer {
  const payload = Buffer.from(JSON.stringify(message), "utf8");
  const header = Buffer.alloc(4);
  header.writeUInt32BE(payload.length, 0);
  return Buffer.concat([header, payload]);
}

function pidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    // EPERM means the process exists but we cannot signal it.
    return (err as NodeJS.ErrnoException).code === "EPERM";
  }
}

/**
 * O_EXCL pid-file lock used by the extension while spawning the daemon.
 * The Rust CLI uses an fd-lock on the same path and leaves an empty file after
 * release — treat empty / non-pid / dead-pid contents as stale and break them.
 * Exported for unit tests.
 */
export function tryAcquireSpawnLockFile(lockPath: string, pid: number = process.pid): boolean {
  for (let attempt = 0; attempt < 3; attempt++) {
    try {
      writeFileSync(lockPath, String(pid), { flag: "wx" });
      return true;
    } catch (err) {
      if ((err as NodeJS.ErrnoException).code !== "EEXIST") return false;
      let stale = false;
      try {
        const raw = readFileSync(lockPath, "utf8").trim();
        const holderPid = Number.parseInt(raw, 10);
        // Empty (Rust leftover), unparseable, or dead holder → reclaim.
        stale = raw === "" || !Number.isFinite(holderPid) || !pidAlive(holderPid);
      } catch {
        stale = true;
      }
      if (!stale) return false;
      try {
        unlinkSync(lockPath);
      } catch {
        return false;
      }
    }
  }
  return false;
}

export function releaseSpawnLockFile(lockPath: string): void {
  try {
    unlinkSync(lockPath);
  } catch {
    // already gone
  }
}

function delay(clock: Clock, ms: number): Promise<void> {
  // These awaited timers intentionally remain ref'd; an unref'd handshake
  // timer can let print-mode pi exit before the manager connection completes.
  return clock.sleep(ms);
}

const TAKEN_OVER = "the session was taken over by another connection";

export class ManagerClient {
  private readonly home: string;
  private readonly sessionId: string;
  private managerPath: string | null;
  private readonly piPid: number;
  private readonly cwd: string | undefined;
  private readonly role: "parent" | "child";
  private readonly childId: string | undefined;
  private readonly token: string | undefined;
  private readonly sessionFile: string | undefined;
  private readonly disabled: boolean;
  private readonly onRegistered: (() => void) | undefined;
  private readonly log: (message: string) => void;
  private readonly clock: Clock;

  private socket: net.Socket | null = null;
  private decoder = new FrameDecoder();
  private pending = new Map<string, PendingRequest>();
  private queuedRequests = new Set<PendingRequest>();
  private helloWaiter: { resolve: () => void; reject: (err: Error) => void } | null = null;
  private eventHandlers = new Set<EventHandler>();
  private reconnectHandlers = new Set<() => void>();
  private protocolLevel_ = 0;
  private daemonInfo: { version: string; pid: number } | null = null;
  private state: ClientState = "disconnected";
  private intentionalClose = false;
  private rebound = false;
  private reconnecting: Promise<void> | null = null;
  /** One in-flight connect shared by session_start and ensureAvailable. */
  private connecting: Promise<boolean> | null = null;
  private lastFailureAt = 0;
  private lastFailureMessage = "";

  constructor(options: ManagerClientOptions) {
    this.home = options.home;
    this.sessionId = options.sessionId;
    this.managerPath = options.managerPath;
    this.piPid = options.piPid ?? process.pid;
    this.cwd = options.cwd;
    this.role = options.role ?? "parent";
    this.childId = options.childId;
    this.token = options.token;
    this.sessionFile = options.sessionFile;
    this.disabled = options.disabled ?? false;
    this.onRegistered = options.onRegistered;
    this.log = options.log ?? (() => {});
    this.clock = options.clock ?? realClock;
  }

  private now(): number {
    return this.clock.now();
  }

  isAvailable(): boolean {
    return this.state === "connected";
  }

  /** Whether a newer connection took over this session (`session_rebound`). */
  isRebound(): boolean {
    return this.rebound;
  }

  /** A binary found after construction. The first path wins. */
  useManagerPath(path: string): void {
    if (!this.managerPath) this.managerPath = path;
  }

  /** Maximum protocol level reported by the connected manager; 0 means unknown/legacy. */
  protocolLevel(): number {
    return this.protocolLevel_;
  }

  /** Version and pid the connected daemon reported on hello; null before the first hello. */
  managerInfo(): { version: string; pid: number } | null {
    return this.daemonInfo;
  }

  /** Last connect/reconnect failure reason (empty when never failed / currently connected). */
  lastError(): string {
    return this.lastFailureMessage;
  }

  /**
   * Ensure a live connection, used by tools before issuing requests.
   * When previously marked unavailable, a single retry is allowed after a
   * cooldown so a recovered manager is picked up without hot-looping.
   */
  async ensureAvailable(): Promise<boolean> {
    if (this.state === "connected") return true;
    if (this.connecting) return this.connecting;
    if (this.reconnecting) {
      await this.reconnecting;
      return this.isAvailable();
    }
    if (this.state === "unavailable" && this.now() - this.lastFailureAt < RETRY_COOLDOWN_MS) {
      return false;
    }
    return this.connect();
  }

  onEvent(handler: EventHandler): () => void {
    this.eventHandlers.add(handler);
    return () => this.eventHandlers.delete(handler);
  }

  /** Fired after a successful reconnect (post re-hello); used to re-subscribe watches. */
  onReconnect(handler: () => void): () => void {
    this.reconnectHandlers.add(handler);
    return () => this.reconnectHandlers.delete(handler);
  }

  /**
   * Connect to the manager, spawning it if necessary (§3.1 flow).
   * Returns true when connected and hello completed. A client whose session was
   * taken over does not connect again: its hello would take the session back.
   */
  async connect(): Promise<boolean> {
    // The only way to the daemon: no socket, so no request leaves this process.
    if (this.disabled) return false;
    if (this.state === "connected") return true;
    if (this.connecting) return this.connecting;
    if (this.rebound) {
      this.lastFailureMessage = TAKEN_OVER;
      return false;
    }
    this.intentionalClose = false;
    let run!: Promise<boolean>;
    run = (async (): Promise<boolean> => {
      try {
        await this.connectFlow();
        this.checkStartupOpen();
        // Taken over as it connected: as after a reconnect, nothing queued goes out.
        if (this.rebound) {
          this.detachSocket();
          this.state = "disconnected";
          this.lastFailureMessage = TAKEN_OVER;
          this.failAllPending(new Error("pi-famulus connection lost"));
          return false;
        }
        this.state = "connected";
        this.lastFailureMessage = "";
        // Requests made while this connect was under way.
        this.resendPending();
        this.notifyRegistered();
        return true;
      } catch (err) {
        this.state = this.intentionalClose ? "disconnected" : "unavailable";
        this.lastFailureAt = this.now();
        this.lastFailureMessage = this.startupFailureDetails((err as Error).message);
        this.log(`connect failed: ${this.lastFailureMessage}`);
        // A running reconnect still owns what is queued.
        if (!this.reconnecting) this.failAllPending(new Error("pi-famulus not connected"));
        return false;
      } finally {
        if (this.connecting === run) this.connecting = null;
      }
    })();
    this.connecting = run;
    return run;
  }

  private notifyRegistered(): void {
    try {
      this.onRegistered?.();
    } catch (err) {
      this.log(`registered handler error: ${(err as Error).message}`);
    }
  }

  /** Graceful session shutdown: stop all tasks of this session, then disconnect. */
  async shutdownSession(): Promise<string[]> {
    const res = await this.request({ type: "shutdown_session" });
    return (res.stopped as string[] | undefined) ?? [];
  }

  async start(req: StartRequest): Promise<StartResponse> {
    const res = await this.request({ type: "start", ...req, key: randomUUID() });
    return {
      task_id: res.task_id as string,
      pid: res.pid as number,
      ...(res.queued === true ? { queued: true } : {}),
      ...(typeof res.nice === "number" ? { nice: res.nice } : {}),
    };
  }

  async revokeScriptLease(leaseId: string): Promise<{ cancelled_queued: number; stopped_running: number }> {
    const res = await this.request({ type: "revoke_script_lease", lease_id: leaseId });
    return {
      cancelled_queued: typeof res.cancelled_queued === "number" ? res.cancelled_queued : 0,
      stopped_running: typeof res.stopped_running === "number" ? res.stopped_running : 0,
    };
  }

  async wait(taskId: string, budgetMs: number): Promise<WaitResponse> {
    const rawTimeout = budgetMs + 15000;
    const timeoutMs = Number.isFinite(rawTimeout) && rawTimeout > 0
      ? Math.min(Math.max(rawTimeout, 15000), MAX_TIMER_DELAY_MS)
      : MAX_TIMER_DELAY_MS;
    const res = await this.request(
      { type: "wait", task_id: taskId, budget_ms: budgetMs },
      timeoutMs,
    );
    return {
      done: res.done === true,
      exit_code: (res.exit_code as number | null) ?? null,
      ...(res.queued === true ? { queued: true } : {}),
      ...(typeof res.queue_ms === "number" ? { queue_ms: res.queue_ms } : {}),
    };
  }

  async output(taskId: string, cursor: number, maxBytes: number): Promise<OutputResponse> {
    const res = await this.request({
      type: "output",
      task_id: taskId,
      cursor,
      max_bytes: maxBytes,
    });
    return {
      chunk: (res.chunk as string) ?? "",
      next_cursor: (res.next_cursor as number) ?? cursor,
      status: (res.status as string) ?? "unknown",
      exit_code: (res.exit_code as number | null) ?? null,
      total_size: (res.total_size as number) ?? 0,
    };
  }

  async markBackground(taskId: string): Promise<void> {
    await this.request({ type: "mark_background", task_id: taskId });
  }

  /** `alreadyEnded` is set when the task had ended and nothing was signalled. */
  async stop(taskId: string, reason: StopReason = "tool"): Promise<StopResult> {
    const res = await this.request({ type: "stop", task_id: taskId, reason });
    const ended = (res as { already_ended?: { status?: unknown; exit_code?: unknown; signal?: unknown } } | undefined)?.already_ended;
    if (!ended || typeof ended.status !== "string") return { alreadyEnded: null };
    return {
      alreadyEnded: {
        status: ended.status,
        exitCode: typeof ended.exit_code === "number" ? ended.exit_code : null,
        signal: typeof ended.signal === "string" ? ended.signal : null,
      },
    };
  }

  async list(all = false, options?: ListTasksOptions): Promise<TaskRecord[]> {
    const base: Record<string, unknown> = { type: "list", all, paged: true };
    if (options?.taskIds !== undefined) base.task_ids = options.taskIds;
    if (options?.excludeChildBash) base.exclude_child_bash = true;
    if (options?.runningOnly) base.running_only = true;
    if (typeof options?.endedSinceMs === "number") base.ended_since_ms = options.endedSinceMs;
    if (options?.includeIds && options.includeIds.length > 0) base.include_ids = options.includeIds;

    const tasks: TaskRecord[] = [];
    let after: string | undefined;
    for (;;) {
      const res = await this.request(after === undefined ? base : { ...base, after });
      const page = (res.tasks as TaskRecord[] | undefined) ?? [];
      tasks.push(...page);
      const next = typeof res.next === "string" && res.next.length > 0 ? res.next : undefined;
      if (!next || next === after) break;
      after = next;
    }
    return tasks;
  }

  async acquireAgent(
    childId: string,
    workKind = "other",
    signal?: AbortSignal,
  ): Promise<{ granted: boolean; rejection?: string; queuedBehind?: number }> {
    if (signal?.aborted) throw new Error("subagent admission cancelled");
    const message: Record<string, unknown> = { type: "acquire_agent", child_id: childId };
    if (this.protocolLevel_ >= 5) message.work_kind = workKind;
    // Protocol 4 has no cancel frame. Keep its immediate acquire correlated so
    // admission can release a grant that arrives after the generation aborts.
    const res = await this.request(message, DEFAULT_REQUEST_TIMEOUT_MS, this.protocolLevel_ >= 5 ? signal : undefined, true);
    return {
      granted: res.granted === true,
      ...(typeof res.rejection === "string" ? { rejection: res.rejection } : {}),
      ...(typeof res.queued_behind === "number" ? { queuedBehind: res.queued_behind } : {}),
    };
  }

  async releaseAgent(childId: string): Promise<void> {
    await this.request({ type: "release_agent", child_id: childId });
  }

  requireHostedProtocol(): void {
    if (this.protocolLevel_ < 6) {
      throw new Error(
        "this pi-famulus daemon does not host subagents (protocol " +
          `${this.protocolLevel_}; need 6). Restart pi so it starts the current daemon.`,
      );
    }
  }

  async agentSpawn(input: {
    childId: string;
    runId: string;
    name: string;
    argv: string[];
    cwd: string;
    env: Record<string, string>;
    conversation: Conversation;
    sessionFile?: string;
  }): Promise<Record<string, unknown>> {
    this.requireHostedProtocol();
    return this.request({
      type: "agent_spawn",
      child_id: input.childId,
      run_id: input.runId,
      name: input.name,
      argv: input.argv,
      cwd: input.cwd,
      env: input.env,
      conversation: input.conversation,
      ...(input.sessionFile ? { session_file: input.sessionFile } : {}),
    }, HOSTED_REQUEST_TIMEOUT_MS).catch((error: unknown) => {
      throw explainRefusal(input.childId, error);
    });
  }

  async agentInput(childId: string, op: string, text: string, source: string, conversation: Conversation, since?: string): Promise<Record<string, unknown>> {
    this.requireHostedProtocol();
    return this.request({
      type: "agent_input",
      child_id: childId,
      op,
      text,
      source,
      conversation,
      ...(since ? { since } : {}),
    }, HOSTED_REQUEST_TIMEOUT_MS).catch((error: unknown) => {
      throw explainRefusal(childId, error);
    });
  }

  async agentWatch(childId: string): Promise<void> {
    this.requireHostedProtocol();
    await this.request({ type: "agent_watch", child_id: childId });
  }

  async agentUnwatch(childId: string): Promise<void> {
    this.requireHostedProtocol();
    await this.request({ type: "agent_unwatch", child_id: childId });
  }

  async agentPeers(): Promise<Array<{ childId: string; name: string; runId: string; activity: string; residency: string }>> {
    this.requireHostedProtocol();
    const res = await this.request({ type: "agent_peers" });
    const peers = Array.isArray(res.peers) ? res.peers : [];
    return peers.flatMap((peer) => {
      if (!peer || typeof peer !== "object") return [];
      const row = peer as Record<string, unknown>;
      if (typeof row.child_id !== "string") return [];
      return [{
        childId: row.child_id,
        name: typeof row.name === "string" ? row.name : row.child_id,
        runId: typeof row.run_id === "string" ? row.run_id : "",
        activity: typeof row.activity === "string" ? row.activity : "idle",
        residency: typeof row.residency === "string" ? row.residency : "",
      }];
    });
  }

  async agentPark(childId: string): Promise<void> {
    this.requireHostedProtocol();
    await this.request({ type: "agent_park", child_id: childId });
  }

  async agentTakeover(childId: string): Promise<void> {
    this.requireHostedProtocol();
    await this.request({ type: "agent_takeover", child_id: childId });
  }

  async hostedLookup(query: { sessionId?: string; sessionFile?: string }): Promise<Record<string, unknown> | null> {
    if (this.protocolLevel_ < 6) return null;
    const res = await this.request({
      type: "hosted_lookup",
      ...(query.sessionId ? { session_id: query.sessionId } : {}),
      ...(query.sessionFile ? { session_file: query.sessionFile } : {}),
    });
    const hosted = res.hosted;
    return hosted && typeof hosted === "object" ? hosted as Record<string, unknown> : null;
  }

  async agentComms(requestId: string, reason: string, message: string): Promise<string> {
    this.requireHostedProtocol();
    const res = await this.request({ type: "agent_comms", request_id: requestId, reason, message }, 11 * 60 * 1000);
    return typeof res.reply === "string" ? res.reply : "";
  }

  async agentCommsReply(requestId: string, childId: string, message: string): Promise<void> {
    this.requireHostedProtocol();
    await this.request({ type: "agent_comms_reply", request_id: requestId, child_id: childId, message });
  }

  async agentUiResponse(childId: string, rpcId: string, value: Record<string, unknown>, cancelled: boolean): Promise<void> {
    this.requireHostedProtocol();
    await this.request({ type: "agent_ui_response", child_id: childId, rpc_id: rpcId, value, cancelled });
  }

  async agentCache(expiresAt: number | null, tier: string | null, lifetimeMs: number | null): Promise<void> {
    if (this.protocolLevel_ < 6) return;
    await this.request({
      type: "agent_cache",
      ...(expiresAt !== null ? { expires_at: expiresAt } : {}),
      ...(tier ? { tier } : {}),
      ...(lifetimeMs !== null ? { lifetime_ms: lifetimeMs } : {}),
    });
  }

  /** The extension's messaging bridge: one intercom client-protocol op
   * (register/send/list/receipt/…). Protocol 7+; rejected by older managers. */
  async intercom(op: Record<string, unknown>): Promise<Record<string, unknown>> {
    if (this.protocolLevel_ < 7) {
      throw new ManagerError(
        "E_VERSION",
        "this pi-famulus daemon does not serve cross-session messaging (protocol " +
          `${this.protocolLevel_}; need 7). Restart pi so it starts the current daemon.`,
      );
    }
    // A send answers only once a large body has crossed a slow link: the
    // daemon waits up to 80s for that, so wait longer than the daemon does.
    return this.request({ type: "intercom", op }, op.op === "send" ? 120_000 : DEFAULT_REQUEST_TIMEOUT_MS);
  }

  /** Daemon status, including optional in-place upgrade metadata. The session
   * list is not asked for: nothing here reads it, and it grows with the daemon. */
  async status(): Promise<ManagerStatusResponse> {
    const res = await this.request({ type: "status", include_sessions: false });
    return {
      ...(typeof res.generation === "number" ? { generation: res.generation } : {}),
      ...(res.last_upgrade && typeof res.last_upgrade === "object"
        ? { last_upgrade: res.last_upgrade as LastUpgrade }
        : {}),
      ...(res.messaging && typeof res.messaging === "object"
        ? { messaging: res.messaging as MessagingStatus }
        : {}),
      ...(Array.isArray(res.warm_agents) && res.warm_agents.every((id) => typeof id === "string")
        ? { warm_agents: res.warm_agents as string[] }
        : {}),
    };
  }

  /** Ask the daemon to wake configured mesh dialers now. */
  async messagingReconnect(): Promise<void> {
    await this.request({ type: "messaging_reconnect" });
  }

  /** Detailed network (mesh & relay) status. */
  async networkStatus(): Promise<NetworkStatusOk> {
    return (await this.request({ type: "network_status" })) as unknown as NetworkStatusOk;
  }

  /** Hot-reload messaging/mesh/relay config in the running daemon. */
  async reloadMessaging(): Promise<ReloadMessagingOk> {
    return (await this.request({ type: "reload_messaging" })) as unknown as ReloadMessagingOk;
  }

  async watch(taskId: string): Promise<void> {
    await this.request({ type: "watch", task_id: taskId });
  }

  async unwatch(taskId: string): Promise<void> {
    await this.request({ type: "unwatch", task_id: taskId });
  }

  /** Close the connection without reconnecting. */
  async close(): Promise<void> {
    this.intentionalClose = true;
    this.state = "disconnected";
    this.eventHandlers.clear();
    this.reconnectHandlers.clear();
    this.failAllPending(new Error("manager client closed"));
    const socket = this.socket;
    this.socket = null;
    if (socket) {
      socket.removeAllListeners();
      socket.end();
      socket.destroy();
    }
  }

  // -------------------------------------------------------------------------
  // Startup flow (§3.1)
  // -------------------------------------------------------------------------

  private checkStartupOpen(): void {
    if (this.intentionalClose) throw new Error("manager client closed");
  }

  private async connectFlow(helloTimeoutMs = HELLO_TIMEOUT_MS, outerDeadline = Infinity): Promise<void> {
    const paths = famulusPaths(this.home);
    const deadline = Math.min(outerDeadline, this.now() + Math.max(STARTUP_WINDOW_MS, helloTimeoutMs));
    let shutdownObserved = false;
    let retryDelayMs = 100;
    let lastReason = "";
    for (;;) {
      this.checkStartupOpen();
      if (this.now() >= deadline) throw new Error(`pi-famulus startup deadline exhausted: ${lastReason}`);
      const probeMs = shutdownObserved ? SHUTDOWN_PROBE_TIMEOUT_MS : helloTimeoutMs;
      try {
        await this.connectAndHello(paths.socket, Math.min(probeMs, deadline - this.now()));
        return;
      } catch (err) {
        lastReason = (err as Error).message;
        if (!(err instanceof HelloError)) {
          // Nobody listening: the daemon's lifetime lock safely arbitrates
          // any spawn, including a retiring owner whose files are gone.
          await this.ensureSocketReady(paths.socket, paths.spawnLock, deadline);
          continue;
        }
        if (err.message === `E_INTERNAL: ${MANAGER_SHUTTING_DOWN}`) shutdownObserved = true;
        else if (!shutdownObserved || !err.transportFailure) throw err;
        // Only a known shutdown permits retrying a stalled/lost handshake.
        // Re-probe instead of trusting pid liveness: that pid may be stale,
        // and another client may already have started a healthy successor.
      }
      await delay(this.clock, Math.min(retryDelayMs, Math.max(0, deadline - this.now())));
      retryDelayMs = Math.min(retryDelayMs * 2, 1000);
    }
  }

  private async ensureSocketReady(socketPath: string, spawnLock: string, deadline: number): Promise<void> {
    // The home directory may not exist yet on a fresh machine.
    mkdirSync(this.home, { recursive: true });
    let contentionDelayMs = 100;
    let lastContention = "";
    for (;;) {
      this.checkStartupOpen();
      if (this.now() >= deadline) throw new Error(`pi-famulus startup deadline exhausted${lastContention ? ` after contention: ${lastContention}` : ""}`);
      const acquired = this.tryAcquireSpawnLock(spawnLock);
      let attempt: SpawnAttempt | undefined;
      try {
        if (acquired) attempt = this.spawnManager();
        await this.waitForSocket(socketPath, deadline - this.now(), attempt);
        break;
      } catch (err) {
        // A daemon that lost manager.lock exits successfully, but did NOT
        // start our successor. Retry only this explicit contention state.
        if (!attempt?.contended || this.now() >= deadline) throw err;
        lastContention = attempt.failure?.message ?? "daemon lifetime lock held";
        this.log(`startup contention: ${lastContention}; retrying after ${contentionDelayMs}ms`);
      } finally {
        attempt?.dispose();
        if (acquired) this.releaseSpawnLock(spawnLock);
      }
      await delay(this.clock, Math.min(contentionDelayMs, deadline - this.now()));
      contentionDelayMs = Math.min(contentionDelayMs * 2, 1000);
    }
  }

  private startupFailureDetails(reason: string): string {
    const paths = famulusPaths(this.home);
    let managerPid = "missing/unreadable";
    let spawnHolder = "missing/unreadable";
    const describePid = (pid: number) => `${pid} (${pidAlive(pid) ? "alive" : "dead"})`;
    try {
      const info = JSON.parse(readFileSync(paths.pidFile, "utf8")) as { pid?: number };
      if (typeof info.pid === "number") managerPid = describePid(info.pid);
    } catch { /* diagnostic only */ }
    try {
      const raw = readFileSync(paths.spawnLock, "utf8").trim();
      spawnHolder = /^\d+$/.test(raw) ? describePid(Number(raw)) : "empty/non-pid";
    } catch { /* diagnostic only */ }
    return `${reason}; home=${this.home}; binary=${this.managerPath ?? "missing"}; socket=${existsSync(paths.socket) ? "present" : "missing"}; manager.pid=${managerPid}; spawn.lock=${spawnHolder}`;
  }

  /**
   * Exclusive create of manager.spawn.lock with our pid as contents.
   * Compatible with the Rust CLI's fd-lock on the same path: that lock leaves
   * an empty file behind after release, which must not look like a live hold.
   * Returns false only when another live holder (numeric pid still alive) owns it.
   */
  private tryAcquireSpawnLock(lockPath: string): boolean {
    return tryAcquireSpawnLockFile(lockPath, process.pid);
  }

  private releaseSpawnLock(lockPath: string): void {
    releaseSpawnLockFile(lockPath);
  }

  private spawnManager(): SpawnAttempt {
    if (!this.managerPath) {
      throw new Error("pi-famulus binary not found (set managerPath in config.json or PI_FAMULUS_MANAGER_PATH)");
    }
    // Pass --home explicitly: relying on PI_FAMULUS_HOME env inheritance breaks when
    // this.home came from an explicit override rather than the environment.
    // A hosted child can be the one that starts the daemon, and what the daemon
    // starts later must not take itself for that child.
    const env = { ...process.env };
    delete env.PI_FAMULUS_CHILD_ID;
    delete env.PI_FAMULUS_CHILD_TOKEN;
    const child = spawn(this.managerPath, ["--home", this.home, "daemon"], {
      detached: true,
      stdio: ["ignore", "pipe", "pipe"],
      env,
    });
    const streams = [child.stdout, child.stderr];
    // Each pipe owns its partial UTF-8 bytes; interleaved streams cannot share carry.
    const decoders = streams.map(() => new StringDecoder("utf8"));
    const attempt: SpawnAttempt = {
      contended: false,
      output: "",
      dispose: () => {
        // Keep draining detached daemon pipes without keeping pi alive.
        // Closing a live child's reader would turn a later write into SIGPIPE.
        streams.forEach((stream, index) => {
          stream?.off("data", captures[index]);
          stream?.resume();
          (stream as net.Socket | null)?.unref?.();
        });
      },
    };
    const append = (text: string) => {
      const tail = (attempt.output + text).slice(-2048);
      // A UTF-16 bound must not retain just the low half of a surrogate pair.
      const first = tail.charCodeAt(0);
      attempt.output = first >= 0xdc00 && first <= 0xdfff ? tail.slice(1) : tail;
    };
    const captures = decoders.map((decoder) => (data: Buffer) => append(decoder.write(data)));
    streams.forEach((stream, index) => stream?.on("data", captures[index]));
    child.unref();
    child.on("error", (err) => { attempt.failure = new Error(`manager spawn failed: ${err.message}`); });
    // 'close' follows stdio EOF; 'exit' alone may precede the contention line.
    child.on("close", (code, signal) => {
      for (const decoder of decoders) append(decoder.end());
      attempt.contended = code === 0 && attempt.output.includes("pi-famulus already running");
      attempt.failure = new Error(`manager exited before socket ready (code=${code}, signal=${signal}): ${attempt.output.trim()}`);
    });
    return attempt;
  }

  private async waitForSocket(socketPath: string, timeoutMs: number, attempt?: SpawnAttempt): Promise<void> {
    const deadline = this.now() + timeoutMs;
    for (;;) {
      this.checkStartupOpen();
      // A named pipe is not a file: existsSync does not see it, connecting does.
      if (process.platform === "win32" || existsSync(socketPath)) {
        const ok = await this.openSocket(socketPath, Math.min(SOCKET_READY_POLL_MS, Math.max(0, deadline - this.now())))
          .then((probe) => { probe.destroy(); return true; }, () => false);
        if (ok) return;
      }
      if (attempt?.failure) throw attempt.failure;
      if (this.now() >= deadline) {
        throw new Error(`timed out waiting for pi-famulus socket (spawn=${attempt ? "running" : "other holder"}${attempt?.output ? `, output=${attempt.output.trim()}` : ""})`);
      }
      await delay(this.clock, Math.min(SOCKET_READY_POLL_MS, deadline - this.now()));
    }
  }

  // -------------------------------------------------------------------------
  // Connection / protocol internals
  // -------------------------------------------------------------------------

  private openSocket(socketPath: string, timeoutMs: number): Promise<net.Socket> {
    return new Promise((resolve, reject) => {
      const socket = net.connect(socketPath);
      const timer = this.clock.setTimeout(() => {
        socket.destroy();
        reject(new Error("timed out connecting to pi-famulus socket"));
      }, Math.max(0, timeoutMs));
      socket.once("connect", () => { this.clock.clearTimeout(timer); resolve(socket); });
      socket.once("error", (err) => {
        this.clock.clearTimeout(timer);
        socket.destroy();
        reject(err);
      });
    });
  }

  private async connectAndHello(socketPath: string, helloTimeoutMs = HELLO_TIMEOUT_MS): Promise<void> {
    const deadline = this.now() + Math.max(0, helloTimeoutMs);
    const socket = await this.openSocket(socketPath, helloTimeoutMs);
    if (this.intentionalClose) {
      socket.destroy();
      this.checkStartupOpen();
    }
    this.attachSocket(socket);
    try {
      await this.hello(Math.max(0, deadline - this.now()));
    } catch (err) {
      this.detachSocket();
      const reason = err instanceof ManagerError ? `${err.code}: ${err.message}` : (err as Error).message;
      throw new HelloError(reason, !(err instanceof ManagerError));
    }
  }

  private attachSocket(socket: net.Socket): void {
    const previous = this.socket;
    if (previous && previous !== socket) {
      // Drop the old socket's handlers before it can close and tear down the new one.
      previous.removeAllListeners();
      previous.destroy();
    }
    this.socket = socket;
    this.decoder.reset();
    socket.on("data", (data) => {
      if (this.socket !== socket) return;
      this.onData(data);
    });
    socket.on("close", () => {
      if (this.socket !== socket) return;
      this.onClose();
    });
    socket.on("error", (err) => {
      if (this.socket !== socket) return;
      this.log(`socket error: ${err.message}`);
    });
  }

  private detachSocket(): void {
    const socket = this.socket;
    this.socket = null;
    if (socket) {
      socket.removeAllListeners();
      socket.destroy();
    }
  }

  private hello(timeoutMs = HELLO_TIMEOUT_MS): Promise<void> {
    const socket = this.socket;
    if (!socket) return Promise.reject(new Error("no socket"));
    // The id is included so a manager that echoes request ids resolves via the
    // pending map; otherwise the first unnamed response settles the waiter.
    const id = randomUUID();
    return new Promise<void>((resolve, reject) => {
      const done = (err?: Error) => {
        this.clock.clearTimeout(timer);
        this.pending.delete(id);
        this.helloWaiter = null;
        if (err) reject(err);
        else resolve();
      };
      const timer = this.clock.setTimeout(() => done(new Error("hello timed out")), timeoutMs);
      this.helloWaiter = { resolve: () => done(), reject: (err) => done(err) };
      this.pending.set(id, {
        resolve: () => done(), reject: (err) => done(err), timer,
        message: { type: "hello" }, timeoutMs, retryable: false, requestId: id,
      });
      socket.write(
        encodeFrame({
          v: 1,
          id,
          type: "hello",
          client_kind: "extension",
          session_id: this.sessionId,
          pi_pid: this.piPid,
          ...(this.cwd ? { cwd: this.cwd } : {}),
          extension_version: EXTENSION_VERSION,
          protocol: PROTOCOL,
          role: this.role,
          ...(this.sessionFile ? { session_file: this.sessionFile } : {}),
          ...(this.childId ? { child_id: this.childId } : {}),
          ...(this.token ? { token: this.token } : {}),
        }),
      );
    });
  }

  private onData(data: Buffer): void {
    let messages: Record<string, unknown>[];
    try {
      messages = this.decoder.push(data);
    } catch (err) {
      this.log(`protocol error: ${(err as Error).message}`);
      // Preserve the actual handshake failure before onClose replaces it
      // with a generic connection-lost error.
      this.helloWaiter?.reject(new ManagerError("E_PROTOCOL", (err as Error).message));
      this.detachSocket();
      this.onClose();
      return;
    }
    for (const msg of messages) {
      this.dispatch(msg);
    }
  }

  private dispatch(msg: Record<string, unknown>): void {
    if (msg.type === "event") {
      const event = msg as unknown as ManagerEvent;
      if (event.event === "session_rebound") {
        // Only the socket that is still current lost the session. A stale
        // hello's rebound must not disable reconnect on the winning socket.
        this.rebound = true;
      }
      for (const handler of this.eventHandlers) {
        try {
          handler(event);
        } catch (err) {
          this.log(`event handler error: ${(err as Error).message}`);
        }
      }
      return;
    }
    const id = msg.id as string | undefined;
    if (id && this.pending.has(id)) {
      this.settle(id, msg);
      return;
    }
    if (this.helloWaiter && typeof msg.ok === "boolean") {
      // Unnamed response: correlate by order with the outstanding hello.
      if (msg.ok === true) {
        this.recordDaemonInfo(msg);
        this.helloWaiter.resolve();
      }
      else this.helloWaiter.reject(errorFromResponse(msg));
      this.helloWaiter = null;
      return;
    }
    this.log(`unmatched message: ${JSON.stringify(msg).slice(0, 200)}`);
  }

  private recordDaemonInfo(hello: Record<string, unknown>): void {
    this.daemonInfo = {
      version: typeof hello.version === "string" ? hello.version : "unknown",
      pid: typeof hello.pid === "number" ? hello.pid : 0,
    };
  }

  private settle(id: string, msg: Record<string, unknown>): void {
    const entry = this.pending.get(id);
    if (!entry) return;
    this.pending.delete(id);
    if (entry.timer !== undefined) this.clock.clearTimeout(entry.timer);
    if (entry.retryTimer !== undefined) this.clock.clearInterval(entry.retryTimer);
    entry.removeAbortListener?.();
    if (msg.ok === true) {
      if (entry.message.type === "hello") {
        const serverMaximum = typeof msg.protocol === "number" ? msg.protocol : 0;
        this.protocolLevel_ = Math.min(PROTOCOL, serverMaximum);
        this.recordDaemonInfo(msg);
      }
      entry.resolve(msg);
    } else {
      entry.reject(errorFromResponse(msg));
    }
  }

  private request(
    msg: Record<string, unknown>,
    timeoutMs = DEFAULT_REQUEST_TIMEOUT_MS,
    signal?: AbortSignal,
    waitForAdmission = false,
  ): Promise<Record<string, unknown>> {
    const type = String(msg.type);
    const retryable = ["wait", "output", "list", "watch", "status", "stop", "mark_background", "start", "acquire_agent", "cancel_acquire_agent", "release_agent", "agent_spawn", "agent_watch", "agent_park", "agent_peers", "hosted_lookup"].includes(type);
    const effectiveTimeoutMs = retryable ? Math.max(timeoutMs, RECONNECT_WINDOW_MS + 1000) : timeoutMs;
    return new Promise((resolve, reject) => {
      if (signal?.aborted) {
        reject(new Error("subagent admission cancelled"));
        return;
      }
      // The daemon closes the connection on a larger frame, and a retryable
      // request would do that again after every reconnect.
      const size = encodeFrame({ v: 1, id: randomUUID(), ...msg }).length - 4;
      if (size > MAX_FRAME_BYTES) {
        reject(new Error(`pi-famulus request too large: ${type} is ${size} bytes, the limit is ${MAX_FRAME_BYTES}`));
        return;
      }
      const entry: PendingRequest = {
        resolve,
        reject,
        message: msg,
        timeoutMs: effectiveTimeoutMs,
        retryable,
      };
      const removeEntry = () => {
        if (entry.requestId) this.pending.delete(entry.requestId);
        this.queuedRequests.delete(entry);
        if (entry.timer !== undefined) this.clock.clearTimeout(entry.timer);
        if (entry.retryTimer !== undefined) this.clock.clearInterval(entry.retryTimer);
        entry.removeAbortListener?.();
      };
      const cancelRemoteAcquire = () => {
        const requestId = entry.requestId;
        if (type === "acquire_agent" && this.protocolLevel_ >= 5 && requestId) {
          // Protocol-5 cancellation is retryable across reconnects, so a grant
          // raced with a dropped socket cannot outlive the cancelled generation.
          void this.request({
            type: "cancel_acquire_agent",
            request_id: requestId,
            child_id: msg.child_id,
          }).catch(() => {});
        }
      };
      if (effectiveTimeoutMs > 0 && effectiveTimeoutMs <= MAX_TIMER_DELAY_MS && !(waitForAdmission && signal)) {
        entry.timer = this.clock.setTimeout(() => {
          cancelRemoteAcquire();
          removeEntry();
          reject(new Error(`pi-famulus request timed out: ${type}`));
        }, effectiveTimeoutMs);
      }
      if (waitForAdmission && type === "acquire_agent") {
        entry.retryTimer = this.clock.setInterval(() => {
          const id = entry.requestId;
          const socket = this.socket;
          if (!id || this.pending.get(id) !== entry || !socket || this.state !== "connected") return;
          socket.write(encodeFrame({ v: 1, id, ...entry.message }));
        }, 3000);
      }
      if (signal) {
        const onAbort = () => {
          cancelRemoteAcquire();
          removeEntry();
          reject(new Error("subagent admission cancelled"));
        };
        signal.addEventListener("abort", onAbort, { once: true });
        entry.removeAbortListener = () => signal.removeEventListener("abort", onAbort);
      }
      if (this.socket && this.state === "connected") this.sendPending(entry);
      else if (retryable && (this.reconnecting || this.connecting)) this.queuedRequests.add(entry);
      else {
        removeEntry();
        reject(new Error("pi-famulus not connected"));
      }
    });
  }

  private sendPending(entry: PendingRequest): void {
    const socket = this.socket;
    if (!socket || this.state !== "connected") return;
    const id = entry.requestId ?? randomUUID();
    entry.requestId = id;
    this.pending.set(id, entry);
    socket.write(encodeFrame({ v: 1, id, ...entry.message }));
  }

  private resendPending(): void {
    const entries = [...new Set([...this.pending.values(), ...this.queuedRequests])].filter((entry) => entry.retryable);
    this.pending.clear();
    // Until written, each stays where close() and a lost connection look for it.
    this.queuedRequests = new Set(entries);
    for (const entry of entries) {
      // What is left goes out after the next reconnect.
      if (this.state !== "connected" || !this.socket) return;
      // Rejected since the loop began.
      if (!this.queuedRequests.delete(entry)) continue;
      try {
        this.sendPending(entry);
      } catch (err) {
        // Told as failed, so it must not be there to send on a later reconnect.
        if (entry.requestId) this.pending.delete(entry.requestId);
        if (entry.timer !== undefined) this.clock.clearTimeout(entry.timer);
        if (entry.retryTimer !== undefined) this.clock.clearInterval(entry.retryTimer);
        entry.removeAbortListener?.();
        entry.reject(err as Error);
      }
    }
  }

  private onClose(): void {
    const wasConnected = this.state === "connected";
    this.detachSocket();
    for (const [id, entry] of [...this.pending]) {
      if (entry.retryable && !this.intentionalClose && !this.rebound) continue;
      this.pending.delete(id);
      if (entry.timer !== undefined) this.clock.clearTimeout(entry.timer);
      if (entry.retryTimer !== undefined) this.clock.clearInterval(entry.retryTimer);
      entry.removeAbortListener?.();
      entry.reject(new Error("pi-famulus connection lost"));
    }
    if (this.helloWaiter) {
      this.helloWaiter.reject(new Error("connection closed during hello"));
      this.helloWaiter = null;
    }
    if (this.intentionalClose || this.rebound) {
      this.state = "disconnected";
      // No reconnect is coming for what was queued.
      this.failAllPending(new Error("pi-famulus connection lost"));
      return;
    }
    this.state = "disconnected";
    if (wasConnected) {
      let run!: Promise<void>;
      run = this.reconnectLoop().finally(() => {
        if (this.reconnecting === run) this.reconnecting = null;
      });
      this.reconnecting = run;
    }
  }

  private async reconnectLoop(): Promise<void> {
    const deadline = this.now() + RECONNECT_WINDOW_MS;
    let nextDelayMs = 0;
    while (this.now() < deadline) {
      if (nextDelayMs > 0) await delay(this.clock, Math.min(nextDelayMs, deadline - this.now()));
      if (this.intentionalClose || this.rebound) break;
      try {
        await this.connectFlow(RECONNECT_HELLO_TIMEOUT_MS, deadline);
        if (this.intentionalClose || this.rebound) break;
        this.state = "connected";
        this.resendPending();
        // Lost again during the resend: the next reconnect announces itself.
        if (!this.isAvailable()) return;
        this.log("reconnected to pi-famulus");
        this.notifyRegistered();
        for (const handler of this.reconnectHandlers) {
          try {
            handler();
          } catch (err) {
            this.log(`reconnect handler error: ${(err as Error).message}`);
          }
        }
        return;
      } catch (err) {
        this.log(`reconnect attempt failed: ${(err as Error).message}`);
        nextDelayMs = nextDelayMs === 0 ? 100 : Math.min(nextDelayMs * 2, 2000);
      }
    }
    if (this.intentionalClose || this.rebound) {
      this.failAllPending(new Error("pi-famulus connection lost"));
      return;
    }
    this.state = "unavailable";
    this.lastFailureAt = this.now();
    this.lastFailureMessage = "reconnect exhausted";
    this.failAllPending(new Error("pi-famulus reconnect exhausted"));
    this.log("giving up on pi-famulus; bash falls back to local execution");
  }

  private failAllPending(err: Error): void {
    const entries = new Set([...this.pending.values(), ...this.queuedRequests]);
    for (const entry of entries) {
      if (entry.timer !== undefined) this.clock.clearTimeout(entry.timer);
      if (entry.retryTimer !== undefined) this.clock.clearInterval(entry.retryTimer);
      entry.removeAbortListener?.();
      entry.reject(err);
    }
    this.pending.clear();
    this.queuedRequests.clear();
  }
}

class HelloError extends Error {
  readonly transportFailure: boolean;
  constructor(message: string, transportFailure: boolean) {
    super(message);
    this.transportFailure = transportFailure;
  }
}

function errorFromResponse(msg: Record<string, unknown>): ManagerError {
  const err = msg.error as { code?: string; message?: string } | undefined;
  return new ManagerError(err?.code ?? "E_INTERNAL", err?.message ?? "unknown manager error");
}
