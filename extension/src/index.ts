/**
 * pi-famulus extension entry point (design doc §4).
 *
 * M1: bash override (auto-backgrounding) + task_* tools + manager client.
 * M2: NotifyCenter + monitor tool.
 * M3: subagent tool (InProcessRunner + tasks/chain + budget-to-async) + fleet widget.
 */
import { registerBehaviorGuidelines } from "./behavior-guidelines";
import { registerCodemodeAdapter } from "./codemode-adapter";
import {
  detectCanContinue,
  POLICY_ENTRY_TYPE,
  resolveEffectiveWorkMode,
  resolveSessionPolicy,
  ScriptCallTracker,
  type WorkMode,
} from "./session-policy";
import { createTaskStartTool } from "./task-start-tool";
import { realClock } from "./clock";
import { ExitNotifyGate } from "./exit-notify-gate";
import { ExitWatchdog } from "./exit-watchdog";
import { createExtensionEventLog } from "./events";
import { readFileTail } from "./file-tail";
import { existsSync, statSync } from "node:fs";
import { readdir, readFile, stat } from "node:fs/promises";
import { homedir } from "node:os";
import { join } from "node:path";
import { getAgentDir, SessionManager, type ExtensionAPI, type ExtensionContext, type ToolDefinition } from "@earendil-works/pi-coding-agent";
import { resolveAgent as resolveAgentDef } from "./agents/definition";
import { createAgentLoader, type AgentLoader } from "./agents/loader";
import { createBashOverride, describeBashTool } from "./bash-override";
import { cleanupSessionSpillFiles } from "./bounded-output";
import { createComms, type CommsWithOrigin } from "./comms/comms";
import { createRegistryCommsHost } from "./comms/registry-host";
import { createAgentMessageTool } from "./comms/tools";
import { registerReplyCommand } from "./comms/reply-command";
import { installIdleTurnGuard } from "./idle-turn-guard";
import { installWaitGuard } from "./wait-guard";
import { installPollGuard } from "./poll-guard";
import { describeManagerSearch, famulusPaths, getFamulusHome, loadConfig, resolveCodemodeMode, resolveManagerPath, resolveSubagentConfig, shouldDetachOnShutdown, taskOutputPath } from "./config";
import { ensureNativeManagerInstalled } from "./native-manager.js";
import { formatDuration, formatExitFacts, formatMonitorTerminal, formatSubagentNotification, type TaskExitInfo } from "./format";
import { EXTENSION_VERSION, ManagerClient, type ListTasksOptions, type ManagerEvent, type TaskRecord } from "./manager-client";
import { messagingAvailable, registerIntercom } from "./intercom/intercom";
import { createMonitorTool, exitEventFromRecord, MonitorRegistry } from "./monitor";
import { attachCompactRecovery, NotifyCenter } from "./notify";
import { onWakeMessageEnd, registryStatusLookup, famulusWakeDetails } from "./wake-delivery";
import { ChildShellTracker, createOverrunNotifier } from "./subagent/overrun";
import {
  agentEndReason,
  headOf,
  isAgentStatusActive,
  wholePrompt,
  loadAgentChildRecords,
  findAgentChildRecord,
  agentRecordPath,
  hadConversation,
  noteAgentConversation,
  tailOf,
  updateAgentChildMetrics,
  writeAgentChildRecord,
  type AgentChildRecord,
  acknowledgeWake,
} from "./subagent/agent-records";
import { TranscriptWriter } from "./subagent/transcript";
import { finishedAgentRetentionMs, RecordTrimmer } from "./subagent/record-trim";
import { removeSessionOwner, writeSessionOwner } from "./subagent/session-owner";
import { FleetWidget } from "./subagent/fleet-widget";
import { emitWarn, WARN_CODE, writeSessionHealth, type WarnCode } from "./operator-warn";
import { pruneTaskMeta } from "./task-meta";
import { printModeDropWarning, WORK_RETAIN_MS, WorkIndex, type WorkItem } from "./work-index";
import { fileURLToPath } from "node:url";
import { AGENT_WORK_KINDS, type AgentDefinition, type AgentWorkKind, type Conversation, type RevivalPlan } from "./subagent/types";
import { isFamulusChildSession, modelCandidates } from "./subagent/pi-runtime";
import { childSessionExists, createHostedSessionFn, planRevival } from "./subagent/hosted-session";
import { priorStateOf, runRecordOf } from "./subagent/stored-run";
import { resolveTarget } from "./subagent/resolve";
import { reviveChild } from "./subagent/restart";
import { HerdrStatusReporter } from "./herdr-status";
import { Osc7501StatusReporter } from "./osc7501-status";
import { isHostedChildProcess, registerChildMode } from "./child-mode";
import { openAttachView, registerAttachCommand } from "./tui/attach-command";
import { SubagentRegistry, type RunRecord } from "./subagent/registry";
import { InProcessRunner } from "./subagent/runner";
import { createSubagentTool } from "./subagent/tool";
import { createTaskListTool, createTaskOutputTool, createTaskStopTool } from "./task-tools";
import { createPiBinding, parkRuntime, takeParkedRuntime } from "./reload-handoff";
import { registerFamulusCommand } from "./tui/famulus-command";
import { registerFamulusMessageRenderers } from "./tui/message-renderers";
import { registerTasksCommand } from "./tui/tasks-command";
import { stderrPathFor } from "./tui/task-output-paths";
import { FAMULUS_WAKE_CUSTOM_TYPE, formatFamulusWake, shellWakeTitle, stampWakeAsOf } from "./wake";
import { collectMonitorCursors, collectNoticedWakeIds } from "./noticed-wakes";

async function promptIfHostedSession(
  c: ManagerClient,
  live: () => ExtensionContext | null,
  query: { sessionFile?: string | null; sessionId?: string },
  where: "start" | "switch",
): Promise<"takeover" | "stay" | "none"> {
  if (!c.isAvailable() || c.protocolLevel() < 6) return "none";
  const found = await c.hostedLookup({
    ...(query.sessionId ? { sessionId: query.sessionId } : {}),
    ...(query.sessionFile ? { sessionFile: query.sessionFile } : {}),
  }).catch(() => null);
  // deferred: this lookup's had_turn is not recorded: the child belongs to another parent session, whose record its own process writes | impact: if that parent never heard of the reply and the daemon evicts the child, a resume may hand a child that had spoken its task again | trigger: such a report after a takeover
  if (!found || found.residency !== "warm" || typeof found.child_id !== "string") return "none";
  const uiCtx = live();
  if (!uiCtx) return "none";
  if (where === "start" && query.sessionId && uiCtx.sessionManager.getSessionId() !== query.sessionId) return "none";
  if (!uiCtx.hasUI) {
    uiCtx.ui.notify(
      "This session file belongs to a warm hosted subagent. Use /attach from the parent, or open it in the TUI to take over.",
      "warning",
    );
    return "stay";
  }
  const choice = await uiCtx.ui.select("This session is hosted by pi-famulus", [
    "Attach to the hosted process",
    "Take over",
    "Cancel",
  ]);
  if (choice === "Take over") {
    try {
      await c.agentTakeover(found.child_id);
      return "takeover";
    } catch (err) {
      uiCtx.ui.notify(err instanceof Error ? err.message : String(err), "error");
      return "stay";
    }
  }
  if (choice === "Attach to the hosted process") {
    try {
      await openAttachView(uiCtx, c, found.child_id);
    } catch (err) {
      uiCtx.ui.notify(err instanceof Error ? err.message : String(err), "error");
    }
  }
  return "stay";
}

/** Read only the tail of a task output file for the notification preview (≤ maxChars). */
export function readPreview(outputPath: string | undefined, maxChars: number): string {
  if (!outputPath) return "";
  const tail = readFileTail(outputPath, Math.max(maxChars, maxChars * 4));
  if (!tail || !tail.text) return "";
  return tail.text.length <= maxChars ? tail.text : tail.text.slice(-maxChars);
}

/** Map a manager exit event to the background-wake status. Exported for tests. */
export function toExitStatus(event: ManagerEvent): TaskExitInfo["status"] {
  // The manager died without shutting down; its runner took the task down.
  if (event.end_reason === "manager-crash") return "orphaned";
  if (event.signal) return "killed";
  if (event.exit_code === 0) return "completed";
  return "failed";
}

interface FamulusRuntime {
  attach(pi: ExtensionAPI): void;
}

export default function (pi: ExtensionAPI): void {
  if (isHostedChildProcess()) {
    registerChildMode(pi);
    return;
  }
  if (isFamulusChildSession(pi)) return;
  // A /reload parked the previous instance's runtime: adopt it so its shells,
  // monitors and subagents keep running (see reload-handoff.ts). Another
  // version's runtime is torn down instead; its code may not match ours.
  const parked = takeParkedRuntime<FamulusRuntime>();
  if (parked?.version === EXTENSION_VERSION) {
    parked.runtime.attach(pi);
    return;
  }
  const retiring = parked?.dispose().catch(() => {});
  createFamulusRuntime(retiring).attach(pi);
}

/**
 * Everything one pi session owns. It registers on a PiBinding rather than on
 * pi directly, so a /reload can re-attach it to the next extension instance.
 */
