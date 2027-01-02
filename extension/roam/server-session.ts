import { readFileSync } from "node:fs";
import { hostname } from "node:os";
import { dirname, join } from "node:path";
import {
  BACKGROUND_CONTEXT,
  type Context,
  type Host,
  type PiRoamPrincipal,
  type SessionId,
  uuidv7,
} from "@earendil-works/pi-roam/v1";
import { SessionControl } from "@earendil-works/pi-roam/v1/sessions";
import { realClock } from "../src/clock.ts";
import {
  getFamulusHome,
  loadConfig,
  resolveManagerPathWith,
  resolveWorkMode,
  type FamulusConfig,
} from "../src/config-core.ts";
import { ExitNotifyGate } from "../src/exit-notify-gate.ts";
import { ExitWatchdog } from "../src/exit-watchdog.ts";
import { readFileTail } from "../src/file-tail.ts";
import { formatDuration, type TaskExitInfo } from "../src/format.ts";
import { fuzzyFilter } from "../src/intercom/fuzzy.ts";
import { isSessionId, matchesSessionAddress, sessionAddress, submittedMentionContext } from "../src/intercom/mention.ts";
import { buildEnvelope, xmlAttr } from "../src/intercom/surface.ts";
import { createManagerTransport, type IntercomTransport } from "../src/intercom/transport.ts";
import { hostOf, isPlaintextTarget, type IntercomFrame, type SessionRow } from "../src/intercom/types.ts";
import { ManagerClient, type ManagerEvent, type TaskRecord, type WaitResponse } from "../src/manager-client.ts";
import {
  exitEventFromRecord,
  MONITOR_STARTED_INSTRUCTION,
  MonitorRegistry,
} from "../src/monitor-registry.ts";
import {
  ensureNativeManagerInstalledCore,
  resolveNativeManagerPathCore,
} from "../src/native-manager-core.js";
import { NotifyCenter } from "../src/notify.ts";
import { PollGuardTracker } from "../src/poll-guard-core.ts";
import { wakeIds } from "../src/wake.ts";
import { WORK_RETAIN_MS, WorkIndex } from "../src/work-index.ts";
import type {
  BashRunArgs,
  BashRunResult,
  BridgeStatus,
  FamulusPeersListResult,
  IntercomListResult,
  IntercomSendArgs,
  IntercomSendResult,
  IntercomSyncArgs,
  MonitorStartArgs,
  MonitorStartResult,
  TaskListResult,
  TaskOutputResult,
  TaskStopResult,
} from "./own.ts";
import { famulusPlugin } from "./plugin.ts";

const DEFAULT_OUTPUT_MAX_BYTES = 65_536;
const MAX_OUTPUT_BYTES = 1024 * 1024;
const PREVIEW_MAX_CHARS = 4_000;
const FOREGROUND_OUTPUT_MAX_CHARS = 50_000;
const WAKE_TEXT_MAX_CHARS = 120_000;

function readPreview(outputPath: string | undefined, maxChars: number): string {
  if (!outputPath) return "";
  const tail = readFileTail(outputPath, Math.max(maxChars, maxChars * 4));
  if (!tail || !tail.text) return "";
  return tail.text.length <= maxChars ? tail.text : tail.text.slice(-maxChars);
}

function toExitStatus(event: ManagerEvent): TaskExitInfo["status"] {
  if (event.end_reason === "manager-crash") return "orphaned";
  if (event.signal) return "killed";
  if (event.exit_code === 0) return "completed";
  return "failed";
}

function clampWakeText(text: string): string {
  if (text.length <= WAKE_TEXT_MAX_CHARS) return text;
  const half = Math.floor(WAKE_TEXT_MAX_CHARS / 2) - 32;
  return `${text.slice(0, half)}\n\n[... truncated ${text.length - half * 2} chars ...]\n\n${text.slice(-half)}`;
}

function isMessagingPlatformSupported(): boolean {
  if (process.env.PI_FAMULUS_NO_INTERCOM === "1") return false;
  return process.platform === "linux" || process.platform === "darwin";
}

export interface ServerHostDeps {
  readonly host: Host<PiRoamPrincipal>;
  readonly pluginDir: string;
}

export class RoamFamulusSession {
  readonly sessionId: SessionId;
  private readonly host: Host<PiRoamPrincipal>;
  private readonly home: string;
  private readonly config: FamulusConfig;
  private readonly packageRoot: string;
  private readonly packageVersion: string;
  private managerPath: string | null;
  private readonly client: ManagerClient;
  private readonly workIndex: WorkIndex;
  private readonly notifyCenter: NotifyCenter;
  private readonly monitorRegistry: MonitorRegistry<{ cwd: string }>;
  private readonly exitGate: ExitNotifyGate<ManagerEvent>;
  private readonly exitWatchdog: ExitWatchdog;
  private readonly pollTracker: PollGuardTracker;
  private readonly notifyOnExit = new Set<string>();
  private readonly taskMeta = new Map<
    string,
    { kind: string; command: string; cwd?: string; startedAt?: number; title?: string; queued?: boolean }
  >();
  private intercom: IntercomTransport | null = null;
  private intercomSessionId: string;
  private intercomSessionName: string;
  private intercomCwd = process.cwd();
  private intercomBusy = false;
  private intercomRegistered = false;
  private intercomSessions: SessionRow[] = [];
  private intercomTruncated = false;
  private intercomListAt = 0;
  private messagingState = "inactive";
  private disposed = false;

