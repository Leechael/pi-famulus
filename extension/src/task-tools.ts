/**
 * task_* tools (design doc §4.3): inspect and stop manager tasks.
 */
import { Type } from "typebox";
import { realClock, type Clock } from "./clock";
import type { ExtensionContext, ToolDefinition } from "@earendil-works/pi-coding-agent";
import type { ManagerClient, StopResult, TaskRecord } from "./manager-client";
import { fnv1a64 } from "./config";
import { fill, PROMPTS } from "./prompts.generated";
import {
  formatAgentCommand,
  isAgentStatusActive,
  loadAgentChildRecords,
} from "./subagent/agent-records";
import type { SubagentRegistry } from "./subagent/registry";
import type { WorkIndex, WorkItem } from "./work-index";
import { formatAge } from "./work-index";

export interface TaskToolsDeps {
  getClient: () => ManagerClient | null;
  /** Optional: merge in-process subagent children into task_list (§4.3). */
  getRegistry?: () => SubagentRegistry | null;
  /** Fleet /tasks / task_list share this index when present. */
  getIndex?: () => WorkIndex | null;
  home?: string;
  sessionId?: () => string;
  clock?: Clock;
  /** Settle work the manager reports as ended (lost exit events). */
  syncWithManager?: () => Promise<unknown>;
  /** task_stop on a monitor: its leftover lines and exit should not wake the model. */
  noteStopRequested?: (taskId: string) => (() => void) | void;
  /** Live monitor remaining timeout and last output, from the in-session registry. */
  getMonitorLive?: () => Iterable<MonitorLive>;
}

function requireClient(deps: TaskToolsDeps): Promise<ManagerClient> {
  const client = deps.getClient();
  if (!client) {
    return Promise.reject(
      new Error("pi-famulus is not available in this session; task tools are disabled"),
    );
  }
  return client.ensureAvailable().then((ok) => {
    if (!ok) {
      throw new Error("pi-famulus is not available in this session; task tools are disabled");
    }
    return client;
  });
}

function agentTextFor(deps: TaskToolsDeps, id: string): string | undefined {
  const indexed = deps.getIndex?.()?.get(id);
  const isAgent = indexed?.kind === "agent" || id.startsWith("ch_");
  if (!isAgent && !deps.getRegistry?.()?.handle(id)) return undefined;
  const handle = deps.getRegistry?.()?.handle(id);
  const convo = handle?.conversation?.();
  if (convo && convo.length > 0) {
    const text = convo.map((t) => `${t.role}: ${t.text}`).join("\n");
    return indexed?.error ? `${text}\n\nError: ${indexed.error}` : text;
  }
  if (indexed?.text || indexed?.error) {
    return [indexed.text, indexed.error ? `Error: ${indexed.error}` : undefined].filter(Boolean).join("\n\n");
  }
  if (isAgent) return "";
  return undefined;
}