function createFamulusRuntime(retiring?: Promise<unknown>): FamulusRuntime {
  const binding = createPiBinding();
  const pi = binding.api;
  const home = getFamulusHome();
  const config = loadConfig(home);
  const codemodeMode = resolveCodemodeMode(config);
  const scriptTracker = new ScriptCallTracker();
  /** Maps nested toolCallId -> active Codemode script leaseId for the current turn. */
  const nestedCallLeases = new Map<string, string>();
  let activeWorkMode: WorkMode = resolveEffectiveWorkMode({
    home,
    configWorkMode: config.workMode,
  });
  let ctx: ExtensionContext | null = null;
  const getShellPath = () => {
    try {
      return pi.getSettings?.().shellPath;
    } catch {
      return undefined;
    }
  };
  const getPolicy = () =>
    resolveSessionPolicy({
      identity: "parent",
      workMode: activeWorkMode,
      codemodeMode,
      canContinue: detectCanContinue(ctx?.mode),
    });
  registerBehaviorGuidelines(pi, () => getPolicy().promptBody);
  pi.on("tool_call", async (event) => {
    const parentId = (event as { parentToolCallId?: string }).parentToolCallId;
    if (!parentId) return undefined;
    const sessionKey = ctx?.sessionManager.getSessionId() ?? "";
    const lease = scriptTracker.lookup(sessionKey, parentId) ?? scriptTracker.lookupAny(parentId);
    if (lease) {
      nestedCallLeases.set(event.toolCallId, lease.leaseId);
    }
    return undefined;
  });
  pi.on("tool_result", async (event) => {
    nestedCallLeases.delete(event.toolCallId);
    return undefined;
  });
  // pi update reinstalls extensions with npm. omit=optional drops the platform
  // package during that install. Fetch it in the background so a slow or
  // unreachable registry cannot stall extension startup.
  let managerPath = resolveManagerPath(config, home);
  let famulusInfo: {
    extensionVersion: string;
    configPath: string;
    managerPath: string | null;
    describeSearch: () => string;
    getClient: () => ManagerClient | null;
    messagingEnabled: boolean;
  } | null = null;
  const nativeRestore: Promise<string | null> = managerPath
    ? Promise.resolve(managerPath)
    : Promise.resolve()
        .then(() => ensureNativeManagerInstalled())
        .then((path) => {
          if (path) {
            managerPath = path;
            if (famulusInfo) famulusInfo.managerPath = path;
          }
          return path;
        })
        .catch(() => null);
  const clock = realClock;

  // Claude-style transcript pills for notifications (TUI only; no-ops elsewhere).
  registerFamulusMessageRenderers(pi);

  let client: ManagerClient | null = null;
  let notifyCenter: NotifyCenter | null = null;
  let monitorRegistry: MonitorRegistry | null = null;
  let subagentRegistry: SubagentRegistry | null = null;
  let fleetWidget: FleetWidget | null = null;
  let herdrStatus: HerdrStatusReporter | null = null;
  let osc7501: Osc7501StatusReporter | null = null;
  let agentLoader: AgentLoader | null = null;
  let recordTrimmer: RecordTrimmer | null = null;
  /** Session this process wrote `owner.json` for. */
  let ownedSessionId: string | null = null;
  const releaseSessionOwner = (): void => {
    if (ownedSessionId !== null) removeSessionOwner(home, ownedSessionId);
    ownedSessionId = null;
  };
  /** task_id -> metadata, for notifications and the original manager task start time. */
  const taskMeta = new Map<string, { kind: string; command: string; cwd?: string; startedAt?: number; title?: string; queued?: boolean; nice?: number; endedAt?: number }>();
  /**
   * task_ids whose task_exited should wake the parent via <pi-famulus-wake kind="task">.
   * Parent bash only adds ids when it actually backgrounded the command.
   * Child-bash (sync wait) must not — otherwise every subagent shell completion
   * is mis-labeled as a parent "Background command" wake (§4.2 / §4.6).
   */
  const notifyOnExit = new Set<string>();
  /** Reload replaces extensions, not the parent process; do not replay historical results. */
  let recoverPreviousProcess = true;
  /** Sessions that already received the crash-recovery notice. */
  const recoveredSessions = new Set<string>();
  /** Running monitors left unwatched after a parent restart; later exits still get a terminal wake. */
  const orphanedRunningMonitors = new Set<string>();
  const replayedChildWakes = new Set<string>();
  /**
   * subagent-done wakes seen at `message_end`. pi appends the entry only after
   * those listeners return, so the next event proves it is in the session.
   */
  const unackedWakes: { sessionId: string; runId: string; childId: string; turn: number }[] = [];
  const queueWakeAcks = (message: unknown): void => {
    const details = famulusWakeDetails(message);
    const sessionId = ctx?.sessionManager.getSessionId() ?? noticeSessionId;
    if (details?.kind !== "subagent-done" || !sessionId) return;
    const { runId, children } = details as unknown as { runId?: string; children?: { childId: string; turn?: number }[] };
    if (!runId) return;
    for (const child of children ?? []) unackedWakes.push({ sessionId, runId, childId: child.childId, turn: child.turn ?? 1 });
  };
  const ackDeliveredWakes = (): void => {
    for (const wake of unackedWakes.splice(0)) {
      try {
        acknowledgeWake(home, wake.sessionId, wake.runId, wake.childId, wake.turn);
      } catch {
        // A flag left set is repaired when replay finds the wake in the file.
      }
    }
  };
  const exitGate = new ExitNotifyGate<ManagerEvent>({ clock });
  const workIndex = new WorkIndex({ clock });
  const patchExited = (taskId: string, event: ManagerEvent): void => {
    const meta = taskMeta.get(taskId);
    if (meta) meta.endedAt = clock.now();
    workIndex.patch(taskId, {
      status: toExitStatus(event),
      queued: false,
      endedAt: clock.now(),
      exitCode: event.exit_code ?? null,
      ...(event.signal ? { signal: event.signal } : {}),
      ...(event.end_reason ? { endReason: event.end_reason } : {}),
      ...(event.output_path
        ? { outputPath: event.output_path, stderrPath: stderrPathFor(event.output_path) }
        : {}),
    });
  };
  /**
   * Is the daemon process alive? The pid file can be stale (pid reuse), so
   * this errs towards "alive": a false positive only delays the settle, a
   * false negative would wake the agent while its command still runs.
   */
  const isDaemonAlive = async (): Promise<boolean> => {
    try {
      const pf = JSON.parse(await readFile(join(home, "manager.pid"), "utf8")) as { pid?: unknown };
      if (typeof pf.pid !== "number" || pf.pid <= 0) return false;
      try {
        process.kill(pf.pid, 0);
        return true;
      } catch (e) {
        return (e as NodeJS.ErrnoException).code === "EPERM"; // alive, not ours
      }
    } catch {
      return false; // no pid file / unparseable: no daemon
    }
  };
  /**
   * This session's task records, straight from disk: the fallback for when
   * the manager is unavailable. A record still "running" whose daemon is
   * dead is what the next daemon start marks orphaned (manager-crash), so
   * it settles here; a "running" record with a live daemon is left alone.
   */
  const loadDiskTasks = async (): Promise<TaskRecord[] | null> => {
    const sid = ctx?.sessionManager.getSessionId();
    if (!sid) return null;
    const dir = join(home, "sessions", sid, "tasks");
    let files: string[];
    try {
      files = await readdir(dir);
    } catch {
      return null;
    }
    const daemonAlive = await isDaemonAlive();
    const out: TaskRecord[] = [];
    for (const f of files) {
      if (!f.endsWith(".json")) continue;
      try {
        const rec = JSON.parse(await readFile(join(dir, f), "utf8")) as TaskRecord;
        // The persisted output_size lags the output file; the file is the truth.
        try {
          rec.output_size = Math.max(rec.output_size, (await stat(rec.output_path)).size);
        } catch { /* output file gone */ }
        if (rec.status === "running" && !daemonAlive) {
          rec.status = "orphaned";
          rec.end_reason = "manager-crash";
          rec.ended_at ??= clock.now();
        }
        out.push(rec);
      } catch { /* not a record */ }
    }
    return out;
  };
  /**
   * Parent-owned shells this process did not start (the previous pi died
   * while the daemon stayed up). Running ones join the index and get an
   * exit wake; recent finished ones are delivered the same way.
   * manager-shutdown / manager-crash leftovers stay for the crash notice.
   */
  const adoptParentShells = (tasks: TaskRecord[], noticed: Set<string>): void => {
    const sid = ctx?.sessionManager.getSessionId() ?? "";
    const now = clock.now();
    for (const task of tasks) {
      if (task.kind !== "shell") continue;
      if (task.origin?.via === "child-bash") continue;
      if (task.script_lease) continue;
      if (sid && task.session_id && task.session_id !== sid) continue;
      if (workIndex.get(task.task_id) || taskMeta.has(task.task_id)) continue;
      const running = task.status === "running";
      // A finished command that wakes nobody keeps no metadata: an entry without an end is never pruned.
      if (!running) {
        if (!recoverPreviousProcess) continue;
        if (task.end_reason === "manager-shutdown" || task.end_reason === "manager-crash") continue;
        if (task.ended_at != null && now - task.ended_at > WORK_RETAIN_MS) continue;
        if (task.status !== "completed" && task.status !== "failed" && task.status !== "killed") continue;
        if (noticed.has(task.task_id)) continue;
      }
      const startedAt = task.started_at ?? now;
      taskMeta.set(task.task_id, {
        kind: "shell",
        command: task.command ?? "",
        cwd: task.cwd,
        startedAt,
        queued: task.queued === true,
        ...(typeof task.nice === "number" ? { nice: task.nice } : {}),
      });
      upsertBackgroundTask(task.task_id, startedAt);
      if (running) {
        markNotifyOnExit(task.task_id);
        continue;
      }
      deliverExit(task.task_id, exitEventFromRecord(task));
    }
  };
  const monitorDescription = (task: TaskRecord): string => {
    const labeled = (task as { label?: string }).label;
    return (typeof labeled === "string" && labeled.trim()) || task.command || task.task_id;
  };
  /**
   * The daemon's view of a recorded child. A turn it saw is put on the record
   * at once: the control record that holds it can be evicted at any later time.
   */
  const lookupRecordedChild = async (manager: ManagerClient, rec: AgentChildRecord) => {
    const found = await manager.hostedLookup({ sessionId: rec.child_id }).catch(() => null);
    if (found?.had_turn === true) {
      try {
        noteAgentConversation(home, rec.session_id, rec.child_id);
      } catch (err) {
        recordSessionWarn(WARN_CODE.RECOVER_SESSION, err, { child_id: rec.child_id, run_id: rec.run_id });
      }
    }
    return found;
  };
  /**
   * A running disk record whose hosted process is gone: interrupt the live
   * handle when this process still holds it (daemon crash), otherwise
   * write the record. Warm children stay for resume.
   */
  const settleDeadHostedChildren = async (
    sessionId: string,
    opts: { interruptLive?: boolean } = {},
  ): Promise<AgentChildRecord[]> => {
    const manager = client;
    const registry = subagentRegistry;
    const center = notifyCenter;
    const stale = loadAgentChildRecords(home, { sessionId, includeTerminal: false });
    const lost: AgentChildRecord[] = [];
    for (const rec of stale) {
      if (rec.status !== "running" && rec.status !== "pending") continue;
      const handle = registry?.handle(rec.child_id);
      // A local admission queue has no hosted process to look up yet.
      if (handle?.status() === "pending") continue;
      let live = false;
      if (manager?.isAvailable() && manager.protocolLevel() >= 6) {
        const found = await lookupRecordedChild(manager, rec);
        if (client !== manager || subagentRegistry !== registry || notifyCenter !== center) return [];
        live = Boolean(found && (found.residency === "warm" || found.activity === "running" || found.activity === "starting"));
      }
      if (live) continue;
      if (handle && (handle.status() === "running" || handle.status() === "pending")) {
        if (!opts.interruptLive) continue;
        await handle.interrupt().catch(() => {});
        if (client !== manager || subagentRegistry !== registry || notifyCenter !== center) return [];
      } else {
        try {
          writeAgentChildRecord(home, {
            ...rec,
            status: "interrupted",
            ended_at: rec.ended_at ?? clock.now(),
            end_reason: "interrupted",
            error: rec.error ?? "parent session ended",
          });
        } catch (err) {
          recordSessionWarn(WARN_CODE.RECOVER_SESSION, err, { child_id: rec.child_id, run_id: rec.run_id });
        }
      }
      lost.push(rec);
    }
    return lost;
  };
  /**
   * The previous process died. Settle stale running agent records (the child
   * is gone) and tell the model about that work and about commands the
   * daemon already ended as manager-shutdown / manager-crash.
   * A hosted child that is still warm is left for resume.
   */
  const collectNoticedMonitorIds = collectNoticedWakeIds;
  const recoverCrashedSession = async (sessionId: string, sessionFile?: string): Promise<void> => {
    if (!recoverPreviousProcess || !sessionId || recoveredSessions.has(sessionId)) return;
    const manager = client;
    const center = notifyCenter;
    recoveredSessions.add(sessionId);
    const interrupted =
      await settleDeadHostedChildren(sessionId);
    if (!recoverPreviousProcess || client !== manager || notifyCenter !== center) return;
    let listed: TaskRecord[] = [];
    if (manager?.isAvailable()) {
      try {
        listed = await manager.list(true, { excludeChildBash: true });
        if (!recoverPreviousProcess || client !== manager || notifyCenter !== center) return;
      } catch {
        listed = [];
      }
    }
    const noticed = collectNoticedMonitorIds(sessionFile ?? noticeSessionFile);
    const cursors = collectMonitorCursors(sessionFile ?? noticeSessionFile);
    const shells = listed.filter((task) => {
      if (task.kind !== "shell") return false;
      if (task.session_id && task.session_id !== sessionId) return false;
      return task.end_reason === "manager-shutdown" || task.end_reason === "manager-crash";
    });
    const monitorTasks = listed.filter((task) => {
      if (task.kind !== "monitor") return false;
      if (task.session_id && task.session_id !== sessionId) return false;
      if (monitorRegistry?.has(task.task_id)) return false;
      return task.status === "running"
        || task.status === "completed"
        || task.status === "failed"
        || task.status === "killed";
    });
    const promptMonitors: TaskRecord[] = [];
    for (const task of monitorTasks) {
      if (task.status === "running") {
        orphanedRunningMonitors.add(task.task_id);
        const startedAt = task.started_at ?? clock.now();
        taskMeta.set(task.task_id, {
          kind: "monitor",
          command: task.command ?? "",
          cwd: task.cwd,
          startedAt,
          title: monitorDescription(task),
        });
        if (!workIndex.get(task.task_id)) {
          workIndex.upsert({
            id: task.task_id,
            kind: "monitor",
            status: "running",
            title: monitorDescription(task),
            command: task.command,
            cwd: task.cwd,
            startedAt,
            countsAsWorker: false,
            outputPath: task.output_path || taskOutputPath(home, sessionId, task.task_id),
          });
        }
      }
      if (!noticed.has(task.task_id)) promptMonitors.push(task);
    }
    if (interrupted.length === 0 && shells.length === 0 && promptMonitors.length === 0) {
      if (orphanedRunningMonitors.size === 0) recoveredSessions.delete(sessionId);
      return;
    }
    const lines = [
      "System wake — not a new user message.",
      "",
      "This session was reopened after the previous process ended.",
    ];
    for (const rec of interrupted) {
      lines.push(`Interrupted subagent ${rec.child_id} (${rec.name}).`);
    }
    for (const task of shells) {
      lines.push(`Command ${task.task_id} ended while the session was gone (${task.end_reason ?? task.status}).`);
    }
    for (const task of promptMonitors) {
      const description = monitorDescription(task);
      const logPath = task.output_path || taskOutputPath(home, sessionId, task.task_id);
      const cursor = cursors.get(task.task_id) ?? 0;
      const unread = typeof task.output_size === "number" && task.output_size > cursor
        ? task.output_size - cursor
        : 0;
      if (task.status === "running") {
        lines.push(`Monitor ${task.task_id} (${description}) is still running and is not being watched.`);
        lines.push("Line events, wake_on, timeout, and stall from the previous process do not apply. This process will not time it out.");
        if (unread > 0) {
          lines.push(`About ${unread} bytes were written after the last delivered wake (cursor ${cursor}).`);
        }
        lines.push(`Log: ${logPath}. Use task_output to inspect, task_stop to stop, or start a new monitor to keep watching.`);
        lines.push("A terminal wake will be sent if it later exits.");
      } else {
        const exit = task.exit_code != null ? `, exit ${task.exit_code}` : "";
        lines.push(`Monitor ${task.task_id} (${description}) ended while the session was gone (${task.end_reason ?? task.status}${exit}).`);
        if (unread > 0) {
          lines.push(`About ${unread} bytes were not delivered as line events.`);
        }
        lines.push(`Log: ${logPath}. Use task_output to inspect.`);
      }
    }
    center?.notify({
      customType: FAMULUS_WAKE_CUSTOM_TYPE,
      content: lines.join("\n"),
      details: {
        kind: "session-recovery",
        children: interrupted.map((rec) => rec.child_id),
        tasks: shells.map((task) => task.task_id),
        monitors: promptMonitors.map((task) => task.task_id),
        monitorFacts: promptMonitors.map((task) => {
          const cursor = cursors.get(task.task_id) ?? 0;
          const unread = typeof task.output_size === "number" && task.output_size > cursor
            ? task.output_size - cursor
            : 0;
          return {
            id: task.task_id,
            description: monitorDescription(task),
            status: task.status,
            ...(task.end_reason ? { endReason: task.end_reason } : {}),
            ...(task.exit_code != null ? { exitCode: task.exit_code } : {}),
            outputPath: task.output_path || taskOutputPath(home, sessionId, task.task_id),
            deliveredCursor: cursor,
            unreadBytes: unread,
          };
        }),
      },
    });
  };
  /**
   * Settle everything the manager reports as ended that we still show live:
   * monitors in the registry and shell/monitor rows in the index. Runs when
   * the user or model looks (task_list, /tasks), after task_stop, after a
   * monitor timeout, and after a reconnect. A backgrounded command the model
   * is waiting on gets its exit wake here: after a manager crash no
   * task_exited ever comes (the task ended orphaned), and without the wake
   * the model would wait forever.
   */
  const syncWithManager = async (): Promise<void> => {
    const c = client;
    const center = notifyCenter;
    let tasks: TaskRecord[];
    if (c && c.isAvailable()) {
      const includeIds = [
        ...new Set([
          ...(monitorRegistry?.trackedIds() ?? []),
          ...workIndex.activeTaskIds(),
          ...notifyOnExit,
        ]),
      ];
      const filter: ListTasksOptions = recoverPreviousProcess
        ? {
            excludeChildBash: true,
            endedSinceMs: Math.max(0, clock.now() - WORK_RETAIN_MS),
            ...(includeIds.length > 0 ? { includeIds } : {}),
          }
        : {
            excludeChildBash: true,
            runningOnly: true,
            ...(includeIds.length > 0 ? { includeIds } : {}),
          };
      try {
        tasks = await c.list(true, filter);
      } catch (err) {
        if (client !== c || notifyCenter !== center || c.isRebound?.()) return;
        recordSessionWarn(WARN_CODE.RECONCILE_TASKS, err);
        return;
      }
    } else {
      // Unavailable (it crashed and every respawn attempt failed): settle
      // from the records on disk instead of letting the model wait forever.
      const disk = await loadDiskTasks();
      if (!disk) return;
      tasks = disk;
    }
    if (client !== c || notifyCenter !== center) return;
    const noticed = collectNoticedWakeIds(noticeSessionFile);
    monitorRegistry?.reconcile(tasks);
    adoptParentShells(tasks, noticed);
    for (const task of tasks) {
      if (task.status !== "running") continue;
      const existing = workIndex.get(task.task_id);
      if (!existing) continue;
      const queued = task.queued === true;
      const nice = typeof task.nice === "number" ? task.nice : existing.nice;
      if (existing.queued !== queued || existing.nice !== nice) {
        workIndex.patch(task.task_id, {
          queued,
          ...(typeof nice === "number" ? { nice } : {}),
        });
      }
      const meta = taskMeta.get(task.task_id);
      if (meta && (meta.queued !== queued || meta.nice !== nice)) {
        taskMeta.set(task.task_id, { ...meta, queued, ...(typeof nice === "number" ? { nice } : {}) });
      }
    }
    for (const task of workIndex.staleLive(tasks)) {
      const event = exitEventFromRecord(task);
      // Route through the gate: if the real task_exited is processed after
      // this (a stop-triggered exit written after the list response, a
      // reconnect replay), the consumed mark stashes it instead of waking
      // the agent a second time.
      if (notifyOnExit.has(task.task_id) && exitGate.onExit(task.task_id, event, false) === "notify") {
        deliverExit(task.task_id, event);
      } else {
        patchExited(task.task_id, event);
      }
    }
  };
  // Settle on our own while a wake is pending: the agent was told to end its
  // turn, so nothing else may look before the wake is due.
  const exitWatchdog = new ExitWatchdog({
    clock,
    hasPending: () => notifyOnExit.size > 0,
    tick: async () => {
      await client?.ensureAvailable().catch(() => false);
      await syncWithManager();
    },
  });
  const eventLog = createExtensionEventLog(home, () => ctx?.sessionManager.getSessionId() ?? "", clock);
  const logEvent = (type: string, fields?: Record<string, unknown>) => eventLog.write(type, fields);
  const recordSessionWarn = (
    code: WarnCode,
    error: unknown,
    extra: Record<string, unknown> = {},
  ) => {
    const sid =
      (typeof extra.session_id === "string" && extra.session_id) ||
      ctx?.sessionManager.getSessionId() ||
      noticeSessionId ||
      "";
    const rec = emitWarn(
      { logEvent, now: () => clock.now() },
      code,
      error,
      { ...extra, ...(sid ? { session_id: sid } : {}) },
    );
    // Called from catch blocks: what cannot be written must not end the work
    // that reported it. The event log above already has the warning.
    const persist = (write: () => void): void => {
      try {
        write();
      } catch (err) {
        logEvent("warn.unrecorded", { code, error: err instanceof Error ? err.message : String(err) });
      }
    };
    if (sid) {
      persist(() => writeSessionHealth(home, sid, {
        reconcile_code: rec.code,
        reconcile_error: rec.message,
        reconcile_at: rec.at,
      }));
    }
    const childId = typeof extra.child_id === "string" ? extra.child_id : undefined;
    if (childId) {
      workIndex.patch(childId, { reconcileError: rec.message, reconcileCode: rec.code });
      persist(() => {
        const existing = findAgentChildRecord(home, childId, sid);
        if (existing) {
          writeAgentChildRecord(home, {
            ...existing,
            reconcile_error: rec.message,
            reconcile_code: rec.code,
          });
        }
      });
    }
    return rec;
  };

  const trackTask = (taskId: string, meta: { kind: string; command: string; cwd?: string; queued?: boolean; nice?: number }) => {
    const prior = taskMeta.get(taskId);
    taskMeta.set(taskId, { ...prior, ...meta, startedAt: prior?.startedAt });
  };
  const upsertBackgroundTask = (taskId: string, startedAt: number) => {
    const meta = taskMeta.get(taskId);
    workIndex.upsert({
      id: taskId,
      kind: "shell",
      status: "running",
      title: meta?.command?.replace(/\s+/g, " ").trim() || taskId,
      command: meta?.command,
      cwd: meta?.cwd,
      startedAt,
      countsAsWorker: true,
      ...(meta?.queued ? { queued: true } : { queued: false }),
      ...(typeof meta?.nice === "number" ? { nice: meta.nice } : {}),
    });
  };
  const deliverExit = (taskId: string, event: ManagerEvent) => {
    notifyOnExit.delete(taskId);
    const meta = taskMeta.get(taskId);
    taskMeta.delete(taskId);
    workIndex.patch(taskId, {
      status: toExitStatus(event),
      endedAt: clock.now(),
      exitCode: event.exit_code ?? null,
      ...(event.signal ? { signal: event.signal } : {}),
      ...(event.end_reason ? { endReason: event.end_reason } : {}),
      ...(event.output_path
            ? { outputPath: event.output_path, stderrPath: stderrPathFor(event.output_path) }
            : {}),
    });
    notifyCenter?.notifyTaskExit({
      taskId,
      kind: meta?.kind ?? event.kind ?? "shell",
      command: meta?.command ?? event.command ?? "",
      status: toExitStatus(event),
      exitCode: event.exit_code ?? null,
      ...(typeof event.signal === "string" && event.signal ? { signal: event.signal } : {}),
      ...(event.end_reason ? { endReason: event.end_reason } : {}),
      durationMs: event.duration_ms ?? 0,
      outputPath: event.output_path ?? "",
      preview: readPreview(event.output_path, 4000),
    });
  };

  const markNotifyOnExit = (taskId: string) => {
    notifyOnExit.add(taskId);
    exitWatchdog.arm();
    void client?.markBackground(taskId).catch(() => {});
    const prior = exitGate.mark(taskId);
    if (prior) {
      deliverExit(taskId, prior);
      return;
    }
    const startedAt = taskMeta.get(taskId)?.startedAt;
    if (startedAt !== undefined) {
      upsertBackgroundTask(taskId, startedAt);
    } else {
      // If task_started was missed (e.g. reconnect), recover the daemon's start
      // time rather than making this task appear younger than it is.
      void client?.list(true, { taskIds: [taskId] }).then((tasks) => {
        const task = tasks.find((candidate) => candidate.task_id === taskId);
        const recoveredStart = taskMeta.get(taskId)?.startedAt ?? task?.started_at;
        if (recoveredStart !== undefined && notifyOnExit.has(taskId)) {
          const current = taskMeta.get(taskId) ?? { kind: "shell", command: task?.command ?? "" };
          taskMeta.set(taskId, { ...current, startedAt: recoveredStart });
          upsertBackgroundTask(taskId, recoveredStart);
        }
      }).catch(() => {});
    }
  };

  const sessionEnv = (c: ExtensionContext): Record<string, string> => ({
    PI_SESSION_ID: c.sessionManager.getSessionId(),
    PI_SESSION_FILE: c.sessionManager.getSessionFile() ?? "",
    PI_PROVIDER: c.model?.provider ?? "",
    PI_MODEL: c.model?.id ?? "",
    PI_REASONING_LEVEL: c.thinkingLevel ?? "",
  });

  const deps = {
    getClient: () => client,
    config,
    home,
    sessionId: () => ctx?.sessionManager.getSessionId() ?? "",
    sessionEnv,
    trackTask,
    markNotifyOnExit,
    clock,
    getRegistry: () => subagentRegistry,
    getIndex: () => workIndex,
    syncWithManager: () => syncWithManager(),
    getPolicy,
    getShellPath,
    getScriptLease: (toolCallId: string) => nestedCallLeases.get(toolCallId),
  };

  monitorRegistry = new MonitorRegistry({
    getClient: () => client,
    sessionEnv,
    getNotifyCenter: () => notifyCenter,
    trackTask,
    clock,
    logEvent,
    getShellPath,
    toast: (message, type) => {
      if (ctx?.hasUI) ctx.ui.notify(message, type);
    },
    onExited: (taskId, event) => patchExited(taskId, event),
    afterStop: () => void syncWithManager(),
  });

  const compactRecovery = attachCompactRecovery(pi, {
    getCenter: () => notifyCenter,
    getCtx: () => ctx,
    listRunningMonitors: () =>
      (monitorRegistry?.listActive() ?? []).map((mon) => ({
        id: mon.taskId,
        description: mon.description,
        remaining: mon.persistent ? "persistent" : `${formatDuration(mon.remainingMs ?? 0)} remaining`,
        ...(mon.wakeOn ? { wakeOn: mon.wakeOn } : {}),
      })),
  });

  const initialPolicy = getPolicy();
  const bashTool = createBashOverride(deps);
  const syncPolicyTools = () => {
    const policy = getPolicy();
    const meta = describeBashTool(deps);
    bashTool.description = meta.description;
    bashTool.promptSnippet = meta.promptSnippet;
    if (!policy.hostCanWake) {
      try {
        const active = pi.getActiveTools?.();
        if (Array.isArray(active)) {
          const filtered = active.filter((name) => name !== "task_start" && name !== "monitor");
          if (filtered.length !== active.length) {
            pi.setActiveTools?.(filtered);
          }
        }
      } catch {
        // Detached or minimal test host.
      }
    }
  };
  pi.registerTool(bashTool);
  if (initialPolicy.exposeTaskStart) {
    pi.registerTool(createTaskStartTool({
      getClient: () => client,
      home,
      sessionId: () => ctx?.sessionManager.getSessionId() ?? "",
      sessionEnv,
      trackTask,
      markNotifyOnExit,
      getShellPath,
      clock,
      getIndex: () => workIndex,
      getPolicy,
    }));
  }
  pi.registerTool(createTaskListTool({
    ...deps,
    getIndex: () => workIndex,
    getMonitorLive: () => monitorRegistry?.listActive() ?? [],
  }));
  pi.registerTool(createTaskOutputTool({ ...deps, getIndex: () => workIndex }));
  pi.registerTool(
    createTaskStopTool({
      ...deps,
      getIndex: () => workIndex,
      noteStopRequested: (id) => monitorRegistry?.noteStopRequested(id),
    }),
  );
  if (initialPolicy.exposeMonitor) {
    pi.registerTool(createMonitorTool(monitorRegistry, () => workIndex, getPolicy));
  }
  if (codemodeMode !== "off") {
    registerCodemodeAdapter(pi, {
      mode: codemodeMode,
      tracker: scriptTracker,
      getSessionKey: () => ctx?.sessionManager.getSessionId() ?? "",
      getClient: () => client,
      getShellPath,
      exposeTaskStart: initialPolicy.exposeTaskStart,
    });
  }
  registerTasksCommand(pi, {
    getRegistry: () => subagentRegistry,
    getIndex: () => workIndex,
    getClient: () => client,
    home,
    sessionId: () => ctx?.sessionManager.getSessionId() ?? "",
    clock,
    syncWithManager: deps.syncWithManager,
  });
  registerAttachCommand(pi, {
    getClient: () => client,
    getRegistry: () => subagentRegistry,
  });
  famulusInfo = {
    extensionVersion: EXTENSION_VERSION,
    configPath: join(home, "config.json"),
    managerPath,
    describeSearch: () => describeManagerSearch(config, home),
    getClient: () => client,
    messagingEnabled: false,
  };
  registerFamulusCommand(pi, famulusInfo);
  monitorRegistry.onChange(() => {
    for (const mon of monitorRegistry.listActive()) {
      const existing = workIndex.get(mon.taskId);
      // Never revive a row that already ended (an exit can beat registration).
      if (existing && existing.status !== "running" && existing.status !== "pending") continue;
      workIndex.upsert({
        id: mon.taskId,
        kind: "monitor",
        status: "running",
        title: mon.description,
        command: taskMeta.get(mon.taskId)?.command,
        cwd: taskMeta.get(mon.taskId)?.cwd,
        startedAt: existing?.startedAt ?? mon.startedAt,
        outputPath: existing?.outputPath,
        stderrPath: existing?.stderrPath,
        countsAsWorker: false,
      });
    }
  });

  // M3: subagent tool. The registry/runner are (re)built on every session_start;
  // the tool resolves them lazily through getters.
  const subagentConfig = resolveSubagentConfig(config);
  // M4: comms host bridges the registry and the NotifyCenter. A single Comms
  // instance lives at extension scope (mailbox is per-run namespaced; pending
  // waiters are resolved via dispose() on session_shutdown).
  let watchResume: (childId: string) => void = () => {};
  /** The subagent tool's completion report, sent once per terminal state of a run. */
  let reportRun: (runId: string) => void = () => {};
  const resolveChildAgent = (name: string | undefined) => {
    const loader = agentLoader;
    if (!loader) return resolveAgentDef([], name); // builtins-only fallback
    return resolveAgentDef(loader.reload().definitions, name);
  };
  const sessionLookup = () => ({
    cwd: ctx?.cwd ?? process.cwd(),
    agentDir: getAgentDir(),
    envDir: process.env.PI_CODING_AGENT_SESSION_DIR,
    trusted: ctx?.isProjectTrusted() ?? false,
  });
  /** What reviving a recorded child will do; its `prompt_head` is its task. */
  const planRecordedRevival = async (childId: string): Promise<RevivalPlan | undefined> => {
    const rec = findAgentChildRecord(home, childId, ctx?.sessionManager.getSessionId() ?? noticeSessionId ?? undefined);
    if (!rec) return undefined;
    const plan = await planRevival(client, home, childId, rec.session_file, sessionLookup(), {
      hadConversation: () => hadConversation(rec),
      noteConversation: () => {
        try {
          return noteAgentConversation(home, rec.session_id, childId);
        } catch (err) {
          recordSessionWarn(WARN_CODE.RECOVER_SESSION, err, { child_id: childId, run_id: rec.run_id });
          return false;
        }
      },
    });
    return { ...plan, task: wholePrompt(rec.prompt_head) };
  };
  const recordSources = {
    recordedRuns: (): RunRecord[] => {
      const sid = ctx?.sessionManager.getSessionId() ?? noticeSessionId ?? undefined;
      if (!sid) return [];
      const runs = new Map<string, AgentChildRecord[]>();
      for (const rec of loadAgentChildRecords(home, { sessionId: sid, includeTerminal: true })) {
        runs.set(rec.run_id, [...(runs.get(rec.run_id) ?? []), rec]);
      }
      return [...runs].map(([runId, records]) => runRecordOf(runId, records));
    },
  };
  const recoverChild = async (childId: string, plan?: RevivalPlan, conversation?: Conversation) => {
    const registry = subagentRegistry;
    if (!registry) return undefined;
    const rec = findAgentChildRecord(home, childId, ctx?.sessionManager.getSessionId() ?? noticeSessionId ?? undefined);
    if (!rec) return undefined;
    if (registry.live(rec.child_id)) {
      return registry.get(rec.run_id);
    }
    const workKind = AGENT_WORK_KINDS.includes(rec.work_kind as AgentWorkKind)
      ? rec.work_kind as AgentWorkKind
      : undefined;
    const loader = agentLoader;
    const agent = resolveAgentDef(loader ? loader.reload().definitions : [], rec.agent);
    registry.adoptExisting({
      runId: rec.run_id,
      childId: rec.child_id,
      name: rec.name,
      agent: rec.agent,
      workKind,
      startedAt: rec.started_at,
      prompt: rec.prompt_head,
      prior: priorStateOf(rec),
    });
    await registry.attachChild({
      childId: rec.child_id,
      runId: rec.run_id,
      name: rec.name,
      prompt: rec.prompt_head ?? "",
      agent,
      timeoutMs: subagentConfig.timeoutMs,
      depth: 1,
      resume: { sessionFile: rec.session_file, plan },
      ...(conversation ? { conversation } : {}),
      ...(workKind ? { workKind } : {}),
    });
    return registry.get(rec.run_id);
  };
  const commsHost = createRegistryCommsHost({
    getRegistry: () => subagentRegistry,
    getNotifyCenter: () => notifyCenter,
    onResumeAccepted: (childId) => watchResume(childId),
    revive: async (childId, message) => {
      const registry = subagentRegistry;
      if (!registry) return message;
      const found = resolveTarget({ held: () => registry.list(), recorded: recordSources.recordedRuns }, { childId });
      if (!found) return message;
      const revived = await reviveChild(
        { registry, recoverChild, planRevival: planRecordedRevival, resolveAgent: resolveChildAgent },
        found.run,
        childId,
        message,
      );
      return revived.prompt ?? message;
    },
    recordedChildren: () => {
      const sid = ctx?.sessionManager.getSessionId() ?? noticeSessionId ?? undefined;
      if (!sid) return [];
      return loadAgentChildRecords(home, { sessionId: sid, includeTerminal: true })
        .map((rec) => ({ childId: rec.child_id, runId: rec.run_id, name: rec.name, status: rec.status }));
    },
  });
  const comms: CommsWithOrigin = createComms(commsHost, {
    decisionTimeoutMs: subagentConfig.decisionTimeoutMs,
    clock,
    logEvent,
  });
  registerReplyCommand(pi, comms);
  pi.registerTool(
    createSubagentTool({
      getRegistry: () => subagentRegistry,
      getNotifyCenter: () => notifyCenter,
      // deferred: these loops stop at the first record that cannot be written, here and in onWakeUndelivered | impact: if the wake also fails to land, a later sibling has no wake_due and a restart does not replay it | trigger: a report of a lost completion on a session with write errors
      onTerminalWake: (run) => {
        const sid = ctx?.sessionManager.getSessionId() ?? noticeSessionId ?? "";
        for (const child of run.children) {
          const rec = findAgentChildRecord(home, child.childId, sid);
          if (!rec) continue;
          writeAgentChildRecord(home, { ...rec, wake_due: true });
        }
      },
      onWakeUndelivered: (info) => {
        const rec = recordSessionWarn(WARN_CODE.WAKE_UNDELIVERED, info.error, {
          run_id: info.runId,
          attempts: info.attempts,
        });
        const run = subagentRegistry?.get(info.runId);
        for (const child of run?.children ?? []) {
          workIndex.patch(child.childId, { reconcileError: rec.message, reconcileCode: rec.code });
          const existing = findAgentChildRecord(home, child.childId, ctx?.sessionManager.getSessionId() ?? noticeSessionId ?? undefined);
          if (existing) {
            writeAgentChildRecord(home, {
              ...existing,
              wake_due: true,
              reconcile_error: rec.message,
              reconcile_code: rec.code,
            });
          }
        }
      },
      getIndex: () => workIndex,
      budgetMs: () => subagentConfig.budgetMs,
      defaultTimeoutMs: subagentConfig.timeoutMs,
      clock,
      registerResumeWatch: (watch) => {
        watchResume = watch;
      },
      registerRunReport: (report) => {
        reportRun = report;
      },
      resolveAgent: resolveChildAgent,
      planRevival: planRecordedRevival,
      ...recordSources,
      recoverChild,
      listModels: () => {
        const current = ctx?.model;
        return modelCandidates({
          getModelRegistry: () => ctx?.modelRegistry ?? null,
          getScopedModels: () => ctx?.scopedModels ?? [],
        }).map((c) => ({
          ...c,
          current: current !== undefined && c.provider === current.provider && c.id === current.id,
        }));
      },
    }),
  );
  // M4: parent-side agent_message tool (child-side variant is injected into
  // each child session via customTools, see below).
  pi.registerTool(createAgentMessageTool(comms, { kind: "parent" }, commsHost, clock));

  const adoptHostedChildren = async (sessionId: string, sessionFile?: string): Promise<void> => {
    if (!recoverPreviousProcess || !sessionId) return;
    const registry = subagentRegistry;
    const manager = client;
    const center = notifyCenter;
    if (!registry || !manager?.isAvailable() || manager.protocolLevel() < 6) return;
    const replaced = (): boolean => client !== manager || subagentRegistry !== registry || notifyCenter !== center;
    const noticed = collectNoticedWakeIds(sessionFile ?? noticeSessionFile);
    // A run is reported whole, so its finished children are read too.
    const runs = new Map<string, AgentChildRecord[]>();
    for (const rec of loadAgentChildRecords(home, { sessionId, includeTerminal: true })) {
      runs.set(rec.run_id, [...(runs.get(rec.run_id) ?? []), rec]);
    }
    const warnRecovery = (rec: AgentChildRecord, err: unknown): void => {
      recordSessionWarn(WARN_CODE.RECOVER_SESSION, err, { child_id: rec.child_id, run_id: rec.run_id });
    };
    /** What the record of a child that ended with no parent told becomes. */
    const endedAs = (
      rec: AgentChildRecord,
      status: "completed" | "failed" | "interrupted",
      text: string,
      error = rec.error ?? (status === "failed" ? "hosted child process failed" : "parent session ended"),
    ): AgentChildRecord => {
      const failure = status === "completed" ? {} : { error };
      const endReason = agentEndReason(status, failure);
      return {
        ...rec,
        status,
        ended_at: rec.ended_at ?? clock.now(),
        ...failure,
        ...(endReason && !rec.end_reason ? { end_reason: endReason } : {}),
        ...(text ? { result_tail: tailOf(text) } : {}),
      };
    };
    const markReplayed = (rec: AgentChildRecord): void => {
      const turn = rec.turn ?? 1;
      replayedChildWakes.add(`${rec.run_id}:${rec.child_id}:${turn}`);
      replayedChildWakes.add(`${rec.run_id}:${rec.child_id}`);
    };

    for (const [runId, records] of runs) {
      records.sort((a, b) => a.started_at - b.started_at);
      const live = new Map<string, AgentDefinition>();
      const ended = new Map<string, AgentChildRecord>();
      for (const rec of records) {
        // Running/pending on disk or still owed: a completed sync result is not a wake to replay.
        if (!isAgentStatusActive(rec.status) && rec.wake_due !== true) continue;
        if (registry.handle(rec.child_id)) continue;
        try {
          const turn = rec.turn && rec.turn > 1 ? rec.turn : 1;
          const genKey = `${rec.run_id}:${rec.child_id}:${turn}`;
          const runChildKey = `${rec.run_id}:${rec.child_id}`;
          if (noticed.has(genKey) || (turn === 1 && (noticed.has(runChildKey) || noticed.has(rec.child_id)))) {
            // Already in the session file: drop a flag that was never cleared.
            acknowledgeWake(home, rec.session_id, rec.run_id, rec.child_id, turn);
            continue;
          }
          if (replayedChildWakes.has(genKey) || (turn === 1 && replayedChildWakes.has(runChildKey))) continue;
          if (!isAgentStatusActive(rec.status)) {
            const status = rec.status === "failed" ? "failed" : rec.status === "completed" ? "completed" : "interrupted";
            ended.set(rec.child_id, endedAs(rec, status, ""));
            continue;
          }
          const found = await lookupRecordedChild(manager, rec);
          if (replaced()) return;
          // Output produced while no parent was watching.
          if (found?.last_text) {
            try {
              noteAgentConversation(home, rec.session_id, rec.child_id);
            } catch (err) {
              // The child is adopted all the same.
              warnRecovery(rec, err);
            }
          }
          const activity = typeof found?.activity === "string" ? found.activity : "";
          if (found && (activity === "running" || activity === "starting")) {
            try {
              const loader = agentLoader;
              live.set(rec.child_id, resolveAgentDef(loader ? loader.reload().definitions : [], rec.agent));
            } catch (err) {
              warnRecovery(rec, err);
              // deferred: a child the daemon still runs is not aborted here | impact: it is shown interrupted while its process may finish a turn nobody is told about | trigger: a report of an interrupted child that kept working
              const error = `could not reattach: ${err instanceof Error ? err.message : String(err)}`;
              ended.set(rec.child_id, endedAs(rec, "interrupted", "", error));
            }
            continue;
          }
          if (!found) continue; // settleDeadHostedChildren reports a true loss
          const lastSettle = typeof found.last_settle === "string" ? found.last_settle : "";
          let text = typeof found.last_text === "string" ? found.last_text : "";
          if (!text && !rec.result_tail) {
            try {
              const disk = JSON.parse(await readFile(join(home, "agents", `${rec.child_id}.json`), "utf8")) as { last_text?: string };
              if (typeof disk.last_text === "string") text = disk.last_text;
            } catch { /* no daemon persist */ }
          }
          const status =
            lastSettle === "aborted" ? "interrupted"
            : lastSettle === "failed" || activity === "failed" ? "failed"
            : lastSettle === "completed" ? "completed"
            : "interrupted";
          ended.set(rec.child_id, endedAs(rec, status, text));
        } catch (err) {
          // One bad record must not skip shell/monitor recovery.
          warnRecovery(rec, err);
        }
      }
      if (replaced()) return;
      if (live.size === 0 && ended.size === 0) continue;
      try {
        // Written ahead of the report, which may wait for a live sibling.
        for (const rec of ended.values()) {
          try {
            writeAgentChildRecord(home, { ...rec, wake_due: true });
          } catch (err) {
            warnRecovery(rec, err);
          }
          markReplayed(rec);
        }
        // Every child is registered before any is attached, so that one
        // that fails does not leave the run looking finished.
        for (const rec of records) {
          const gone = ended.get(rec.child_id);
          const attaching = live.has(rec.child_id);
          // The others only complete the run's report.
          if (!gone && !attaching && isAgentStatusActive(rec.status)) continue;
          registry.adoptExisting({
            runId,
            childId: rec.child_id,
            name: rec.name,
            agent: rec.agent,
            workKind: AGENT_WORK_KINDS.includes(rec.work_kind as AgentWorkKind) ? rec.work_kind as AgentWorkKind : undefined,
            startedAt: rec.started_at,
            prompt: rec.prompt_head,
            live: attaching,
            owed: true,
            // A new handle counts from zero; the record has the rest.
            prior: priorStateOf(gone ?? rec),
          });
        }
        const attached: string[] = [];
        for (const rec of records) {
          const agent = live.get(rec.child_id);
          if (!agent) continue;
          const workKind = AGENT_WORK_KINDS.includes(rec.work_kind as AgentWorkKind)
            ? rec.work_kind as AgentWorkKind
            : undefined;
          try {
            await registry.attachLiveChild({
              childId: rec.child_id,
              runId,
              name: rec.name,
              prompt: rec.prompt_head ?? "",
              agent,
              timeoutMs: subagentConfig.timeoutMs,
              depth: 1,
              resume: { sessionFile: rec.session_file },
              ...(workKind ? { workKind } : {}),
            });
            attached.push(rec.child_id);
          } catch (err) {
            if (replaced()) return;
            warnRecovery(rec, err);
            // The registry has settled it; the parent is still owed the news.
            // deferred: a child the daemon still runs is not aborted here | impact: it is shown interrupted while its process may finish a turn nobody is told about | trigger: a report of an interrupted child that kept working
            try {
              const stored = findAgentChildRecord(home, rec.child_id, rec.session_id) ?? rec;
              writeAgentChildRecord(home, { ...stored, status: "interrupted", wake_due: true });
            } catch (writeError) {
              warnRecovery(rec, writeError);
            }
            markReplayed(rec);
          }
          if (replaced()) return;
        }
        for (const childId of attached) watchResume(childId);
        // Nothing is sent while a child of the run is still live.
        reportRun(runId);
      } catch (err) {
        warnRecovery(records[0], err);
      }
    }
  };

  /** Session whose runtime a /reload parked; the reloaded instance's session_start resumes it. */
  let parkedSessionId: string | null = null;
  /** Old session identity for teardown notices after detach / attach. */
  let noticeSessionId: string | undefined;
  let noticeSessionFile: string | undefined;
  const MONITOR_TEARDOWN_SEND_TIMEOUT_MS = 2_000;
  type MonitorTeardownReason = "new" | "resumed" | "forked" | "handoff-ended" | "session-mismatch";
  const mappedTeardownReason = (reason: string | undefined): MonitorTeardownReason | null => {
    if (reason === "new") return "new";
    if (reason === "resume") return "resumed";
    if (reason === "fork") return "forked";
    if (reason === "session-mismatch") return "session-mismatch";
    return null;
  };
  const emitMonitorTeardownNotice = async (mapped: MonitorTeardownReason, dest: "live" | "file"): Promise<void> => {
    const noticed = collectNoticedMonitorIds(noticeSessionFile);
    const active = (monitorRegistry?.listActive() ?? []).filter((mon) => !noticed.has(mon.taskId));
    if (active.length === 0) return;
    const now = clock.now();
    const sid = noticeSessionId ?? ctx?.sessionManager.getSessionId() ?? "";
    const monitors = active.map((mon) => ({
      id: mon.taskId,
      description: mon.description,
      elapsedMs: Math.max(0, now - mon.startedAt),
      outputPath: workIndex.get(mon.taskId)?.outputPath || taskOutputPath(home, sid, mon.taskId),
    }));
    const formatted = formatFamulusWake({
      kind: "monitor-session-end",
      reason: mapped,
      ids: monitors.map((monitor) => monitor.id),
      monitors,
    });
    const message = stampWakeAsOf(
      { customType: formatted.customType, content: formatted.content, details: formatted.details, display: true },
      now,
    );
    if (dest === "live") {
      let timeout: unknown = null;
      try {
        await Promise.race([
          Promise.resolve(pi.sendMessage(
            { customType: message.customType, content: message.content, display: true, details: message.details },
            { triggerTurn: false },
          )),
          new Promise<never>((_resolve, reject) => {
            timeout = clock.setTimeout(() => reject(new Error("live send timed out")), MONITOR_TEARDOWN_SEND_TIMEOUT_MS);
            if (timeout) clock.unref?.(timeout);
          }),
        ]);
      } catch (error) {
        logEvent("monitor.teardown-fallback", {
          reason: mapped,
          error: error instanceof Error ? error.message : String(error),
        });
        appendWakeToOldSessionFile(message);
      } finally {
        if (timeout !== null) clock.clearTimeout(timeout);
      }
      return;
    }
    appendWakeToOldSessionFile(message);
  };
  const appendWakeToOldSessionFile = (message: { content: string; details?: unknown }): void => {
    const file = noticeSessionFile;
    if (!file) return;
    try {
      SessionManager.open(file).appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, message.content, true, message.details);
    } catch {
      // Missing or unreadable session file: teardown still proceeds.
    }
  };
  const deliverPendingMonitorTerminals = (dest: "live" | "file"): void => {
    const center = notifyCenter;
    if (!center) return;
    if (dest === "live") {
      center.flush();
      return;
    }
    const messages = center.drainPendingMonitorTerminals();
    for (const message of messages) {
      appendWakeToOldSessionFile(stampWakeAsOf(
        { customType: message.customType, content: message.content, details: message.details, display: true },
        clock.now(),
      ));
    }
  };
  const startFleetWidget = (startCtx: ExtensionContext) => {
    if (!startCtx.hasUI) return;
    fleetWidget = new FleetWidget({
      index: workIndex,
      getUi: () => (ctx?.hasUI ? (ctx.ui as never) : null),
      clock,
      onTui: (tui) => osc7501?.attachTerminal(tui),
    });
    fleetWidget.start();
  };

  // Herdr pane status for the fleet: a second reporter source beside the
  // stock `herdr:pi` integration, active only while the fleet is non-empty.
  // Recreated per session start; on /reload the registry survives, so the
  // refresh immediately republishes the live fleet.
  const attachHerdrStatus = (mode: string | undefined) => {
    herdrStatus?.dispose();
    osc7501?.dispose();
    herdrStatus = new HerdrStatusReporter({
      log: (note, fields) => logEvent("herdr.status", { note, ...fields }),
    });
    osc7501 = new Osc7501StatusReporter();
    herdrStatus.attach(mode);
    osc7501.attach(mode);
    const children = subagentRegistry?.activeChildren() ?? [];
    herdrStatus.refresh(children);
    osc7501.onRunsChanged(children);
  };

  pi.on("session_start", async (event, startCtx) => {
    recoverPreviousProcess = event.reason !== "reload";
    if (event.reason !== "reload") orphanedRunningMonitors.clear();
    const startFile = startCtx.sessionManager.getSessionFile?.();
    if (parkedSessionId !== null) {
      const resumed = event.reason === "reload" && startCtx.sessionManager.getSessionId() === parkedSessionId;
      parkedSessionId = null;
      if (resumed) {
        // Same session after /reload: the client, registry and monitors kept
        // running; only the context and the UI belong to the new instance.
        ctx = startCtx;
        noticeSessionId = startCtx.sessionManager.getSessionId();
        noticeSessionFile = startFile;
        binding.ready();
        startFleetWidget(startCtx);
        attachHerdrStatus(startCtx.mode);
        void syncWithManager();
        return;
      }
      binding.discardQueued();
      await teardown({ reason: "session-mismatch", dest: "file" });
    }
    await retiring;
    ctx = startCtx;
    activeWorkMode = resolveEffectiveWorkMode({
      home,
      configWorkMode: config.workMode,
      branch: startCtx.sessionManager.getBranch?.(),
    });
    syncPolicyTools();
    // Persist effective work_mode on the session branch so continuation, wake
    // resume, compaction, and crash recovery keep the exact same preference.
    try {
      pi.appendEntry?.(POLICY_ENTRY_TYPE, { workMode: activeWorkMode });
    } catch {
      // Non-persistent test host.
    }
    noticeSessionId = startCtx.sessionManager.getSessionId();
    noticeSessionFile = startFile;
    binding.ready();
    attachHerdrStatus(startCtx.mode);
    notifyCenter?.dispose();
    notifyCenter = new NotifyCenter({
      sendMessage: (msg, opts) => pi.sendMessage(msg, opts),
      isIdle: () => ctx?.isIdle() ?? true,
      clock,
      logEvent,
      listStillRunning: () =>
        [...notifyOnExit].map((id) => {
          const command = taskMeta.get(id)?.command;
          const title = command ? shellWakeTitle(command) || id : id;
          return { id, title };
        }),
    });
    fleetWidget?.dispose();
    fleetWidget = null;
    comms.dispose(); // Release decision waiters before awaiting child aborts.
    await subagentRegistry?.disposeAll().catch(() => {});
    subagentRegistry = null;

    client = new ManagerClient({
      home,
      sessionId: startCtx.sessionManager.getSessionId(),
      managerPath,
      cwd: startCtx.cwd,
      sessionFile: startCtx.sessionManager.getSessionFile?.(),
      clock,
      log: () => {}, // keep quiet; degradation is surfaced via tools
    });

    // Hosted children run bash in their own process. The parent learns the
    // foreground shell from task_started (origin child-bash) so overrun wakes
    // still carry <shell>.
    const childShells = new ChildShellTracker();
    const parentSessionId = startCtx.sessionManager.getSessionId();
    // Bind this session's notify centre and client. After /new /resume /fork
    // the outer `notifyCenter` is replaced; late events on the old client
    // must not follow that rebinding.
    const sessionNotify = notifyCenter;
    const sessionClient = client;
    client.onEvent((event) => {
      if (client !== sessionClient) return;
      const hosted = event as ManagerEvent & {
        child_id?: string;
        reason?: string;
        request_id?: string;
        message?: string;
        name?: string;
        residency?: string;
        activity?: string;
        driver?: string;
        last_text?: string;
        request?: { type?: string; id?: string; method?: string; title?: string; message?: string };
      };
      if (hosted.event === "agent_comms" && hosted.child_id && hosted.request_id) {
        const reason = hosted.reason === "need_decision" ? "need_decision" : "progress_update";
        if (reason === "need_decision") {
          herdrStatus?.decisionPending(hosted.child_id);
          osc7501?.onDecisionPending(hosted.child_id, hosted.name);
        }
        void comms.contactSupervisor(hosted.child_id, reason, hosted.message ?? "").then((reply) => {
          if (reason === "need_decision") void client?.agentCommsReply(hosted.request_id!, hosted.child_id!, reply).catch(() => {});
        }).catch(() => {}).finally(() => {
          if (reason === "need_decision") {
            herdrStatus?.decisionResolved(hosted.child_id!);
            osc7501?.onDecisionCleared(hosted.child_id!);
          }
        });
        return;
      }
      if (hosted.event === "agent_ui" && hosted.child_id) {
        const request = hosted.request ?? {};
        const method = request.method;
        if (method !== "select" && method !== "confirm" && method !== "input" && method !== "editor") return;
        const title = typeof request.title === "string" ? request.title : "";
        const body = typeof request.message === "string" ? request.message : "";
        herdrStatus?.decisionPendingUi(hosted.child_id, method);
        sessionNotify?.notify({
          customType: "pi-famulus-wake",
          content:
            `System wake — not a new user message.\n\n` +
            `Subagent ${hosted.child_id} is waiting for a ${method}` +
            (title ? `: ${title}` : ".") +
            (body ? `\n${body}` : ""),
          details: {
            kind: "supervisor-request",
            from: hosted.child_id,
            method,
            ...(title ? { title } : {}),
            ...(body ? { message: body } : {}),
          },
        });
        return;
      }
      if (hosted.event === "agent_detach" && hosted.child_id) {
        // The user took the child over directly; its pending question is theirs now.
        herdrStatus?.decisionResolved(hosted.child_id);
        osc7501?.onDecisionCleared(hosted.child_id);
        sessionNotify?.notify({
          customType: "pi-famulus-wake",
          content: `System wake — not a new user message.\n\nThe user talked to ${hosted.name ?? hosted.child_id} directly.\n${hosted.last_text ?? ""}`,
          details: { kind: "supervisor-update", from: hosted.child_id, name: hosted.name ?? hosted.child_id, message: hosted.last_text ?? "" },
        });
        return;
      }
      if (hosted.event === "agent_state" && hosted.child_id) {
        // A dialog answer resumes the run; the child is no longer waiting.
        if (hosted.activity === "running") {
          herdrStatus?.decisionResolved(hosted.child_id);
          osc7501?.onDecisionCleared(hosted.child_id);
        }
        const handle = subagentRegistry?.handle(hosted.child_id) as { pauseStall?: () => void; resumeStall?: () => void } | undefined;
        if (hosted.driver === "user") handle?.pauseStall?.();
        else handle?.resumeStall?.();
        if (hosted.residency === "warm" || hosted.residency === "parked" || hosted.residency === "none") {
          workIndex.patch(hosted.child_id, { residency: hosted.residency });
        }
        return;
      }
      if (event.event === "task_started" && event.task_id) {
        const prior = taskMeta.get(event.task_id);
        taskMeta.set(event.task_id, {
          kind: prior?.kind ?? event.kind ?? "shell",
          command: prior?.command ?? event.command ?? "",
          ...(prior?.cwd !== undefined ? { cwd: prior.cwd } : {}),
          ...(typeof prior?.nice === "number" ? { nice: prior.nice } : {}),
          queued: false,
          ...(typeof event.ts === "number"
            ? { startedAt: event.ts }
            : prior?.startedAt !== undefined
              ? { startedAt: prior.startedAt }
              : {}),
        });
        if (event.origin?.via === "child-bash" && event.origin.child_id) {
          childShells.start(event.origin.child_id, {
            taskId: event.task_id,
            command: event.command ?? "",
            startedAt: typeof event.ts === "number" ? event.ts : clock.now(),
            outputPath: taskOutputPath(home, parentSessionId, event.task_id),
          });
        }
        if (notifyOnExit.has(event.task_id) && typeof event.ts === "number") {
          upsertBackgroundTask(event.task_id, event.ts);
          workIndex.patch(event.task_id, { queued: false });
        } else if (workIndex.get(event.task_id)?.queued) {
          workIndex.patch(event.task_id, { queued: false });
        }
        if (event.kind === "monitor" && !workIndex.get(event.task_id)) {
          workIndex.upsert({
            id: event.task_id,
            kind: "monitor",
            status: "running",
            title: event.command || event.task_id,
            command: event.command,
            cwd: taskMeta.get(event.task_id)?.cwd,
            startedAt: clock.now(),
            countsAsWorker: false,
          });
        }
        return;
      }
      if (event.event === "output" && event.task_id && typeof event.chunk === "string") {
        monitorRegistry?.handleOutput(event.task_id, event.chunk, event.next_cursor, event.monitor_records);
        return;
      }
      if (event.event === "task_exited" && event.task_id) {
        childShells.endByTask(event.task_id);
        if (orphanedRunningMonitors.has(event.task_id)) {
          orphanedRunningMonitors.delete(event.task_id);
          patchExited(event.task_id, event);
          const meta = taskMeta.get(event.task_id);
          taskMeta.delete(event.task_id);
          const description = meta?.title || meta?.command || event.command || event.task_id;
          const status = event.end_reason === "timeout"
            ? "timeout"
            : event.end_reason === "stopped" || event.end_reason === "tui" || event.end_reason === "cli" || event.end_reason === "tool"
              ? "stopped"
              : "exited";
          const facts = {
            ...(event.end_reason ? { endReason: event.end_reason } : {}),
            ...(event.signal ? { signal: event.signal } : {}),
            exitCode: event.exit_code ?? null,
          };
          const duration = typeof event.duration_ms === "number"
            ? `${(event.duration_ms / 1000).toFixed(1)}s`
            : meta?.startedAt !== undefined
              ? formatDuration(clock.now() - meta.startedAt)
              : "unknown duration";
          const detail = `${formatExitFacts(facts)} After ${duration}. No further events will be delivered.`;
          notifyCenter?.notify(formatMonitorTerminal([{
            id: event.task_id,
            description,
            status,
            event: detail,
            exitFacts: facts,
          }]));
          return;
        }
        // A known monitor closes (and patches the index via onExited); an
        // unknown id is buffered in case a monitor start is about to claim it.
        if (monitorRegistry?.handleExit(event.task_id, event)) {
          taskMeta.delete(event.task_id);
          return;
        }
        patchExited(event.task_id, event);
        // Exit may share a socket read with wait done:false, before bash marks
        // the id. Stash and fire on the late mark. Sync waits never mark.
        if (exitGate.onExit(event.task_id, event, false) !== "notify") {
          pruneTaskMeta(taskMeta, notifyOnExit, clock.now());
          return;
        }
        deliverExit(event.task_id, event);
      }
    });
    client.onReconnect(() => {
      if (client !== sessionClient) return;
      void monitorRegistry?.rewatchAll().then(() => {
        if (client === sessionClient) return syncWithManager();
      });
      void (async () => {
        const manager = sessionClient;
        if (client !== manager) return;
        const sid = parentSessionId;
        const lost =
          await settleDeadHostedChildren(sid, { interruptLive: true });
        if (lost.length > 0) {
          sessionNotify?.notify({
            customType: "pi-famulus-wake",
            content: [
              "System wake — not a new user message.",
              "",
              "The daemon restarted. Hosted children that were running are gone.",
              ...lost.map((rec) => `Interrupted subagent ${rec.child_id} (${rec.name}).`),
            ].join("\n"),
            details: { kind: "session-recovery", children: lost.map((rec) => rec.child_id) },
          });
        }
      })().catch((err) => {
        recordSessionWarn(WARN_CODE.RECOVER_SESSION, err);
      });
    });

    const transcripts = new TranscriptWriter(home, clock);
    // M3: subagent registry + in-process runner + fleet widget. The runner's
    // per-generation admission goes through the registry; the session factory
    // resolves models/cwd lazily from ctx.
    const registry = new SubagentRegistry({
      clock,
      onEvictChild: (childId) => transcripts.forget(childId),
      // The archive outlives records by weeks; an id seen there is still spoken for.
      childIdTaken: (childId) =>
        existsSync(agentRecordPath(home, startCtx.sessionManager.getSessionId(), childId)) ||
        childSessionExists(home, childId, sessionLookup()),
    });
    // M5: agent definitions, reloaded lazily (mtime-cached) per subagent call.
    agentLoader = createAgentLoader({
      userDir: join(homedir(), ".pi", "agent", "agents"),
      projectDir: join(startCtx.cwd, ".pi", "agents"),
    });
    const agentLoadErrors = agentLoader.reload().errors;
    if (agentLoadErrors.length > 0 && startCtx.hasUI) {
      startCtx.ui.notify(
        `pi-famulus: skipped ${agentLoadErrors.length} invalid agent definition(s): ` +
          agentLoadErrors.map((e) => `${e.path} (${e.error})`).join("; "),
        "warning",
      );
    }
    const createSession = createHostedSessionFn({
      getModelRegistry: () => ctx?.modelRegistry ?? null,
      getModelRuntime: () => {
        const registry = ctx?.modelRegistry as { runtime?: unknown } | null | undefined;
        return registry?.runtime;
      },
      getParentModel: () => ctx?.model,
      getParentThinkingLevel: () => ctx?.thinkingLevel,
      getScopedModels: () => ctx?.scopedModels ?? [],
      getCwd: () => ctx?.cwd ?? process.cwd(),
      getProjectTrusted: () => ctx?.isProjectTrusted() ?? false,
      getClient: () => client,
      getHome: () => home,
      hadConversation: (childId) => {
        const rec = findAgentChildRecord(home, childId, sessionId);
        return rec ? hadConversation(rec) : true;
      },
      noteConversation: (childId) => {
        try {
          return noteAgentConversation(home, sessionId, childId);
        } catch (err) {
          recordSessionWarn(WARN_CODE.RECOVER_SESSION, err, { session_id: sessionId });
          return false;
        }
      },
      extensionEntry: fileURLToPath(import.meta.url),
      piCommand: subagentConfig.piCommand,
    });
    // The registry outlives startCtx across a /reload, which leaves startCtx
    // stale; its closures keep plain values instead.
    const sessionId = startCtx.sessionManager.getSessionId();
    const sessionCwd = startCtx.cwd;
    const syncTranscript = (childId: string): string | undefined => {
      const handle = registry.handle(childId);
      if (!handle) return undefined;
      return transcripts.sync(sessionId, childId, handle.conversation());
    };
    const runner = new InProcessRunner({
      createSession,
      clock,
      stallMs: subagentConfig.stallMs,
      stallRetries: subagentConfig.stallRetries,
      stallRetryDelayMs: subagentConfig.stallRetryDelayMs,
      overrunRepeatMs: subagentConfig.overrunRepeatMs,
      hardTimeoutMs: subagentConfig.hardTimeoutMs,
      acquire: async (req, ticket) => {
        const reservation = await registry.reserveChildSlot(req.childId, ticket);
        try {
          reservation.admit();
        } catch (error) {
          reservation.release();
          throw error;
        }
        return reservation.release;
      },
      onActivity: (childId) => {
        syncTranscript(childId);
        const totals = registry.handle(childId) && registry.usage(childId);
        if (totals) {
          const { tokenUsage: usage, wallUsage: wall } = totals;
          const metrics = {
            tokens_input: usage.input,
            tokens_output: usage.output,
            tokens_cache_read: usage.cacheRead,
            tokens_cache_write: usage.cacheWrite,
            llm_ms: wall.llmMs,
            tool_ms: wall.toolMs,
            queue_ms: wall.queueMs,
            wall_other_ms: wall.otherMs,
            wall_approximate: wall.approximate,
          };
          updateAgentChildMetrics(home, sessionIdForAgents(), childId, metrics);
          logEvent("agent.usage", { child_id: childId, ...metrics });
        }
      },
      onStall: (childId, attempt) => {
        // One event per stall detection: an auto-resume follows unless the
        // retry budget (stallRetries) is already spent.
        logEvent("agent.stall", { child_id: childId, attempt });
        notifyCenter?.notify({
          customType: "pi-famulus-wake",
          content:
            `System wake — not a new user message.\n\n` +
            `Subagent ${childId} stalled with no activity (attempt ${attempt}); retrying.`,
          details: { kind: "subagent-stall", child_id: childId, attempt },
        });
      },
      onToolLoop: (childId, toolName, args) => {
        const argText = args && typeof args === "object" ? JSON.stringify(args) : String(args ?? "");
        notifyCenter?.notify({
          customType: "pi-famulus-wake",
          content:
            `System wake — not a new user message.\n\n` +
            `Subagent ${childId} called ${toolName} three times in a row with the same arguments${argText ? `: ${argText}` : "."}`,
          details: { kind: "subagent-loop", child_id: childId, tool: toolName, args },
        });
      },
      // Soft deadline: the child keeps running; the parent decides.
      onOverrun: createOverrunNotifier({
        now: () => clock.now(),
        registry,
        shells: childShells,
        stat: (path) => {
          try {
            const st = statSync(path);
            return { size: st.size, mtimeMs: st.mtimeMs };
          } catch {
            return null;
          }
        },
        notify: (wake) => notifyCenter?.notify(wake),
        logEvent,
      }),
    });
    registry.setRunner(runner);
    subagentRegistry = registry;
    // Persist child records so `pi-famulus ls` / task_list can see in-process agents.
    const sessionIdForAgents = () => sessionId;
    const previousAgentStatus = new Map<string, string>();
    registry.onTransition((run) => {
      const sid = sessionIdForAgents();
      for (const c of run.children) {
        const previousStatus = previousAgentStatus.get(c.childId);
        if (c.status === "running" && previousStatus !== "running") {
          logEvent("agent.start", {
            child_id: c.childId,
            run_id: run.runId,
            name: c.name,
            agent: c.agent,
            work_kind: c.workKind ?? "other",
            queue_ms: c.queueMs ?? 0,
            ...(c.model ? { model: c.model } : {}),
          });
        }
        if (["completed", "failed", "interrupted"].includes(c.status) && previousStatus !== c.status) {
          const error = c.result?.error;
          // Only the opt-in hard ceiling settles with error=timeout now.
          if (error === "timeout") logEvent("agent.timeout", { child_id: c.childId });
          logEvent("agent.settle", {
            child_id: c.childId,
            status: c.status,
            ...(error ? { error } : {}),
            work_kind: c.workKind ?? "other",
            ...(c.result?.stalls ? { stalls: c.result.stalls } : {}),
            ...(c.queueMs !== undefined ? { queue_ms: c.queueMs } : {}),
            duration_ms: c.result?.durationMs ?? Math.max(0, clock.now() - c.startedAt),
            ...(c.result?.queueMs !== undefined ? { queue_ms: c.result.queueMs } : {}),
          });
        }
        previousAgentStatus.set(c.childId, c.status);
        const hosting = registry.handle(c.childId)?.hosting?.();
        const residency = hosting?.residency === "warm" || hosting?.residency === "parked" || hosting?.residency === "none"
          ? hosting.residency
          : undefined;
        const rec: AgentChildRecord = {
          v: 1,
          kind: "agent",
          child_id: c.childId,
          run_id: run.runId,
          session_id: sid,
          name: c.name,
          agent: c.agent,
          work_kind: c.workKind ?? "other",
          ...(c.queueMs !== undefined ? { queue_ms: c.queueMs } : {}),
          ...(c.model !== undefined ? { model: c.model } : {}),
          status: c.status,
          started_at: c.startedAt,
          ...(c.turn !== undefined && c.turn > 1 ? { turn: c.turn } : {}),
          ...(c.status === "running" || c.status === "pending" ? { wake_due: false } : {}),
          tokens_input: c.tokenUsage?.input ?? 0,
          tokens_output: c.tokenUsage?.output ?? 0,
          tokens_cache_read: c.tokenUsage?.cacheRead ?? 0,
          tokens_cache_write: c.tokenUsage?.cacheWrite ?? 0,
          llm_ms: c.wallUsage?.llmMs ?? 0,
          tool_ms: c.wallUsage?.toolMs ?? 0,
          queue_ms: c.wallUsage?.queueMs ?? 0,
          wall_other_ms: c.wallUsage?.otherMs ?? 0,
          wall_approximate: c.wallUsage?.approximate ?? false,
          ...(c.endedAt !== undefined ? { ended_at: c.endedAt } : {}),
          ...(c.result?.error ? { error: c.result.error } : {}),
          ...(c.result?.attempts !== undefined && c.result.attempts > 1
            ? { attempts: c.result.attempts }
            : {}),
          ...(c.result?.stalls ? { stalls: c.result.stalls } : {}),
          ...(c.prompt !== undefined ? { prompt_head: headOf(c.prompt) } : {}),
        };
        const sessionFile = hosting?.sessionFile;
        if (sessionFile) rec.session_file = sessionFile;
        if (c.conversationGone) rec.conversation_gone = true;
        const resultText = c.result?.text ?? c.restored?.resultText;
        if (resultText) rec.result_tail = tailOf(resultText);
        const endReason = agentEndReason(c.status, c.result);
        if (endReason) rec.end_reason = endReason;
        if (c.result?.retryAfter !== undefined) rec.retry_after = c.result.retryAfter;
        const transcript = syncTranscript(c.childId);
        if (transcript) {
          rec.transcript = transcript;
          rec.tool_calls = (c.restored?.toolCalls ?? 0) + transcripts.toolCallCount(c.childId);
        } else if (c.restored?.transcript) {
          rec.transcript = c.restored.transcript;
          rec.tool_calls = c.restored.toolCalls;
        }
        // `run` is in this registry: launched, adopted or recovered here.
        try {
          writeAgentChildRecord(home, rec, { owned: true });
        } catch (err) {
          // The children after this one are still to be written.
          logEvent("agent.record-unwritten", { child_id: c.childId, error: err instanceof Error ? err.message : String(err) });
        }
        workIndex.upsert({
          id: c.childId,
          kind: "agent",
          status: c.status,
          title: `${c.name} (${c.agent})${c.model ? ` ${c.model}` : ""}`,
          startedAt: c.startedAt,
          ...(c.endedAt !== undefined ? { endedAt: c.endedAt } : {}),
          countsAsWorker: false,
          runId: run.runId,
          name: c.name,
          agent: c.agent,
          workKind: c.workKind ?? "other",
          ...(c.queueMs !== undefined ? { queueMs: c.queueMs } : {}),
          ...(c.model !== undefined ? { model: c.model } : {}),
          cwd: sessionCwd,
          ...(c.prompt !== undefined ? { prompt: c.prompt } : {}),
          ...(c.preamble !== undefined ? { preamble: c.preamble } : {}),
          ...(c.result?.text ? { text: c.result.text } : {}),
          ...(c.result?.error ? { error: c.result.error } : {}),
          ...(endReason ? { endReason } : {}),
          ...(residency ? { residency } : {}),
        });
      }
      // The fleet view herdr reports is the union across runs, not this run.
      const liveChildren = subagentRegistry?.activeChildren() ?? [];
      herdrStatus?.refresh(liveChildren);
      osc7501?.onRunsChanged(liveChildren);
    });
    startFleetWidget(startCtx);
    recordTrimmer?.dispose();
    const trimmer = new RecordTrimmer({
      home,
      sessionId,
      pid: process.pid,
      now: () => clock.now(),
      retentionMs: () => finishedAgentRetentionMs(join(home, "config.json")),
      // `ctx` is null while a reload or teardown is in progress.
      fenced: () => ctx !== null && client === sessionClient && sessionClient.isAvailable() && !sessionClient.isRebound?.(),
      inRegistry: (runId) => registry.get(runId) !== undefined,
      holdsWarm: (childId) => registry.handle(childId)?.hosting?.()?.residency === "warm",
      warmChildren: async () => (await sessionClient.status({ includeSessions: false })).warm_agents,
      forget: (childId) => transcripts.forget(childId),
    }, clock);
    recordTrimmer = trimmer;
    sessionClient.onHello?.(() => {
      if (client !== sessionClient) return;
      writeSessionOwner(home, sessionId, EXTENSION_VERSION, clock.now());
      ownedSessionId = sessionId;
      trimmer.start();
    });
    let sessionRecovery: Promise<void> | null = null;
    const recoverSessionWork = (sid: string, file: string | undefined): Promise<void> => {
      sessionRecovery ??= (async () => {
        await adoptHostedChildren(sid, file).catch((err) => {
          recordSessionWarn(WARN_CODE.RECOVER_SESSION, err, { session_id: sid });
        });
        void recoverCrashedSession(sid, file);
        void syncWithManager();
      })();
      return sessionRecovery;
    };
    if (client?.isAvailable()) {
      await recoverSessionWork(startCtx.sessionManager.getSessionId(), startFile);
    }

    // Connect in the background: a cold manager spawn must not stall the
    // first prompt. The cache install, if one is running, finishes first so a
    // missing optional package is not reported before it can be restored.
    // Tools call ensureAvailable() lazily before use.
    if (client !== sessionClient) return;
    const c = sessionClient;
    void nativeRestore
      .then((path) => {
        if (client !== c || !c) return null;
        if (path) c.useManagerPath(path);
        return c.connect();
      })
      .then((ok) => {
        if (ok === null || client !== c || !c) return;
        if (ok) {
          const file = startCtx.sessionManager.getSessionFile?.();
          const sid = startCtx.sessionManager.getSessionId();
          void promptIfHostedSession(c, () => ctx, { sessionFile: file, sessionId: sid }, "start").catch(() => {});
          void recoverSessionWork(sid, file).catch((err) => {
            recordSessionWarn(WARN_CODE.RECOVER_SESSION, err, { session_id: sid });
          });
          return;
        }
        // A /reload may have replaced startCtx by now; report to the live one.
        const current = ctx;
        if (current?.hasUI) {
          const detail = c.lastError();
          const reason = detail ? ` (${detail})` : "";
          const searched = managerPath ? `using ${managerPath}` : `looked in: ${describeManagerSearch(config, home)}`;
          current.ui.notify(
            `pi-famulus unavailable${reason}; ${searched}. ` +
              "Bash runs locally without auto-backgrounding, task_*/monitor are disabled, " +
              "and subagents cannot run bash. Install it or set PI_FAMULUS_MANAGER_PATH (see README Install).",
            "warning",
          );
        }
      })
      .catch(() => {});
  });

  const teardown = async (notice?: { reason: MonitorTeardownReason; dest: "live" | "file" }): Promise<void> => {
    if (notice) await emitMonitorTeardownNotice(notice.reason, notice.dest);
    compactRecovery.dispose();
    deliverPendingMonitorTerminals(notice?.dest ?? "live");
    recordTrimmer?.dispose();
    recordTrimmer = null;
    exitWatchdog.dispose();
    fleetWidget?.dispose();
    fleetWidget = null;
    herdrStatus?.dispose();
    herdrStatus = null;
    osc7501?.dispose();
    osc7501 = null;
    comms.dispose(); // Release decision waiters before awaiting child aborts.
    await subagentRegistry?.disposeAll().catch(() => {});
    subagentRegistry = null;
    agentLoader = null;
    monitorRegistry?.disposeAll();
    notifyCenter?.dispose();
    recoveredSessions.clear();
    replayedChildWakes.clear();
    cleanupSessionSpillFiles();
    const current = client;
    client = null;
    if (current) {
      try {
        if (current.isAvailable()) await current.shutdownSession();
      } catch (err) {
        // Child teardown is best-effort; still release the manager connection.
        recordSessionWarn(WARN_CODE.SHUTDOWN_SESSION, err);
      } finally {
        await current.close().catch(() => {});
      }
    }
    // Last: the directory stays spared while the daemon stops this session's work.
    releaseSessionOwner();
    ctx = null;
  };
  const runtime: FamulusRuntime = {
    attach: (host) => {
      const enabled = messagingAvailable();
      if (famulusInfo) famulusInfo.messagingEnabled = enabled;
      binding.attach(host);
      // Messaging is session-scoped, not parked: reload registers it again
      // without replacing the manager connection or other background work.
      registerIntercom(host, {
        enabled,
        getClient: () => client,
        getPeerApproval: () => loadConfig(home).peerApproval === true,
        getSessionPolicy: () => {
          const p = getPolicy();
          return { workMode: p.workMode, backgroundCapable: p.hostCanWake };
        },
      });
    },
  };

  pi.on("session_before_switch", async (event, switchCtx) => {
    const file = event.targetSessionFile;
    if (!file || !client?.isAvailable()) return;
    const outcome = await promptIfHostedSession(client, () => switchCtx, { sessionFile: file }, "switch");
    if (outcome === "none" || outcome === "takeover") return;
    return { cancel: true };
  });

  pi.on("session_shutdown", async (event) => {
    if (event.reason === "reload" && ctx) {
      // Keep the session's shells, monitors and subagents running; the
      // reloaded instance adopts this runtime.
      parkedSessionId = ctx.sessionManager.getSessionId();
      noticeSessionId = parkedSessionId;
      noticeSessionFile = ctx.sessionManager.getSessionFile?.();
      fleetWidget?.dispose();
      fleetWidget = null;
      ctx = null;
      binding.detach();
      parkRuntime({
        version: EXTENSION_VERSION,
        runtime,
        dispose: () => teardown({ reason: "handoff-ended", dest: "file" }),
      });
      return;
    }
    if (shouldDetachOnShutdown(loadConfig(home))) {
      // Hosted supervisor: release this process's socket without aborting
      // children or stopping shells/monitors. The daemon applies disconnect
      // grace; a later process rebinds the same session_id.
      noticeSessionId = ctx?.sessionManager.getSessionId();
      noticeSessionFile = ctx?.sessionManager.getSessionFile?.();
      // Leave undelivered wakes on disk (task records / wake_due). Reconnect
      // replays them with a real notify so the model gets a turn.
      notifyCenter?.discardPendingWakes();
      fleetWidget?.dispose();
      fleetWidget = null;
      compactRecovery.dispose();
      exitWatchdog.dispose();
      recordTrimmer?.dispose();
      recordTrimmer = null;
      notifyCenter = null;
      binding.detach();
      ctx = null;
      const current = client;
      client = null;
      if (current) await current.close().catch(() => {});
      releaseSessionOwner();
      return;
    }
    if (String((ctx as { mode?: string } | null)?.mode) === "print") {
      const ids = [
        ...workIndex.list().filter((item) => item.status === "running" || item.status === "pending").map((item) => item.id),
        ...(subagentRegistry?.activeChildren() ?? []).map((child) => child.childId),
      ];
      const warning = printModeDropWarning([...new Set(ids)]);
      if (warning) process.stderr.write(warning);
    }
    const mapped = mappedTeardownReason(typeof event.reason === "string" ? event.reason : undefined);
    await teardown(mapped ? { reason: mapped, dest: "live" } : undefined);
  });

  pi.on("before_agent_start", async () => {
    syncPolicyTools();
  });

  pi.on("agent_start", async () => {
    herdrStatus?.mainStarted();
    osc7501?.mainStarted();
  });

  pi.on("agent_settled", async () => {
    ackDeliveredWakes();
    notifyCenter?.settled();
    // The stock herdr integration just reported the main loop's idle (herdr
    // renders it done); reassert the fleet state so it wins the seq gate.
    herdrStatus?.mainSettled();
    osc7501?.mainSettled();
  });

  installIdleTurnGuard(pi, {
    enabled: config.idleTurnGuard !== false,
    onTrip: (info) => logEvent("guard.idle-turn", { count: info.count, calls: info.calls }),
  });
  installWaitGuard(pi, {
    enabled: config.waitGuard !== false,
    onBlock: (info) => logEvent("guard.wait", info),
    getContext: ({ parentToolCallId }) => {
      const policy = getPolicy();
      const sessionKey = ctx?.sessionManager.getSessionId() ?? "";
      const isScriptCall = Boolean(
        parentToolCallId &&
          (scriptTracker.lookup(sessionKey, parentToolCallId) ?? scriptTracker.lookupAny(parentToolCallId)),
      );
      return {
        hostCanWake: policy.hostCanWake,
        autoBackgroundBash: policy.autoBackgroundBash,
        isScriptCall,
      };
    },
  });
  installPollGuard(pi, {
    enabled: config.pollGuard !== false,
    getIndex: () => workIndex,
    onBlock: (info) => logEvent("guard.poll", info),
  });

  // A wake entering the model's context (steer / triggerTurn); see wake-delivery.ts.
  pi.on("message_end", async (event) => {
    ackDeliveredWakes();
    queueWakeAcks(event.message);
    const message = onWakeMessageEnd(event.message, {
      now: () => clock.now(),
      logEvent,
      lookup: () => (subagentRegistry ? registryStatusLookup(subagentRegistry) : null),
    });
    return message ? { message } : undefined;
  });

  return runtime;
}