  constructor(sessionId: SessionId, deps: ServerHostDeps) {
    this.sessionId = sessionId;
    this.intercomSessionId = `pi/${sessionId}`;
    this.intercomSessionName = `roam-${sessionId.slice(0, 8)}`;
    this.host = deps.host;
    this.home = getFamulusHome();
    this.config = loadConfig(this.home);
    this.packageRoot = dirname(deps.pluginDir);
    this.packageVersion = this.readPackageVersion(deps.pluginDir);
    const nativeLookup = () =>
      resolveNativeManagerPathCore({
        defaultFrom: join(this.packageRoot, "package.json"),
        version: this.packageVersion,
      });
    this.managerPath = resolveManagerPathWith(this.config, this.home, process.env, nativeLookup);
    if (!this.managerPath) {
      const restored = ensureNativeManagerInstalledCore({
        defaultFrom: join(this.packageRoot, "package.json"),
        version: this.packageVersion,
      });
      if (restored) this.managerPath = restored;
    }

    this.workIndex = new WorkIndex({ clock: realClock });
    this.exitGate = new ExitNotifyGate<ManagerEvent>({ clock: realClock });
    this.pollTracker = new PollGuardTracker();
    this.notifyCenter = new NotifyCenter({
      clock: realClock,
      isIdle: () => !this.intercomBusy,
      listStillRunning: () =>
        this.workIndex
          .list()
          .filter((item) => item.status === "running" || item.status === "pending")
          .map((item) => ({
            id: item.id,
            title: item.title,
          })),
      sendMessage: (message, options) => {
        if (this.disposed) return;
        const details = message.details as { kind?: string } | undefined;
        if (details) {
          this.pollTracker.onWake(wakeIds(details));
        } else {
          this.pollTracker.onCustomMessage();
        }
        // Passive notices (e.g. clean exit immediately after an event) do not trigger a new turn.
        if (options.triggerTurn === false) return;
        void this.deliverToSession(
          message.content,
          options.deliverAs === "steer" ? "steer" : "followUp",
        );
      },
    });

    this.client = new ManagerClient({
      home: this.home,
      sessionId: this.sessionId,
      piPid: process.pid,
      cwd: this.intercomCwd,
      managerPath: this.managerPath,
      clock: realClock,
    });
    this.client.onEvent((event) => this.handleManagerEvent(event));
    this.client.onReconnect(() => {
      void this.handleReconnect();
    });

    this.monitorRegistry = new MonitorRegistry<{ cwd: string }>({
      getClient: () => this.client,
      sessionEnv: () => ({}),
      getNotifyCenter: () => this.notifyCenter,
      trackTask: (taskId, meta) => {
        const prior = this.taskMeta.get(taskId);
        const startedAt = prior?.startedAt ?? realClock.now();
        this.taskMeta.set(taskId, { ...prior, ...meta, startedAt });
        this.workIndex.upsert({
          id: taskId,
          kind: "monitor",
          status: "running",
          title: meta.command,
          command: meta.command,
          cwd: meta.cwd,
          startedAt,
          countsAsWorker: false,
        });
      },
      onExited: (taskId, event) => {
        this.patchExited(taskId, event);
      },
      afterStop: () => {
        void this.syncWithManager();
      },
      clock: realClock,
    });

    this.exitWatchdog = new ExitWatchdog({
      clock: realClock,
      hasPending: () => this.notifyOnExit.size > 0,
      tick: async () => {
        await this.client.ensureAvailable().catch(() => false);
        await this.syncWithManager();
      },
    });

    if (isMessagingPlatformSupported()) {
      this.intercom = createManagerTransport(() => this.client);
      this.intercom.onFrame((raw) => this.handleIntercomFrame(raw as IntercomFrame));
      this.intercom.onReset(() => {
        this.intercomRegistered = false;
        void this.ensureIntercomRegistered();
      });
    }
  }

  private readPackageVersion(pluginDir: string): string {
    try {
      const manifest = JSON.parse(readFileSync(join(pluginDir, "plugin.json"), "utf8")) as { version?: string };
      if (typeof manifest.version === "string" && manifest.version.length > 0) return manifest.version;
    } catch {
      // fall through
    }
    return "0.0.0";
  }

  private async ensureDaemon(): Promise<boolean> {
    if (this.disposed) return false;
    const ok = await this.client.ensureAvailable();
    if (ok && isMessagingPlatformSupported() && !this.intercomRegistered) {
      void this.ensureIntercomRegistered();
    }
    return ok;
  }

  private async deliverToSession(text: string, whenBusy: "steer" | "followUp"): Promise<void> {
    const trimmed = clampWakeText(text.trim());
    if (trimmed.length === 0 || this.disposed) return;
    try {
      await this.host.root(async (root) => {
        const control = await root.get(SessionControl, { session: this.sessionId });
        await control.send(
          {
            text: trimmed,
            author: { kind: "plugin", plugin: famulusPlugin.name, name: "famulus" },
            requestId: `famulus:${uuidv7()}`,
            whenBusy,
          },
          root,
        );
      }, BACKGROUND_CONTEXT);
    } catch {
      // Session may be archived, removed, or temporarily unreachable.
    }
  }