function formatDuration(startedAt: number, endedAt: number | null, now: number): string {
  const end = endedAt ?? now;
  const ms = Math.max(0, end - startedAt);
  if (ms < 1000) return `${ms}ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
  return `${Math.floor(ms / 60_000)}m${Math.round((ms % 60_000) / 1000)}s`;
}

interface MonitorLive {
  taskId: string;
  remainingMs: number | null;
  persistent: boolean;
  lastOutputAt?: number;
  wakeOn?: string;
  stallAfterMs?: number;
}

function formatMonitorLive(live: MonitorLive, now: number): string {
  const timeout = live.persistent ? "persistent" : `timeout in ${formatAge(now, now + (live.remainingMs ?? 0), now)}`;
  const last =
    live.lastOutputAt === undefined ? "no output yet" : `last output ${formatAge(live.lastOutputAt, undefined, now)} ago`;
  const filter = live.wakeOn === undefined ? "" : `; wakes only on /${live.wakeOn}/`;
  const stall = live.stallAfterMs === undefined ? "" : `; stall notice after ${formatAge(now, now + live.stallAfterMs, now)}`;
  return ` ${timeout}; ${last}${filter}${stall}`;
}

function formatTaskLine(task: TaskRecord, now: number): string {
  const isActive = task.status === "running" || task.queued === true;
  const exit =
    task.queued === true
      ? "queued"
      : task.status === "running"
        ? `pid=${task.pid}`
        : task.exit_code !== null
          ? `exit=${task.exit_code}`
          : (task.signal ?? "done");
  const command = task.command.replace(/\s+/g, " ").trim();
  const shortCommand = command.length > 100 ? `${command.slice(0, 99)}…` : command;
  const line =
    `${task.task_id} [${task.kind}] ${task.queued ? "queued" : task.status} (${exit}, ${formatDuration(task.started_at, task.ended_at, now)})` +
    ` "${shortCommand}"`;
  // Deferred .output exposure: omit output path while queued or running.
  if (isActive) return line;
  return `${line}\n    output: ${task.output_path} (${task.output_size} bytes)`;
}

const END_TURN_HINT = PROMPTS["tools.task_output.hint.still-running"];
const LIST_END_TURN_HINT = PROMPTS["tools.task_list.hint.running"];

const taskListParameters = Type.Object({
  all: Type.Optional(
    Type.Boolean({ description: PROMPTS["tools.task_list.param.all"] }),
  ),
});

export function createTaskListTool(
  deps: TaskToolsDeps,
): ToolDefinition<typeof taskListParameters, { tasks: TaskRecord[]; agents: string[] }> {
  return {
    name: "task_list",
    label: "Task List",
    description: PROMPTS["tools.task_list.description"],
    promptSnippet: PROMPTS["tools.task_list.snippet"],
    parameters: taskListParameters,
    async execute(_toolCallId, params, _signal, _onUpdate, _ctx) {
      const client = await requireClient(deps);
      await deps.syncWithManager?.();
      const tasks = await client.list(
        params.all === true,
        params.all ? { excludeChildBash: true } : { runningOnly: true, excludeChildBash: true },
      );
      const index = deps.getIndex?.() ?? null;
      const now = (deps.clock ?? realClock).now();
      const lines: string[] = [];
      const seen = new Set<string>();
      let running = false;
      const monitorLive = new Map<string, MonitorLive>();
      for (const live of deps.getMonitorLive?.() ?? []) monitorLive.set(live.taskId, live);

      const pushItem = (item: WorkItem) => {
        if (seen.has(item.id)) return;
        if (!params.all && item.status !== "running" && item.status !== "pending") return;
        seen.add(item.id);
        const age = formatAge(item.startedAt, item.endedAt, now);
        running ||= item.status === "running" || item.status === "pending";
        let line = `${item.id} [${item.kind}] ${item.status} (${age}) "${item.title}"`;
        if (item.kind === "monitor") {
          const live = monitorLive.get(item.id);
          if (live) line += formatMonitorLive(live, now);
        }
        if (item.reconcileError) {
          line += ` — warn: ${item.reconcileCode ?? "WARN"} ${item.reconcileError}`;
        }
        lines.push(line);
      };

      if (index) {
        for (const item of index.list()) pushItem(item);
      }
      for (const task of tasks) {
        if (seen.has(task.task_id)) continue;
        if (!params.all && task.status !== "running") continue;
        // Sync-waited shells are not in the index and must not be listed as workers.
        if (task.kind === "shell" && !index?.get(task.task_id)) continue;
        seen.add(task.task_id);
        running ||= task.status === "running";
        lines.push(formatTaskLine(task, now));
      }

      const agentLines: string[] = [];
      const live = deps.getRegistry?.()?.activeChildren() ?? [];
      const liveIds = new Set(live.map((c) => c.childId));
      if (deps.home) {
        const own = deps.sessionId?.();
        // No session id means no scope to apply: show nothing rather than everyone's agents.
        // Live children are listed from the registry above. A "running" record
        // it does not hold was left by an earlier pi process of this session.
        const disk = !own ? [] : loadAgentChildRecords(deps.home, {
          sessionId: own,
          includeTerminal: params.all === true,
          connectedSessionIds: new Set<string>(),
        });
        for (const rec of disk) {
          if (liveIds.has(rec.child_id) || seen.has(rec.child_id)) continue;
          if (!params.all && !isAgentStatusActive(rec.status)) continue;
          running ||= isAgentStatusActive(rec.status);
          agentLines.push(
            `${rec.child_id} [agent] ${rec.status} (run=${rec.run_id}) "${formatAgentCommand(rec).replace(/^agent:/, "")}"` +
              (rec.error ? ` — error: ${rec.error}` : "") +
              (rec.reconcile_error ? ` — warn: ${rec.reconcile_code ?? "WARN"} ${rec.reconcile_error}` : ""),
          );
        }
      }

      if (lines.length === 0 && agentLines.length === 0) {
        return {
          content: [{ type: "text", text: PROMPTS["tools.task_list.result.empty"] }],
          details: { tasks: [], agents: [] },
        };
      }
      const header = `${lines.length + agentLines.length} background item(s):`;
      const body = [...lines, ...agentLines];
      return {
        content: [{ type: "text", text: [header, ...body, ...(running ? ["", LIST_END_TURN_HINT] : [])].join("\n") }],
        details: { tasks, agents: agentLines },
      };
    },
  };
}

const taskOutputParameters = Type.Object({
  task_id: Type.String({ description: PROMPTS["tools.task_output.param.task_id"] }),
  cursor: Type.Optional(
    Type.Number({ description: PROMPTS["tools.task_output.param.cursor"] }),
  ),
  max_bytes: Type.Optional(
    Type.Number({ description: PROMPTS["tools.task_output.param.max_bytes"] }),
  ),
});

export interface TaskOutputDetails {
  task_id: string;
  status: string;
  exit_code: number | null;
  cursor: number;
  next_cursor: number;
  total_size: number;
}

const DEFAULT_OUTPUT_BYTES = 65536;
// manager/src/daemon.rs MAX_OUTPUT_READ: clamp before selecting a tail window.
const MAX_OUTPUT_BYTES = 1024 * 1024;

export function createTaskOutputTool(
  deps: TaskToolsDeps,
): ToolDefinition<typeof taskOutputParameters, TaskOutputDetails> {
  // Reading another page is retrieval, not polling. Remember actual returned
  // ranges so tail/explicit reads (or different limits hitting EOF) agree.
  // Bound both task and range histories for long-lived extension sessions.
  const runningReads = new Map<string, { size: number; ranges: Set<string> }>();
  const guardPoll = (id: string, running: boolean, size: number, start: number, end: number, identity = "") => {
    if (!running) {
      runningReads.delete(id);
      return;
    }
    const previous = runningReads.get(id);
    const entry = previous?.size === size ? previous : { size, ranges: new Set<string>() };
    const range = `${start === end ? "empty" : `${start}:${end}`}:${identity}`;
    if (entry.ranges.has(range)) {
      throw new Error(fill("tools.task_output.error.no-new-output", { taskId: id, hint: END_TURN_HINT }));
    }
    entry.ranges.add(range);
    if (entry.ranges.size > 256) entry.ranges.delete(entry.ranges.values().next().value!);
    runningReads.delete(id);
    runningReads.set(id, entry);
    if (runningReads.size > 128) runningReads.delete(runningReads.keys().next().value!);
  };
  return {
    name: "task_output",
    label: "Task Output",
    description: PROMPTS["tools.task_output.description"],
    promptSnippet: PROMPTS["tools.task_output.snippet"],
    parameters: taskOutputParameters,
    async execute(_toolCallId, params, _signal, _onUpdate, _ctx) {
      for (const field of ["cursor", "max_bytes"] as const) {
        const value = params[field];
        if (value !== undefined && (!Number.isSafeInteger(value) || value < 0)) {
          throw new TypeError(`${field} must be a nonnegative safe integer`);
        }
      }
      const agentText = agentTextFor(deps, params.task_id);
      if (agentText !== undefined) {
        const status = deps.getIndex?.()?.get(params.task_id)?.status ?? "unknown";
        const running = status === "pending" || status === "running";
        // Length alone hides a same-length conversation rewrite. Hash the
        // snapshot so a changed child transcript is a new range.
        guardPoll(params.task_id, running, agentText.length, 0, agentText.length, fnv1a64(agentText));
        const body = (agentText || "(no output yet)") + (running ? `\n\n${END_TURN_HINT}` : "");
        return {
          content: [{ type: "text", text: body }],
          details: {
            task_id: params.task_id,
            status,
            exit_code: null,
            cursor: 0,
            next_cursor: 0,
            total_size: body.length,
          },
        };
      }
      const client = await requireClient(deps);
      const maxBytes = Math.min(params.max_bytes || DEFAULT_OUTPUT_BYTES, MAX_OUTPUT_BYTES);

      let cursor = params.cursor;
      if (cursor === undefined) {
        // Tail read: probe total size, then read the last max_bytes window.
        const probe = await client.output(params.task_id, 0, 1);
        cursor = Math.max(0, probe.total_size - maxBytes);
      }

      const res = await client.output(params.task_id, cursor, maxBytes);
      const running = res.status === "running";
      guardPoll(params.task_id, running, res.total_size, cursor, res.next_cursor);
      const details: TaskOutputDetails = {
        task_id: params.task_id,
        status: res.status,
        exit_code: res.exit_code,
        cursor,
        next_cursor: res.next_cursor,
        total_size: res.total_size,
      };
      const body = res.chunk || "(no output yet)";
      const footer =
        `\n\n[task ${params.task_id} status=${res.status}` +
        ` exit_code=${res.exit_code === null ? "null" : res.exit_code}` +
        ` cursor=${cursor} next_cursor=${res.next_cursor} total_size=${res.total_size}]` +
        (running ? `\n${END_TURN_HINT}` : "");
      return { content: [{ type: "text", text: body + footer }], details };
    },
  };
}

const taskStopParameters = Type.Object({
  task_id: Type.String({ description: PROMPTS["tools.task_stop.param.task_id"] }),
});

function endedOutcome(ended: NonNullable<StopResult["alreadyEnded"]>): string {
  if (ended.signal) return `${ended.status}, killed by ${ended.signal}`;
  if (ended.exitCode !== null) return `${ended.status}, exit code ${ended.exitCode}`;
  return ended.status;
}

export function createTaskStopTool(
  deps: TaskToolsDeps,
): ToolDefinition<typeof taskStopParameters, { task_id: string; stopped: boolean }> {
  return {
    name: "task_stop",
    label: "Task Stop",
    description: PROMPTS["tools.task_stop.description"],
    promptSnippet: PROMPTS["tools.task_stop.snippet"],
    parameters: taskStopParameters,
    async execute(_toolCallId, params, _signal, _onUpdate, _ctx: ExtensionContext) {
      const agent = deps.getRegistry?.()?.handle(params.task_id);
      if (agent || params.task_id.startsWith("ch_") || deps.getIndex?.()?.get(params.task_id)?.kind === "agent") {
        if (!agent) {
          throw new Error(`no live subagent ${params.task_id}`);
        }
        await agent.interrupt();
        return {
          content: [{ type: "text", text: `Subagent ${params.task_id} interrupted.` }],
          details: { task_id: params.task_id, stopped: true },
        };
      }
      const client = await requireClient(deps);
      const wasQueued = deps.getIndex?.()?.get(params.task_id)?.queued === true;
      const undoNote = deps.noteStopRequested?.(params.task_id);
      let result: StopResult | undefined;
      try {
        result = await client.stop(params.task_id, "tool");
      } catch (err) {
        undoNote?.();
        throw err;
      } finally {
        // Stopping a task that already ended emits no new exit event.
        await deps.syncWithManager?.();
      }
      const ended = result?.alreadyEnded;
      if (ended) {
        // Nothing was stopped, so its exit is not a stop the model asked for.
        undoNote?.();
        return {
          content: [{ type: "text", text: fill("tools.task_stop.result.already-ended", { taskId: params.task_id, outcome: endedOutcome(ended) }) }],
          details: { task_id: params.task_id, stopped: false },
        };
      }
      const text = wasQueued
        ? fill("tools.task_stop.result.cancelled-queued", { taskId: params.task_id })
        : fill("tools.task_stop.result.stopped", { taskId: params.task_id });
      return {
        content: [{ type: "text", text }],
        details: { task_id: params.task_id, stopped: true },
      };
    },
  };
}