  private handleManagerEvent(event: ManagerEvent): void {
    if (this.disposed) return;
    if (event.event === "task_started" && event.task_id) {
      const meta = this.taskMeta.get(event.task_id);
      const startedAt = typeof event.ts === "number" ? event.ts : realClock.now();
      if (meta) {
        this.taskMeta.set(event.task_id, { ...meta, startedAt });
      }
      return;
    }
    if (event.event === "output" && event.task_id) {
      this.monitorRegistry.handleOutput(
        event.task_id,
        event.chunk ?? "",
        event.next_cursor,
        event.monitor_records,
      );
      return;
    }
    if (event.event === "task_exited" && event.task_id) {
      if (this.monitorRegistry.handleExit(event.task_id, event)) return;
      const decision = this.exitGate.onExit(event.task_id, event, this.notifyOnExit.has(event.task_id));
      if (decision === "notify") {
        this.deliverExit(event.task_id, event);
      } else {
        this.patchExited(event.task_id, event);
      }
    }
  }

  private async handleReconnect(): Promise<void> {
    if (this.disposed) return;
    await this.monitorRegistry.rewatchAll().catch(() => {});
    await this.syncWithManager().catch(() => {});
    if (isMessagingPlatformSupported()) {
      this.intercomRegistered = false;
      await this.ensureIntercomRegistered().catch(() => {});
    }
  }

  private patchExited(taskId: string, event: ManagerEvent): void {
    this.workIndex.patch(taskId, {
      status: toExitStatus(event),
      queued: false,
      endedAt: realClock.now(),
      exitCode: event.exit_code ?? null,
      ...(event.signal ? { signal: event.signal } : {}),
      ...(event.end_reason ? { endReason: event.end_reason } : {}),
      ...(event.output_path ? { outputPath: event.output_path } : {}),
    });
  }

  private deliverExit(taskId: string, event: ManagerEvent): void {
    this.notifyOnExit.delete(taskId);
    const meta = this.taskMeta.get(taskId);
    this.taskMeta.delete(taskId);
    this.patchExited(taskId, event);
    this.notifyCenter.notifyTaskExit({
      taskId,
      kind: meta?.kind ?? event.kind ?? "shell",
      command: meta?.command ?? event.command ?? "",
      status: toExitStatus(event),
      exitCode: event.exit_code ?? null,
      ...(typeof event.signal === "string" && event.signal ? { signal: event.signal } : {}),
      ...(event.end_reason ? { endReason: event.end_reason } : {}),
      durationMs: event.duration_ms ?? 0,
      outputPath: event.output_path ?? "",
      preview: readPreview(event.output_path, PREVIEW_MAX_CHARS),
    });
  }

  private markNotifyOnExit(taskId: string): void {
    this.notifyOnExit.add(taskId);
    this.exitWatchdog.arm();
    void this.client.markBackground(taskId).catch(() => {});
    const prior = this.exitGate.mark(taskId);
    if (prior) {
      this.deliverExit(taskId, prior);
      return;
    }
    const meta = this.taskMeta.get(taskId);
    const startedAt = meta?.startedAt ?? realClock.now();
    this.workIndex.upsert({
      id: taskId,
      kind: "shell",
      status: "running",
      title: meta?.command?.replace(/\s+/g, " ").trim() || taskId,
      command: meta?.command,
      cwd: meta?.cwd,
      startedAt,
      countsAsWorker: true,
      queued: meta?.queued === true,
    });
  }

  private async syncWithManager(): Promise<TaskRecord[]> {
    if (!this.client.isAvailable()) return [];
    const includeIds = [
      ...new Set([
        ...this.monitorRegistry.trackedIds(),
        ...this.workIndex.activeTaskIds(),
        ...this.notifyOnExit,
      ]),
    ];
    let tasks: TaskRecord[];
    try {
      tasks = await this.client.list(true, {
        excludeChildBash: true,
        endedSinceMs: Math.max(0, realClock.now() - WORK_RETAIN_MS),
        ...(includeIds.length > 0 ? { includeIds } : {}),
      });
    } catch {
      return [];
    }
    this.monitorRegistry.reconcile(tasks);
    for (const task of this.workIndex.staleLive(tasks)) {
      const event = exitEventFromRecord(task);
      if (this.notifyOnExit.has(task.task_id) && this.exitGate.onExit(task.task_id, event, false) === "notify") {
        this.deliverExit(task.task_id, event);
      } else {
        this.patchExited(task.task_id, event);
      }
    }
    return tasks;
  }

  async getStatus(): Promise<BridgeStatus> {
    const available = await this.ensureDaemon();
    if (available) {
      try {
        const st = await this.client.status();
        this.messagingState = st.messaging?.state ?? "inactive";
      } catch {
        // keep last known state
      }
    }
    return {
      available,
      home: this.home,
      foregroundBudgetMs: this.config.foregroundBudgetMs,
      subagentBudgetMs: this.config.subagentBudgetMs,
      workMode: resolveWorkMode(this.config),
      waitGuard: this.config.waitGuard !== false,
      pollGuard: this.config.pollGuard !== false,
      peerApproval: this.config.peerApproval === true,
      messagingAvailable: isMessagingPlatformSupported() && available,
      messagingState: this.messagingState,
    };
  }

  async bashRun(args: BashRunArgs, ctx: Context): Promise<BashRunResult> {
    const available = await this.ensureDaemon();
    if (!available) {
      return { kind: "unavailable", reason: "pi-famulus daemon is unavailable" };
    }
    const foregroundOnly = args.foregroundOnly === true;
    const explicitBg = !foregroundOnly && args.runInBackground === true;
    const timeoutMs =
      typeof args.timeoutSec === "number" && Number.isFinite(args.timeoutSec) && args.timeoutSec > 0
        ? Math.round(args.timeoutSec * 1000)
        : null;
    const env: Record<string, string> = {};
    for (const [k, v] of Object.entries(process.env)) {
      if (v !== undefined) env[k] = v;
    }
    if (args.env) Object.assign(env, args.env);

    const startedAt = realClock.now();
    const { task_id, queued } = await this.client.start({
      kind: "shell",
      command: args.command,
      cwd: args.cwd,
      env,
      run_in_background: explicitBg,
      timeout_ms: timeoutMs,
      origin: foregroundOnly
        ? { via: "child-bash", child_id: "roam-subagent", run_id: "roam-subagent" }
        : { via: explicitBg ? "bash-bg" : "bash-fg" },
    });
    this.taskMeta.set(task_id, {
      kind: "shell",
      command: args.command,
      cwd: args.cwd,
      startedAt,
      queued: queued === true,
    });

    if (explicitBg) {
      this.markNotifyOnExit(task_id);
      this.pollTracker.onToolResultText(`Task ${task_id} started in the background`);
      return {
        kind: "backgrounded",
        taskId: task_id,
        output: "",
        outputPath: join(this.home, "sessions", this.sessionId, "tasks", `${task_id}.output`),
        elapsedMs: realClock.now() - startedAt,
        reason: "explicit",
        queued: queued === true,
      };
    }

    const onAbort = () => {
      void this.client.stop(task_id, "tool").catch(() => {});
    };
    ctx.abortSignal?.addEventListener("abort", onAbort, { once: true });

    try {
      let waitRes: WaitResponse;
      if (foregroundOnly) {
        while (true) {
          ctx.abortSignal?.throwIfAborted();
          waitRes = await this.client.wait(task_id, 30_000);
          if (waitRes.done) break;
        }
      } else {
        waitRes = await this.client.wait(task_id, this.config.foregroundBudgetMs);
      }

      if (!waitRes.done) {
        this.markNotifyOnExit(task_id);
        const partial = await this.client.output(task_id, 0, FOREGROUND_OUTPUT_MAX_CHARS).catch(() => null);
        this.pollTracker.onToolResultText(`moved to background (task_id: ${task_id})`);
        return {
          kind: "backgrounded",
          taskId: task_id,
          output: partial?.chunk ?? "",
          outputPath: join(this.home, "sessions", this.sessionId, "tasks", `${task_id}.output`),
          elapsedMs: realClock.now() - startedAt,
          reason: "budget",
          queued: queued === true,
        };
      }

      const probe = await this.client.output(task_id, 0, 0).catch(() => null);
      const totalSize = probe?.total_size ?? 0;
      const startCursor = Math.max(0, totalSize - FOREGROUND_OUTPUT_MAX_CHARS);
      const out = await this.client.output(task_id, startCursor, FOREGROUND_OUTPUT_MAX_CHARS).catch(() => null);
      const output = out?.chunk ?? "";
      const finalSize = out?.total_size ?? totalSize;
      const outputPath = join(this.home, "sessions", this.sessionId, "tasks", `${task_id}.output`);
      const truncated = startCursor > 0 || finalSize > Buffer.byteLength(output, "utf8");
      this.taskMeta.delete(task_id);
      return {
        kind: "completed",
        taskId: task_id,
        output,
        truncated,
        ...(truncated ? { fullOutputPath: outputPath } : {}),
        exitCode: waitRes.exit_code ?? 0,
        durationMs: realClock.now() - startedAt,
      };
    } finally {
      ctx.abortSignal?.removeEventListener("abort", onAbort);
    }
  }

  async monitorStart(args: MonitorStartArgs): Promise<MonitorStartResult> {
    const available = await this.ensureDaemon();
    if (!available) {
      throw new Error("pi-famulus daemon is unavailable; monitor cannot start");
    }
    const { taskId, timeoutMs } = await this.monitorRegistry.start(
      {
        command: args.command,
        description: args.description,
        ...(args.timeoutMs !== undefined ? { timeout_ms: args.timeoutMs } : {}),
        ...(args.persistent !== undefined ? { persistent: args.persistent } : {}),
        ...(args.dedupWindowMs !== undefined ? { dedup_window_ms: args.dedupWindowMs } : {}),
        ...(args.fingerprintMode !== undefined ? { fingerprint_mode: args.fingerprintMode } : {}),
        ...(args.wakeOn !== undefined ? { wake_on: args.wakeOn } : {}),
        ...(args.stallAfterMs !== undefined ? { stall_after_ms: args.stallAfterMs } : {}),
      },
      { cwd: args.cwd },
    );
    const timeoutText = timeoutMs === null ? "persistent" : `timeout ${Math.round(timeoutMs / 1000)}s`;
    const text = `Monitor ${taskId} started (${timeoutText}). ${MONITOR_STARTED_INSTRUCTION}`;
    this.pollTracker.onToolResultText(text);
    return { taskId, timeoutMs, text };
  }

  async taskList(includeFinished = false): Promise<TaskListResult> {
    await this.ensureDaemon();
    const daemonTasks = await this.syncWithManager();
    const now = realClock.now();
    const activeMonitors = new Map(this.monitorRegistry.listActive().map((m) => [m.taskId, m]));

    const filtered = includeFinished
      ? daemonTasks
      : daemonTasks.filter((t) => t.status === "running" || (t.ended_at !== null && now - t.ended_at <= WORK_RETAIN_MS));

    const tasks = filtered.map((t) => ({
      id: t.task_id,
      kind: t.kind,
      status: t.status,
      title: (t as { label?: string }).label || t.command || t.task_id,
      ...(t.command ? { command: t.command } : {}),
      ...(t.cwd ? { cwd: t.cwd } : {}),
      startedAt: t.started_at,
      ...(t.ended_at !== null ? { endedAt: t.ended_at } : {}),
      exitCode: t.exit_code,
      ...(t.signal ? { signal: t.signal } : {}),
      ...(t.output_path ? { outputPath: t.output_path } : {}),
    }));

    if (tasks.length === 0) {
      return { text: "No background tasks or monitors.", tasks: [] };
    }

    const lines = tasks.map((t) => {
      const elapsed = formatDuration((t.endedAt ?? now) - t.startedAt);
      const mon = activeMonitors.get(t.id);
      const extras: string[] = [];
      if (mon) {
        extras.push(mon.persistent ? "persistent" : `timeout in ${formatDuration(mon.remainingMs ?? 0)}`);
        if (mon.lastOutputAt !== undefined) extras.push(`last output ${formatDuration(now - mon.lastOutputAt)} ago`);
        else extras.push("no output yet");
        if (mon.wakeOn) extras.push(`wakes only on /${mon.wakeOn}/`);
        if (mon.stallAfterMs !== undefined) extras.push(`stall notice after ${formatDuration(mon.stallAfterMs)}`);
      } else if (t.exitCode !== null && t.exitCode !== undefined) {
        extras.push(`exit ${t.exitCode}`);
      }
      const extraText = extras.length > 0 ? ` (${extras.join(", ")})` : "";
      return `- [${t.status}] ${t.id} (${t.kind}, ${elapsed}) ${t.title}${extraText}`;
    });
    return { text: lines.join("\n"), tasks };
  }

  async taskOutput(taskId: string, cursor?: number, maxBytes?: number): Promise<TaskOutputResult> {
    const available = await this.ensureDaemon();
    if (!available) throw new Error("pi-famulus daemon is unavailable");
    const bounded = Math.min(MAX_OUTPUT_BYTES, Math.max(1, maxBytes ?? DEFAULT_OUTPUT_MAX_BYTES));
    let effectiveCursor = cursor;
    if (effectiveCursor === undefined) {
      const probe = await this.client.output(taskId, 0, 0);
      effectiveCursor = Math.max(0, probe.total_size - bounded);
    }
    const res = await this.client.output(taskId, effectiveCursor, bounded);
    const header = `Task ${taskId} [${res.status}${res.exit_code != null ? `, exit ${res.exit_code}` : ""}] cursor=${res.next_cursor}/${res.total_size}`;
    const text = res.chunk ? `${header}\n\n${res.chunk}` : `${header}\n\n(no new output)`;
    return {
      taskId,
      text,
      chunk: res.chunk,
      nextCursor: res.next_cursor,
      totalSize: res.total_size,
      status: res.status,
      exitCode: res.exit_code,
    };
  }

  async taskStop(taskId: string, reason = "tool"): Promise<TaskStopResult> {
    const available = await this.ensureDaemon();
    if (!available) throw new Error("pi-famulus daemon is unavailable");
    const undo = this.monitorRegistry.noteStopRequested(taskId);
    try {
      const stopReason =
        reason === "tui" || reason === "cli" || reason === "tool" || reason === "timeout" || reason === "rate-limit" || reason === "session-end"
          ? reason
          : "tool";
      const res = await this.client.stop(taskId, stopReason);
      this.pollTracker.onWake([taskId]);
      await this.syncWithManager();
      if (res.alreadyEnded) {
        const summary = `${res.alreadyEnded.status}${res.alreadyEnded.exitCode != null ? ` (exit ${res.alreadyEnded.exitCode})` : ""}`;
        return {
          taskId,
          stopped: false,
          alreadyEnded: summary,
          text: `Task ${taskId} had already ended: ${summary}.`,
        };
      }
      return {
        taskId,
        stopped: true,
        text: `Stop requested for task ${taskId}.`,
      };
    } catch (error) {
      undo?.();
      throw error;
    }
  }

  pollCheck(toolName: string, taskId?: string, cursor?: number): { block: boolean; reason?: string; terminate?: boolean } {
    if (this.config.pollGuard === false) return { block: false };
    const input: Record<string, unknown> = {};
    if (taskId !== undefined) input.task_id = taskId;
    if (cursor !== undefined) input.cursor = cursor;
    const decision = this.pollTracker.checkToolCall(toolName, input, this.workIndex.list());
    if (!decision) return { block: false };
    return {
      block: true,
      reason: decision.reason,
      ...(decision.terminate ? { terminate: true } : {}),
    };
  }

  pollNote(kind: "user" | "assistant" | "toolResult" | "reset", hasToolCalls?: boolean, text?: string): void {
    switch (kind) {
      case "user":
        this.pollTracker.onUserMessage();
        break;
      case "assistant":
        this.pollTracker.onAssistantTurn(hasToolCalls === true);
        break;
      case "toolResult":
        if (text) this.pollTracker.onToolResultText(text);
        break;
      case "reset":
        this.pollTracker.resetBlocked();
        break;
    }
  }

  // ---- Cross-session messaging & Mesh/Relay (protocol 7 intercom) ----

  private buildSessionRecord() {
    return {
      id: this.intercomSessionId,
      caps: ["read_receipts", "idle_state_v1"],
      name: this.intercomSessionName,
      cwd: this.intercomCwd,
      status: this.intercomBusy ? "busy" : "idle",
      pid: process.pid,
      work_mode: resolveWorkMode(this.config),
      background_capable: true,
    };
  }

  private async intercomRpc(op: string, extra: Record<string, unknown> = {}): Promise<IntercomFrame> {
    if (!this.intercom) return { error: "intercom unavailable" };
    const res = (await this.intercom.call({ op, ...extra })) as IntercomFrame & { code?: string };
    if (
      op !== "register" &&
      (res.code === "E_INTERCOM_RESET" || (res.error !== undefined && /not registered|ownership ended/.test(res.error)))
    ) {
      this.intercomRegistered = false;
      if (await this.ensureIntercomRegistered()) {
        return (await this.intercom.call({ op, ...extra })) as IntercomFrame;
      }
    }
    return res;
  }

  private async ensureIntercomRegistered(): Promise<boolean> {
    if (!this.intercom || this.disposed) return false;
    if (this.intercomRegistered) return true;
    const ok = await this.client.ensureAvailable();
    if (!ok) return false;
    try {
      const resp = (await this.intercom.call({
        op: "register",
        session: this.buildSessionRecord(),
      })) as IntercomFrame;
      if (!resp.error) {
        if (resp.session_id) this.intercomSessionId = resp.session_id;
        this.intercomRegistered = true;
        return true;
      }
    } catch {
      // bridge may be unavailable
    }
    return false;
  }

  private handleIntercomFrame(frame: IntercomFrame): void {
    if (this.disposed) return;
    if (frame.type === "deliver" && frame.body !== undefined) {
      const fromLabel = frame.from || frame.reply_to || "peer";
      const envelope = buildEnvelope(fromLabel, frame.body, frame.reply_to);
      this.pollTracker.onCustomMessage();
      void this.deliverToSession(envelope, "steer");
      if (frame.message_id) {
        void this.intercomRpc("receipt", { message_id: frame.message_id, status: "read" }).catch(() => {});
      }
      return;
    }
    if (frame.type === "idle_notice") {
      const note = `<intercom-idle status="${xmlAttr(frame.status || "idle")}" from="${xmlAttr(frame.from || "")}" subscription-id="${xmlAttr(frame.subscription_id || "")}" />`;
      this.pollTracker.onCustomMessage();
      void this.deliverToSession(note, "followUp");
      return;
    }
    if (frame.type === "receipt") {
      const note = `<intercom-receipt status="${xmlAttr(frame.status || "")}" from="${xmlAttr(frame.from || "")}" />`;
      this.pollTracker.onCustomMessage();
      // Receipts are passive context notes; do not wake an idle turn.
      if (this.intercomBusy) {
        void this.deliverToSession(note, "followUp");
      }
    }
  }

  async intercomSync(args: IntercomSyncArgs): Promise<{ ok: boolean; messagingState: string }> {
    if (args.name) this.intercomSessionName = args.name;
    if (args.cwd) this.intercomCwd = args.cwd;
    if (args.busy !== undefined) this.intercomBusy = args.busy;
    if (!this.intercom) return { ok: false, messagingState: "unavailable" };
    const ok = await this.client.ensureAvailable();
    if (!ok) return { ok: false, messagingState: this.messagingState };
    try {
      const resp = (await this.intercom.call({
        op: "register",
        session: this.buildSessionRecord(),
      })) as IntercomFrame;
      if (!resp.error) {
        if (resp.session_id) this.intercomSessionId = resp.session_id;
        this.intercomRegistered = true;
      }
    } catch {
      // ignore transient errors
    }
    const st = await this.client.status().catch(() => null);
    this.messagingState = st?.messaging?.state ?? this.messagingState;
    return { ok: this.intercomRegistered, messagingState: this.messagingState };
  }

  private resolveTarget(to: string, rows: SessionRow[], truncated: boolean): { id: string; name: string } | { error: string } {
    const q = to.trim();
    if (!q) return { error: "'to' is required" };
    const byId = rows.filter((r) => r.id === q);
    if (byId.length === 1) return { id: q, name: byId[0].name || q };
    if (q.startsWith("webhook/")) return { id: q, name: q };
    if (truncated) {
      if (isSessionId(q)) return { id: q, name: q };
      return {
        error: `cannot resolve ${q}: the session list is incomplete (truncated); send to the exact session id instead`,
      };
    }
    const agents = rows.filter((r) => !isPlaintextTarget(r));
    let matches = agents.filter((r) => matchesSessionAddress(r, q));
    if (matches.length === 1) return { id: matches[0].id || q, name: matches[0].name || q };
    if (matches.length > 1) {
      return {
        error: `ambiguous target ${q}: ${matches.map((r) => r.id).join(", ")}`,
      };
    }
    if (q.includes("@")) return { error: `unknown machine-qualified session ${q}` };
    matches = agents.filter((r) => (r.id && r.id.includes(q)) || (r.name && r.name.includes(q)));
    if (matches.length === 1) return { id: matches[0].id || q, name: matches[0].name || q };
    if (matches.length > 1) {
      return { error: `ambiguous target ${q}. Available: ${matches.map((r) => r.id).join(", ")}` };
    }
    return { id: q, name: q };
  }

  async intercomListRaw(fresh = false): Promise<{ rows: SessionRow[]; truncated: boolean } | null> {
    if (!this.intercom || this.disposed) return null;
    const now = realClock.now();
    if (!fresh && this.intercomListAt > 0 && now - this.intercomListAt < 2_000) {
      return { rows: this.intercomSessions, truncated: this.intercomTruncated };
    }
    const ok = await this.ensureIntercomRegistered();
    if (!ok) return null;
    const resp = await this.intercomRpc("list");
    if (resp.error) return null;
    this.intercomSessions = resp.sessions ?? [];
    this.intercomTruncated = resp.truncated === true;
    this.intercomListAt = realClock.now();
    return { rows: this.intercomSessions, truncated: this.intercomTruncated };
  }

  async intercomResolveMentions(text: string): Promise<{ note?: string }> {
    if (!text.includes("@")) return {};
    const snapshot = await this.intercomListRaw(true);
    if (!snapshot) return {};
    const note = submittedMentionContext(text, snapshot.rows, this.intercomSessionId, snapshot.truncated);
    return note ? { note } : {};
  }

  async intercomList(query?: string): Promise<IntercomListResult> {
    if (!this.intercom) {
      return { text: "Cross-session messaging is unavailable on this platform.", truncated: false, sessions: [] };
    }
    const ok = await this.ensureIntercomRegistered();
    if (!ok) {
      return { text: "Cross-session messaging bridge is not connected.", truncated: false, sessions: [] };
    }
    const resp = await this.intercomRpc("list");
    if (resp.error) {
      return { text: `ListSessions failed: ${resp.error}`, truncated: false, sessions: [] };
    }
    this.intercomSessions = resp.sessions ?? [];
    this.intercomTruncated = resp.truncated === true;
    const filtered =
      query && query.trim()
        ? fuzzyFilter(this.intercomSessions, query.trim(), (s) => `${s.name ?? ""} ${s.id ?? ""} ${s.harness ?? ""} ${s.cwd ?? ""}`)
        : this.intercomSessions;
    const rows = filtered.map((s) => ({
      id: s.id ?? "",
      name: s.name ?? s.id ?? "",
      harness: s.harness ?? "unknown",
      status: s.status ?? "unknown",
      cwd: s.cwd ?? "",
      isSelf: s.id === this.intercomSessionId,
    }));
    const header = this.intercomTruncated
      ? `Reachable sessions (list truncated; use exact session IDs for SendMessage) [host: ${hostname()}]:`
      : `Reachable sessions (${rows.length}):`;
    const lines = rows.map(
      (r) => `- ${r.id} | ${r.name}${r.isSelf ? " (this session)" : ""} | ${r.harness} | ${r.status} | ${r.cwd}`,
    );
    return {
      text: rows.length === 0 ? "No matching sessions found." : [header, ...lines].join("\n"),
      truncated: this.intercomTruncated,
      sessions: rows,
    };
  }

  async intercomSend(args: IntercomSendArgs): Promise<IntercomSendResult> {
    if (!this.intercom) {
      return { ok: false, text: "Cross-session messaging is unavailable on this platform." };
    }
    const ok = await this.ensureIntercomRegistered();
    if (!ok) {
      return { ok: false, text: "Cross-session messaging bridge is not connected." };
    }
    if (!args.message && !args.notifyWhenIdle) {
      return { ok: false, text: "SendMessage requires `message` unless `notify_when_idle: true` is set." };
    }
    const listResp = await this.intercomRpc("list");
    if (!listResp.error && listResp.sessions) {
      this.intercomSessions = listResp.sessions;
      this.intercomTruncated = listResp.truncated === true;
    }
    const target = this.resolveTarget(args.to, this.intercomSessions, this.intercomTruncated);
    if ("error" in target) {
      return { ok: false, text: `Error: ${target.error}` };
    }

    let sentNote = "";
    if (args.message !== undefined && args.message.length > 0) {
      const resp = await this.intercomRpc("send", {
        to: target.id,
        body: args.message,
        reply_to: this.intercomSessionId,
      });
      if (resp.error) {
        return { ok: false, text: `SendMessage failed: ${resp.error}` };
      }
      sentNote = `Sent message to "${target.name}" (${target.id})${resp.last_hop ? ` via ${resp.last_hop}` : ""}.`;
    }

    if (args.notifyWhenIdle) {
      const subResp = await this.intercomRpc("subscribe_idle", { to: target.id });
      if (subResp.error) {
        const subErr = `Idle subscription failed: ${subResp.error}`;
        return {
          ok: sentNote.length > 0,
          targetId: target.id,
          targetName: target.name,
          status: sentNote.length > 0 ? "sent" : "failed",
          text: sentNote ? `${sentNote}\n${subErr}` : `Error: ${subErr}`,
        };
      }
      const subNote = `Idle subscription for "${target.name}": ${subResp.status || "subscribed"} (subscription ${subResp.subscription_id || "unknown"}).`;
      return {
        ok: true,
        targetId: target.id,
        targetName: target.name,
        status: "sent",
        text: sentNote ? `${sentNote}\n${subNote}` : subNote,
      };
    }

    return {
      ok: true,
      targetId: target.id,
      targetName: target.name,
      status: "sent",
      text: sentNote,
    };
  }

  async dispose(shutdownSession: boolean): Promise<void> {
    if (this.disposed) return;
    this.disposed = true;
    this.exitWatchdog.dispose();
    this.monitorRegistry.disposeAll();
    this.notifyCenter.dispose();
    if (this.intercomRegistered && this.intercom) {
      await this.intercom.call({ op: "unregister" }).catch(() => {});
      this.intercomRegistered = false;
    }
    if (shutdownSession && this.client.isAvailable()) {
      await this.client.shutdownSession().catch(() => {});
    }
    this.client.close();
  }
}

export function formatPeerDirectory(
  rows: readonly SessionRow[],
  truncated: boolean,
  excludeSession?: SessionId,
  query?: string,
): FamulusPeersListResult {
  const selfId = excludeSession ? `pi/${excludeSession}` : "";
  const candidates = rows.filter((row) => {
    if (isPlaintextTarget(row)) return false;
    const id = (row.id ?? "").trim();
    if (!id) return false;
    if (selfId && id === selfId) return false;
    return true;
  });
  const ownMachine = selfId ? rows.find((r) => r.id === selfId)?.machine_id : undefined;
  candidates.sort((a, b) => {
    const localA = !a.machine_id || (ownMachine !== undefined && a.machine_id === ownMachine) ? 1 : 0;
    const localB = !b.machine_id || (ownMachine !== undefined && b.machine_id === ownMachine) ? 1 : 0;
    return localB - localA || (b.updated_at ?? 0) - (a.updated_at ?? 0);
  });
  const trimmed = query?.trim() ?? "";
  const filtered = trimmed
    ? fuzzyFilter(
        candidates,
        trimmed,
        (r) => `${sessionAddress(r)} ${r.name ?? ""} ${r.id ?? ""} ${hostOf(r) ?? ""} ${r.cwd ?? ""}`,
      )
    : candidates;
  return {
    truncated,
    peers: filtered.slice(0, 50).map((r) => {
      const host = hostOf(r);
      return {
        id: r.id ?? "",
        name: r.name ?? r.id ?? "",
        address: sessionAddress(r),
        ...(host ? { host } : {}),
        harness: r.harness ?? "unknown",
        status: r.status ?? "unknown",
        cwd: r.cwd ?? "",
      };
    }),
  };
}

export class ReadOnlyIntercomDirectory {
  private client: ManagerClient | null = null;
  private cache: { rows: SessionRow[]; truncated: boolean; at: number } | null = null;
  private readonly pluginDir: string;

  constructor(pluginDir: string) {
    this.pluginDir = pluginDir;
  }

  private getClient(): ManagerClient | null {
    if (!isMessagingPlatformSupported()) return null;
    if (this.client) return this.client;
    const home = getFamulusHome();
    const config = loadConfig(home);
    const packageRoot = dirname(this.pluginDir);
    let version = "0.0.0";
    try {
      const manifest = JSON.parse(readFileSync(join(this.pluginDir, "plugin.json"), "utf8")) as { version?: string };
      if (typeof manifest.version === "string" && manifest.version.length > 0) version = manifest.version;
    } catch {
      // ignore
    }
    const nativeLookup = () =>
      resolveNativeManagerPathCore({
        defaultFrom: join(packageRoot, "package.json"),
        version,
      });
    const managerPath = resolveManagerPathWith(config, home, process.env, nativeLookup);
    this.client = new ManagerClient({
      home,
      sessionId: "roam-directory",
      piPid: process.pid,
      cwd: process.cwd(),
      managerPath,
      clock: realClock,
    });
    return this.client;
  }

  async listRaw(): Promise<{ rows: SessionRow[]; truncated: boolean } | null> {
    const now = realClock.now();
    if (this.cache && now - this.cache.at < 2_000) {
      return { rows: this.cache.rows, truncated: this.cache.truncated };
    }
    const client = this.getClient();
    if (!client) return null;
    try {
      const ok = await client.ensureAvailable();
      if (!ok) return null;
      const resp = (await client.intercom({ op: "list" })) as IntercomFrame;
      if (resp.error) return null;
      const rows = resp.sessions ?? [];
      const truncated = resp.truncated === true;
      this.cache = { rows, truncated, at: realClock.now() };
      return { rows, truncated };
    } catch {
      return null;
    }
  }

  dispose(): void {
    this.client?.close();
    this.client = null;
    this.cache = null;
  }
}
