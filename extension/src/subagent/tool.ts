/**
 * subagent tool (design doc §4.6).
 *
 * - `tasks`: parallel worker pool (ordinal-preserved results, fail_fast stops
 *   only not-yet-started children);
 * - `chain`: sequential steps with {previous} / {outputs.<label>}
 *   interpolation (unknown labels rejected before anything starts);
 * - sync wait bounded by subagentBudgetMs (default 45000, config subagent
 *   section); on expiry the run continues in the background and completion is
 *   delivered via a <pi-famulus-wake kind="subagent-done"> through the NotifyCenter;
 * - management actions: list / get / status / interrupt / resume / steer.
 *
 * pi-free apart from type-only imports; the registry, runner and session
 * factory are injected.
 */
import { Type } from "typebox";
import type { AgentToolResult, ToolDefinition } from "@earendil-works/pi-coding-agent";
import { VALID_THINKING_LEVELS } from "../thinking-levels";
import { formatSubagentHandover, formatSubagentNotification, truncateTail } from "../format";
import { realClock, type Clock, type ClockTimer } from "../clock";

import type { NotifyCenter } from "../notify";
import { statusGlyph, toolComponent } from "../tui/tool-component";
import { truncateToWidth } from "../tui/pi-tui-load";
import { scrubTty } from "../tui/conversation-view";
import type { WorkIndex } from "../work-index";
import { fill, PROMPTS } from "../prompts.generated";
import { isSelfContained, runChain, runTasks, validateChainSteps } from "./pool";
import type { RunRecord, SubagentRegistry } from "./registry";
import { resolveTarget } from "./resolve";
import { buildPrompt, resumePrompt, type UnstartedChild } from "./unstarted";
import { ConversationGoneError, type AgentDefinition, type ChildHandle, type ChildResult, type ChildRunRequest } from "./types";


/** Overall result text cap (§4.6: truncateTail 512 lines / 48KB). */
const RESULT_MAX_LINES = 512;
const RESULT_MAX_BYTES = 48 * 1024;

const MAX_TIMEOUT_MS = 3_600_000;
const MIN_TIMEOUT_MS = 1_000;

// ---------------------------------------------------------------------------
// Schema (§4.6 field-name contract)
// ---------------------------------------------------------------------------

const taskItem = Type.Object({
  agent: Type.Optional(Type.String({ description: PROMPTS["tools.subagent.param.tasks.agent"] })),
  prompt: Type.String({ description: PROMPTS["tools.subagent.param.tasks.prompt"] }),
  name: Type.Optional(Type.String({ description: PROMPTS["tools.subagent.param.tasks.name"] })),
});

const chainItem = Type.Object({
  agent: Type.Optional(Type.String({ description: PROMPTS["tools.subagent.param.chain.agent"] })),
  prompt: Type.String({ description: PROMPTS["tools.subagent.param.chain.prompt"] }),
  label: Type.Optional(Type.String({ description: PROMPTS["tools.subagent.param.chain.label"] })),
});

const subagentParameters = Type.Object({
  tasks: Type.Optional(
    Type.Array(taskItem, { minItems: 1, description: PROMPTS["tools.subagent.param.tasks"] }),
  ),
  chain: Type.Optional(
    Type.Array(chainItem, { minItems: 1, description: PROMPTS["tools.subagent.param.chain"] }),
  ),
  async: Type.Optional(
    Type.Boolean({ description: PROMPTS["tools.subagent.param.async"] }),
  ),
  fail_fast: Type.Optional(
    Type.Boolean({ description: PROMPTS["tools.subagent.param.fail_fast"] }),
  ),
  model: Type.Optional(
    Type.String({
      description: fill("tools.subagent.param.model", { thinkingLevels: VALID_THINKING_LEVELS.join(", ") }),
    }),
  ),
  timeout_ms: Type.Optional(
    Type.Number({
      description: fill("tools.subagent.param.timeout_ms", { maxMs: MAX_TIMEOUT_MS }),
      maximum: MAX_TIMEOUT_MS,
    }),
  ),
  action: Type.Optional(
    Type.Union(
      [
        Type.Literal("list"),
        Type.Literal("get"),
        Type.Literal("status"),
        Type.Literal("interrupt"),
        Type.Literal("resume"),
        Type.Literal("steer"),
        Type.Literal("extend"),
        Type.Literal("models"),
      ],
      { description: PROMPTS["tools.subagent.param.action"] },
    ),
  ),
  run_id: Type.Optional(Type.String({ description: PROMPTS["tools.subagent.param.run_id"] })),
  child_id: Type.Optional(
    Type.String({ description: PROMPTS["tools.subagent.param.child_id"] }),
  ),
  message: Type.Optional(Type.String({ description: PROMPTS["tools.subagent.param.message"] })),
});

type SubagentParams = {
  tasks?: { agent?: string; prompt: string; name?: string }[];
  chain?: { agent?: string; prompt: string; label?: string }[];
  async?: boolean;
  fail_fast?: boolean;
  model?: string;
  timeout_ms?: number;
  action?: "list" | "get" | "status" | "interrupt" | "resume" | "steer" | "extend" | "models";
  run_id?: string;
  child_id?: string;
  message?: string;
};

// ---------------------------------------------------------------------------
// Deps
// ---------------------------------------------------------------------------

export interface SubagentToolDeps {
  getRegistry: () => SubagentRegistry | null;
  getNotifyCenter: () => Pick<NotifyCenter, "notify"> | null;
  /** Sync-wait budget in ms (config subagent.budgetMs / subagentBudgetMs). */
  budgetMs: () => number;
  /** Default per-child hard timeout in ms. */
  defaultTimeoutMs: number;
  /** Injectable task-ramp (tests). */
  rampStart?: number;
  rampDelayMs?: number;
  sleep?: (ms: number) => Promise<void>;
  clock?: Clock;
  /** Live background work; lets a backgrounded run's row redraw as children finish. */
  getIndex?: () => WorkIndex | null;
  /** Agent definition resolver (M5 wires the real loader; default: worker). */
  resolveAgent?: (name: string | undefined) => AgentDefinition;
  /** Selectable models for action:"models" (§4.6); absent → action errors. */
  /** Receives the watcher for turns started by agent_message send. */
  registerResumeWatch?: (watch: (childId: string) => void) => void;
  /** Rebuild a child this session no longer holds so resume can use child_id. */
  recoverChild?: (childId: string) => Promise<RunRecord | undefined>;
  /** Ids of this session's recorded children called `name`; none for a child id. */
  recordedChildrenNamed?: (name: string) => string[];
  /** Set for a child that never had a conversation; no side effects. */
  unstartedChild?: (childId: string) => Promise<UnstartedChild | undefined>;
  /** The disk record's view of a child this session no longer holds; no side effects. */
  readChildRecord?: (childId: string) => RunRecord | undefined;
  /** The same for a run id. */
  readRunRecord?: (runId: string) => RunRecord | undefined;
  /** Persist that a subagent-done wake still needs to reach the session file. */
  onTerminalWake?: (run: RunRecord) => void;
  /** Operator path when in-process inject retries are exhausted. */
  onWakeUndelivered?: (info: { runId: string; error: string; attempts: number }) => void;
  listModels?: () => {
    provider: string;
    id: string;
    name?: string;
    current: boolean;
    scoped: boolean;
  }[];
}

/** M3 stopgap resolver until M5 wires the real agent loader (§4.8). */
const BUILTIN_WORKER: AgentDefinition = {
  name: "worker",
  description: "General-purpose subagent with user-configured tools",
  systemPrompt: "",
  source: "builtin",
};

function defaultResolveAgent(name: string | undefined): AgentDefinition {
  if (name === undefined || name === BUILTIN_WORKER.name) return BUILTIN_WORKER;
  throw new Error(`unknown agent "${name}" (available: ${BUILTIN_WORKER.name})`);
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

function errorText(message: string): never {
  throw new Error(message);
}

function clampTimeout(timeoutMs: number | undefined, fallback: number): number {
  if (timeoutMs === undefined) return fallback;
  if (!Number.isFinite(timeoutMs)) return fallback;
  return Math.min(MAX_TIMEOUT_MS, Math.max(MIN_TIMEOUT_MS, Math.round(timeoutMs)));
}

function formatDurationMs(ms: number): string {
  if (ms < 1000) return `${Math.round(ms)}ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
  return `${Math.floor(ms / 60_000)}m${Math.round((ms % 60_000) / 1000)}s`;
}

function runDurationMs(record: RunRecord, now: number): number {
  const end = record.children.reduce((acc, c) => Math.max(acc, c.endedAt ?? 0), 0);
  return Math.max(0, (end || now) - record.createdAt);
}

/** Per-child sections plus a summary header, capped to 512 lines / 48KB. */
export function formatRunResults(record: RunRecord, now: number = realClock.now()): string {
  const completed = record.children.filter((c) => c.status === "completed").length;
  const header =
    `Run ${record.runId} [${record.kind}] ${record.status} — ` +
    `${completed}/${record.children.length} subagents completed in ${formatDurationMs(runDurationMs(record, now))}.`;
  const sections = record.children.map((child) => {
    const lines = [`## ${child.name} (${child.status})`];
    if (child.model) lines.push(`Model: ${child.model}`);
    if (child.result?.warning) lines.push(`Warning: ${child.result.warning}`);
    if (child.result?.error) lines.push(`Error: ${child.result.error}`);
    if (child.result) lines.push(child.result.text || "(no output)");
    else lines.push("(still running)");
    return lines.join("\n");
  });
  const full = [header, "", ...sections].join("\n\n");
  const t = truncateTail(full, RESULT_MAX_LINES, RESULT_MAX_BYTES);
  return t.truncated
    ? `… (truncated: showing last ${t.text.split("\n").length} of ${t.totalLines} lines)\n${t.text}`
    : full;
}

function toNotificationInfo(record: RunRecord, now: number) {
  return {
    runId: record.runId,
    status: record.status as "completed" | "partial" | "failed" | "interrupted",
    durationMs: runDurationMs(record, now),
    children: record.children.map((c) => ({
      childId: c.childId,
      name: c.name,
      status: c.status,
      text: c.result?.text ?? "",
      error: c.result?.error,
      ...(c.result?.endReason !== undefined ? { endReason: c.result.endReason } : {}),
      ...(c.result?.retryAfter !== undefined ? { retryAfter: c.result.retryAfter } : {}),
      ...(c.result?.warning !== undefined ? { warning: c.result.warning } : {}),
      ...(c.prompt !== undefined ? { prompt: c.prompt } : {}),
      turn: c.turn ?? 1,
    })),
  };
}

interface RaceOutcome<T> {
  done: boolean;
  value?: T;
}

/** Race a promise against the foreground budget and the tool abort signal. */
function raceBudget<T>(
  promise: Promise<T>,
  budgetMs: number,
  signal: AbortSignal | undefined,
  clock: Clock,
): Promise<RaceOutcome<T>> {
  return new Promise((resolve) => {
    let finished = false;
    let timer: ClockTimer;
    const cleanup = () => {
      clock.clearTimeout(timer);
      signal?.removeEventListener("abort", onAbort);
    };
    const settle = (outcome: RaceOutcome<T>) => {
      if (finished) return;
      finished = true;
      cleanup();
      resolve(outcome);
    };
    timer = clock.setTimeout(() => settle({ done: false }), budgetMs);
    clock.unref?.(timer);
    const onAbort = () => settle({ done: false });
    if (signal?.aborted) {
      settle({ done: false });
      return;
    }
    signal?.addEventListener("abort", onAbort, { once: true });
    promise.then(
      (value) => settle({ done: true, value }),
      () => settle({ done: false }),
    );
  });
}

// ---------------------------------------------------------------------------
// Tool factory
// ---------------------------------------------------------------------------

export function createSubagentTool(
  deps: SubagentToolDeps,
): ToolDefinition<typeof subagentParameters, unknown> {
  const resolveAgent = deps.resolveAgent ?? defaultResolveAgent;
  const clock = deps.clock ?? realClock;

  const requireRegistry = (): SubagentRegistry => {
    const registry = deps.getRegistry();
    if (!registry) {
      throw new Error("subagent system is not initialized (no active session)");
    }
    return registry;
  };

  /** Last terminal state a subagent-done was successfully injected for, per run. */
  const runDoneSent = new Map<string, string>();
  const wakeAttempts = new Map<string, number>();
  const wakeRetryTimers = new Map<string, ClockTimer>();
  const TERMINAL_WAKE_RETRY_LIMIT = 5;
  const TERMINAL_WAKE_RETRY_MS = 1000;
  const wakeAttemptKey = (runId: string, terminalKey: string): string => `${runId}::${terminalKey}`;
  const clearWakeRetry = (key: string): void => {
    const timer = wakeRetryTimers.get(key);
    if (timer !== undefined) clock.clearTimeout(timer);
    wakeRetryTimers.delete(key);
  };
  const notifyRunCompleted = (registry: SubagentRegistry, runId: string): void => {
    const record = registry.get(runId);
    if (!record) {
      runDoneSent.delete(runId);
      return;
    }
    // A resumed child can outlive the run's first-launch completion. The
    // run is not done while it runs; its own settle sends this wake.
    if (record.children.some((c) => c.status === "pending" || c.status === "running")) return;
    // Several observers (first-launch completion, each resumed turn's settle)
    // can see the same all-terminal state. One subagent-done per terminal
    // state, identified by every child's turn number.
    const terminalKey = record.children.map((c) => `${c.childId}:${c.turn ?? 1}`).join("|");
    if (runDoneSent.get(runId) === terminalKey) return;
    const attemptKey = wakeAttemptKey(runId, terminalKey);
    try {
      deps.onTerminalWake?.(record);
    } catch {
      // Persist is best-effort; inject still has to be attempted.
    }
    try {
      deps.getNotifyCenter()?.notify(formatSubagentNotification(toNotificationInfo(record, clock.now())));
      runDoneSent.set(runId, terminalKey);
      registry.markDelivered(runId);
      clearWakeRetry(attemptKey);
      wakeAttempts.delete(attemptKey);
    } catch (err) {
      const attempts = (wakeAttempts.get(attemptKey) ?? 0) + 1;
      wakeAttempts.set(attemptKey, attempts);
      if (attempts >= TERMINAL_WAKE_RETRY_LIMIT) {
        clearWakeRetry(attemptKey);
        const error = err instanceof Error ? err.message : String(err);
        deps.onWakeUndelivered?.({ runId, error, attempts });
        return;
      }
      if (!wakeRetryTimers.has(attemptKey)) {
        wakeRetryTimers.set(
          attemptKey,
          clock.setTimeout(() => {
            wakeRetryTimers.delete(attemptKey);
            if (!deps.getRegistry()) return;
            notifyRunCompleted(registry, runId);
          }, TERMINAL_WAKE_RETRY_MS),
        );
      }
    }
  };

  /**
   * A child settled while siblings are still in flight. Returns true when a
   * handover was sent. The run-complete notification covers the last child.
   */
  const notifyChildHandover = (
    registry: SubagentRegistry,
    runId: string,
    childId: string,
    handedOver: Set<string>,
  ): boolean => {
    if (handedOver.has(childId)) return false;
    const record = registry.get(runId);
    if (!record) return false;
    const child = record.children.find((c) => c.childId === childId);
    if (!child || child.status === "pending" || child.status === "running") return false;
    const stillRunning = record.children
      .filter((c) => c.status === "pending" || c.status === "running")
      .map((c) => ({ id: c.childId, title: c.name }));
    if (stillRunning.length === 0) return false;
    handedOver.add(childId);
    deps.getNotifyCenter()?.notify(
      formatSubagentHandover({
        runId,
        childId: child.childId,
        name: child.name,
        status: child.status,
        prompt: child.prompt ?? "",
        text: child.result?.text ?? "",
        ...(child.result?.error !== undefined ? { error: child.result.error } : {}),
        ...(child.result?.warning !== undefined ? { warning: child.result.warning } : {}),
        stillRunning,
      }),
    );
    return true;
  };

  const armResumeWake = (childId: string): void => {
    const registry = deps.getRegistry();
    if (!registry) return;
    const record = registry.list().find((run) => run.children.some((c) => c.childId === childId));
    if (!record) return;
    const handedOver = new Set<string>();
    const onResumeSettled = (): void => {
      if (!notifyChildHandover(registry, record.runId, childId, handedOver)) {
        notifyRunCompleted(registry, record.runId);
      }
    };
    void registry.getResult(childId)?.then(onResumeSettled, onResumeSettled);
  };
  deps.registerResumeWatch?.(armResumeWake);

  const startRun = async (
    params: SubagentParams,
    signal: AbortSignal | undefined,
  ): Promise<AgentToolResult<unknown>> => {
    const registry = requireRegistry();
    const kind = params.tasks !== undefined ? ("tasks" as const) : ("chain" as const);
    const items = (params.tasks ?? params.chain)!;

    if (kind === "chain") validateChainSteps(items);

    const timeoutMs = clampTimeout(params.timeout_ms, deps.defaultTimeoutMs);
    const failFast = params.fail_fast === true;

    const resolved = items.map((item, i) => {
      const agent = resolveAgent(item.agent);
      const label = "name" in item ? item.name : undefined;
      const chainLabel = "label" in item ? item.label : undefined;
      const name = label ?? chainLabel ?? `${agent.name}-${i + 1}`;
      return { agent, name, prompt: item.prompt };
    });

    const run = registry.createRun(kind);
    const childIds = resolved.map((r) =>
      registry.addChild(run.runId, {
        name: r.name,
        agent: r.agent.name,
        // A chain step that quotes earlier results has no task until it starts.
        ...(kind === "tasks" || isSelfContained(r.prompt) ? { task: r.prompt } : {}),
      }),
    );

    const makeRequest = (ordinal: number, prompt: string): ChildRunRequest => ({
      childId: childIds[ordinal],
      runId: run.runId,
      name: resolved[ordinal].name,
      prompt: buildPrompt(resolved[ordinal].agent, prompt),
      taskPrompt: prompt,
      agent: resolved[ordinal].agent,
      model: params.model,
      timeoutMs,
      depth: 1,
    });

    const handedOver = new Set<string>();
    let backgrounded = false;
    const armBackground = (): void => {
      backgrounded = true;
      for (const childId of childIds) {
        notifyChildHandover(registry, run.runId, childId, handedOver);
      }
    };
    const watchChild = (ordinal: number, started: Promise<ChildHandle>): Promise<ChildResult> =>
      started.then((handle) => {
        void handle.result.then(() => {
          if (!backgrounded) return;
          notifyChildHandover(registry, run.runId, childIds[ordinal], handedOver);
        });
        return handle.result;
      });

    const completion: Promise<ChildResult[]> =
      kind === "tasks"
        ? runTasks(items, {
            failFast,
            rampStart: deps.rampStart,
            rampDelayMs: deps.rampDelayMs,
            sleep: deps.sleep,
            startChild: (_task, ordinal, ctx) =>
              watchChild(
                ordinal,
                registry.startChild(makeRequest(ordinal, resolved[ordinal].prompt), {
                  shouldStart: () => !ctx.cancelled(),
                }),
              ),
          })
        : runChain(items, {
            startChild: (_step, ordinal, interpolated) =>
              watchChild(ordinal, registry.startChild(makeRequest(ordinal, interpolated))),
          });

    const tracked = completion.then((results) => {
      registry.finalizeRun(
        run.runId,
        kind === "tasks" ? "cancelled (fail_fast)" : "skipped (chain aborted)",
      );
      return results;
    });

    // Completion notification: only when the result was not delivered
    // synchronously (backgrounded or async runs, and aborted waits).
    let deliveredSync = false;
    let settleSync: () => void = () => {};
    const syncSettled = new Promise<void>((resolve) => {
      settleSync = resolve;
    });
    const notifyWhenAsync = async (): Promise<void> => {
      await syncSettled;
      if (!deliveredSync) notifyRunCompleted(registry, run.runId);
    };
    void tracked.then(notifyWhenAsync, notifyWhenAsync);

    const backgroundedText = (reason: string): AgentToolResult<unknown> => ({
      content: [
        {
          type: "text",
          text: fill("tools.subagent.result.backgrounded", { count: items.length, runId: run.runId, reason }),
        },
      ],
      details: { run_id: run.runId, status: "backgrounded" },
    });

    if (params.async === true) {
      armBackground();
      settleSync();
      return backgroundedText("The run is executing in the background.");
    }

    const budgetMs = deps.budgetMs();
    const outcome = await raceBudget(tracked, budgetMs, signal, clock);
    if (outcome.done) {
      deliveredSync = true;
      settleSync();
      const record = registry.get(run.runId);
      registry.markDelivered(run.runId);
      const text = record
        ? formatRunResults(record)
        : `Run ${run.runId} finished but its record is gone.`;
      return {
        content: [{ type: "text", text }],
        details: { run_id: run.runId, status: record?.status ?? "completed", results: outcome.value },
      };
    }
    armBackground();
    settleSync();
    return backgroundedText(
      `The foreground budget (${Math.round(budgetMs / 1000)}s) elapsed and the run continues in the background.`,
    );
  };

  // -------------------------------------------------------------------------
  // Management actions
  // ---------------------------------------------------------------------------

  const requireRun = (registry: SubagentRegistry, runId: string | undefined): RunRecord => {
    if (!runId) throw new Error(`run_id is required for this action`);
    const record = registry.get(runId);
    if (!record) {
      const known = registry
        .list()
        .map((r) => r.runId)
        .join(", ");
      throw new Error(`unknown run_id "${runId}" (known runs: ${known || "none"})`);
    }
    return record;
  };

  const runAction = async (params: SubagentParams): Promise<AgentToolResult<unknown>> => {
    const action = params.action!;

    // "models" needs neither a registry nor a run: list selectable models.
    if (action === "models") {
      if (!deps.listModels) {
        return errorText('action "models" is not available in this session');
      }
      const models = deps.listModels();
      if (models.length === 0) {
        return { content: [{ type: "text", text: "No models available." }], details: { models: [] } };
      }
      const scoped = models.some((m) => m.scoped);
      const lines = models.map((m) => {
        const marks = [m.current ? "current" : "", m.scoped ? "scoped" : ""]
          .filter(Boolean)
          .join(", ");
        return `${m.provider}/${m.id}${m.name ? ` — ${m.name}` : ""}${marks ? ` (${marks})` : ""}`;
      });
      const header = scoped
        ? `${models.length} selectable model(s) (whitelist via enabledModels/--models is active):`
        : `${models.length} selectable model(s):`;
      return {
        content: [{ type: "text", text: `${header}\n${lines.join("\n")}` }],
        details: { models },
      };
    }

    const registry = requireRegistry();

    if (action === "list") {
      const runs = registry.list();
      if (runs.length === 0) {
        return { content: [{ type: "text", text: "No subagent runs in this session." }], details: { runs: [] } };
      }
      const now = clock.now();
      const lines = runs.flatMap((run) => {
        const counts = new Map<string, number>();
        for (const c of run.children) counts.set(c.status, (counts.get(c.status) ?? 0) + 1);
        const summary = [...counts.entries()].map(([s, n]) => `${n} ${s}`).join(", ");
        const ago = formatDurationMs(now - run.createdAt);
        const head = `${run.runId} [${run.kind}] ${run.status} — ${run.children.length} children (${summary}), created ${ago} ago`;
        const kids = run.children.map((c) => {
          const idle = c.status === "completed" || c.status === "failed" || c.status === "interrupted";
          const label = !idle ? c.status : c.resumable === false ? `${c.status} (not resumable)` : "idle (resumable by name or child_id)";
          return `  ${c.name} (${c.childId}): ${label}`;
        });
        return [head, ...kids];
      });
      return {
        content: [{ type: "text", text: `${runs.length} run(s):\n${lines.join("\n")}` }],
        details: { runs },
      };
    }

    const sources = {
      held: () => registry.list(),
      recordedChildrenNamed: deps.recordedChildrenNamed,
      readChildRecord: deps.readChildRecord,
      readRunRecord: deps.readRunRecord,
    };
    const ids = { runId: params.run_id, childId: params.child_id };
    const found = resolveTarget(sources, ids);
    if (!found) {
      requireRun(registry, params.run_id);
      throw new Error("run_id is required for this action");
    }
    let record = found.run;
    const named = found.childId;

    /** `message` as `childId` must receive it; see resumePrompt. */
    const outgoing = (childId: string, message: string): Promise<string> => {
      const child = record.children.find((c) => c.childId === childId)!;
      return resumePrompt(
        { heldTask: (id) => registry.taskOf(id), unstartedChild: deps.unstartedChild, resolveAgent },
        child,
        message,
      );
    };
    // Composed before recovery: attaching may create the child's session file,
    // and a child whose task is lost must not be started at all.
    let prompt: string | undefined;

    // Only an action that needs a live child may start one, and only that one.
    if (action === "resume" || action === "steer") {
      const target = record.children.find((c) => c.childId === (named ?? soleTarget(action, record)));
      const queued = target?.status === "pending" && registry.get(record.runId)?.children.some((c) => c.childId === target.childId);
      const restart = target !== undefined && !queued && !registry.live(target.childId);
      if (restart && target.conversationGone) throw new ConversationGoneError(target.childId);
      const ended = target !== undefined && target.status !== "running" && target.status !== "pending";
      if (params.message && (restart || ended)) prompt = await outgoing(target!.childId, params.message);
      if (restart) {
        await deps.recoverChild?.(target.childId);
        record = resolveTarget(sources, { runId: record.runId })?.run ?? record;
      }
    }

    if (action === "get") {
      return {
        content: [{ type: "text", text: formatRunResults(record, clock.now()) }],
        details: { run_id: record.runId, status: record.status },
      };
    }

    if (action === "status") {
      const now = clock.now();
      const lines = record.children.map((child) => {
        const elapsed = formatDurationMs((child.endedAt ?? now) - child.startedAt);
        const idle = child.status === "completed" || child.status === "failed" || child.status === "interrupted";
        const shown = !idle
          ? child.status
          : child.resumable === false
            ? `${child.status}, not resumable`
            : `${child.status}, idle (resumable by name or child_id)`;
        let line = `${child.name} (${child.childId}): ${shown}, ${elapsed} elapsed`;
        if (child.model) line += `, model ${child.model}`;
        if (child.status === "running" || child.status === "pending") {
          const last = registry.handle(child.childId)?.lastEventAt() ?? child.startedAt;
          line += `, last event ${formatDurationMs(now - last)} ago`;
        }
        if (child.result?.error) line += `, error: ${child.result.error}`;
        return line;
      });
      const header = `Run ${record.runId} [${record.kind}] ${record.status}:`;
      return {
        content: [{ type: "text", text: [header, ...lines].join("\n") }],
        details: { run_id: record.runId, status: record.status },
      };
    }

    if (action === "interrupt") {
      const chosen = record.children.filter((c) => !named || c.childId === named);
      // A child only the records hold has no session here to interrupt.
      const held = new Set(registry.get(record.runId)?.children.map((c) => c.childId));
      const targets = chosen.filter((c) => held.has(c.childId) && (c.status === "running" || c.status === "pending"));
      const idle = chosen.filter((c) => held.has(c.childId) && c.status !== "running" && c.status !== "pending");
      for (const child of targets) {
        await registry.handle(child.childId)?.interrupt();
      }
      for (const child of idle) {
        await registry.handle(child.childId)?.interrupt();
      }
      const interrupted = [...targets, ...idle].map((c) => c.childId);
      const scope = params.child_id ? `subagent ${params.child_id}` : `${interrupted.length} subagent(s)`;
      const text = named && interrupted.length === 0
        ? `Subagent ${params.child_id} in run ${record.runId} has no live session; nothing to interrupt.`
        : `Interrupted ${scope} in run ${record.runId}.`;
      return {
        content: [{ type: "text", text }],
        details: { run_id: record.runId, interrupted },
      };
    }

    if (action === "steer") {
      if (!params.message) throw new Error("message is required for steer");
      const childId = named ?? soleTarget(action, record);
      const target = record.children.find((c) => c.childId === childId);
      if (target && target.status !== "running" && target.status !== "pending") {
        const { queuedBehind } = await registry.resumeChild(target.childId, prompt ?? params.message);
        armResumeWake(target.childId);
        return {
          content: [{
            type: "text",
            text: fill("tools.subagent.result.resumed", {
              name: target.name,
              childId: target.childId,
              runId: record.runId,
              queued: queuedText(queuedBehind),
            }),
          }],
          details: { run_id: record.runId, child_id: target.childId, queued_behind: queuedBehind },
        };
      }
      const handle = resolveSingleActiveChild(registry, record, childId, "steer");
      await handle.steer(params.message);
      return {
        content: [{ type: "text", text: `Steered subagent in run ${record.runId}: delivered "${params.message}".` }],
        details: { run_id: record.runId },
      };
    }

    if (action === "extend") {
      const handle = resolveSingleActiveChild(registry, record, named, "extend");
      const child = record.children.find((c) => c.childId === handle.childId);
      const ms = params.timeout_ms === undefined ? undefined : clampTimeout(params.timeout_ms, deps.defaultTimeoutMs);
      const { deadlineAt, hardDeadlineAt } = handle.extend(ms);
      const now = clock.now();
      const hard =
        hardDeadlineAt === null
          ? ""
          : ` ${fill("tools.subagent.result.extended.hard-ceiling", { remaining: formatDurationMs(Math.max(0, hardDeadlineAt - now)) })}`;
      return {
        content: [
          {
            type: "text",
            text:
              fill("tools.subagent.result.extended", {
                name: child?.name ?? handle.childId,
                childId: handle.childId,
                runId: record.runId,
                next: formatDurationMs(deadlineAt - now),
              }) + hard,
          },
        ],
        details: { run_id: record.runId, child_id: handle.childId, deadline_at: deadlineAt, hard_deadline_at: hardDeadlineAt },
      };
    }

    // resume
    if (!params.message) throw new Error("message is required for resume");
    const child = resolveSingleTerminalChild(record, named);
    // A resume is a new turn with its own soft budget: timeout_ms when given,
    // else the child's spawn budget (the runner's default). Returns once the
    // request is accepted; it never waits for an admission slot.
    const { queuedBehind } = await registry.resumeChild(
      child.childId,
      prompt ?? params.message,
      params.timeout_ms === undefined ? {} : { timeoutMs: clampTimeout(params.timeout_ms, deps.defaultTimeoutMs) },
    );
    // Resume is asynchronous. If siblings are still running, hand this child
    // back as soon as it finishes; otherwise the run-complete wake covers it.
    armResumeWake(child.childId);
    return {
      content: [
        {
          type: "text",
          text: fill("tools.subagent.result.resumed", {
            name: child.name,
            childId: child.childId,
            runId: record.runId,
            queued: queuedText(queuedBehind),
          }),
        },
      ],
      details: { run_id: record.runId, child_id: child.childId, queued_behind: queuedBehind },
    };
  };

  return {
    name: "subagent",
    label: "Subagent",
    description: PROMPTS["tools.subagent.description"],
    promptSnippet: PROMPTS["tools.subagent.snippet"],
    promptGuidelines: [...PROMPTS["tools.subagent.rules"]],
    parameters: subagentParameters,
    renderCall(args, theme, context) {
      const summary: string[] = [];
      if (typeof args?.action === "string" && /^[a-z]+$/.test(args.action)) summary.push(args.action);
      if (Array.isArray(args?.tasks)) summary.push(`${args.tasks.length} ${args.tasks.length === 1 ? "task" : "tasks"}`);
      if (Array.isArray(args?.chain)) summary.push(`chain · ${args.chain.length} ${args.chain.length === 1 ? "step" : "steps"}`);

      const state = context.state as { callHeader?: { piExpanded: boolean; expanded: boolean } };
      // When Pi changes its expansion state (e.g. Ctrl+O), drop the local override.
      if (state.callHeader?.piExpanded !== context.expanded) {
        state.callHeader = { piExpanded: context.expanded, expanded: context.expanded };
      }
      const callHeader = state.callHeader;
      const expanded = callHeader.expanded;
      const title = `${theme.fg("muted", expanded ? "▾" : "▸")} ${theme.fg("toolTitle", theme.bold("subagent"))}`;
      const header = [title, ...summary.map((part) => theme.fg("muted", part))].join(" · ");
      const body = expanded ? toolComponent(
        // JSON quotes C0 controls; escape DEL and C1 controls too before sending to the terminal.
        JSON.stringify(args ?? {}, null, 2).replace(/[\u007f-\u009f]/g, (ch) => `\\u${ch.charCodeAt(0).toString(16).padStart(4, "0")}`)
          .split("\n").map((line) => theme.fg("muted", line)),
      ) : undefined;
      return {
        render(width) {
          return [truncateToWidth(header, width), ...(body?.render(width) ?? [])];
        },
        invalidate() {},
        handleMouse(event) {
          if (event.type !== "click" || event.button !== "left") return undefined;
          // Pi's default click is gated on having a result. Consume the click
          // here so it toggles only the arguments, even while the call is running.
          callHeader.expanded = !expanded;
          context.invalidate();
          return { handled: true };
        },
      };
    },
    renderResult(result, { expanded }, theme, context) {
      const details = result.details as { run_id?: string; status?: string } | undefined;
      const record = details?.run_id ? deps.getRegistry()?.get(details.run_id) : undefined;
      if (details?.status === "backgrounded" && record) {
        // UI row only: one line per child with live status. The model-facing
        // instructions stay in result.content.
        const index = deps.getIndex?.() ?? null;
        const state = context.state as { unsubscribe?: () => void };
        const active = record.children.some((c) => c.status === "pending" || c.status === "running");
        if (index && !state.unsubscribe && active) {
          state.unsubscribe = index.onChange(() => {
            const now = deps.getRegistry()?.get(record.runId);
            if (!now || now.children.every((c) => c.status !== "pending" && c.status !== "running")) {
              state.unsubscribe?.();
              state.unsubscribe = () => {};
            }
            context.invalidate();
          });
        }
        const now = clock.now();
        const lines = [theme.fg("muted", `run ${record.runId} · ${record.status} · /tasks`)];
        for (const c of record.children) {
          const g = statusGlyph(c.status);
          const age = formatDurationMs((c.endedAt ?? now) - c.startedAt);
          const err = c.result?.error ? ` · ${c.result.error}` : "";
          lines.push(`  ${theme.fg(g.color as never, g.glyph)} ${c.name} ${theme.fg("dim", `${c.status} ${age}${err}`)}`);
        }
        return toolComponent(lines) as never;
      }
      const text = result.content
        .filter((c): c is { type: "text"; text: string } => c.type === "text")
        .map((c) => c.text)
        .join("\n");
      const all = scrubTty(text).split("\n");
      const shown = expanded ? all : all.slice(0, 10);
      const out = shown.map((l) => theme.fg("toolOutput", l));
      if (shown.length < all.length) out.push(theme.fg("muted", `... (${all.length - shown.length} more lines, ctrl+o to expand)`));
      return toolComponent(out) as never;
    },
    async execute(_toolCallId, rawParams, signal, _onUpdate, _ctx) {
      const params = rawParams as SubagentParams;
      const hasTasks = params.tasks !== undefined;
      const hasChain = params.chain !== undefined;
      const hasAction = params.action !== undefined;
      if (hasAction && (hasTasks || hasChain)) {
        return errorText("action is mutually exclusive with tasks/chain");
      }
      if (hasTasks && hasChain) {
        return errorText("tasks and chain are mutually exclusive");
      }
      if (!hasAction && !hasTasks && !hasChain) {
        return errorText("one of tasks, chain, or action is required");
      }
      if (hasAction) return runAction(params);
      return startRun(params, signal);
    },
  };
}

/** Resume result clause for a turn waiting for an admission slot ("" when it started at once). */
function queuedText(queuedBehind: number | null): string {
  if (queuedBehind === null) return "";
  const ahead = queuedBehind === 0 ? "" : ` and ${queuedBehind} subagent(s) are waiting ahead of it`;
  return `Every subagent slot is busy${ahead}, so it is queued and starts when a slot frees. `;
}

/** The child a `resume` or `steer` that names none means, over the whole run. */
function soleTarget(action: "resume" | "steer", record: RunRecord): string | undefined {
  if (record.children.length === 1) return record.children[0].childId;
  if (action === "resume") return undefined;
  const running = record.children.filter((c) => c.status === "running");
  return running.length === 1 ? running[0].childId : undefined;
}

function resolveSingleActiveChild(
  registry: SubagentRegistry,
  record: RunRecord,
  childId: string | undefined,
  what: string,
) {
  const listed = () => record.children.map((c) => `${c.name} (${c.childId}): ${c.status}`).join(", ") || "none";
  if (childId) {
    const handle = registry.handle(childId);
    if (!handle) throw new Error(`cannot ${what}: subagent ${childId} has no live session (${listed()})`);
    return handle;
  }
  const active = record.children.filter((c) => c.status === "running");
  if (active.length === 1) {
    const handle = registry.handle(active[0].childId);
    if (handle) return handle;
  }
  throw new Error(
    `cannot ${what}: run ${record.runId} has ${active.length} running subagents; specify child_id (${listed()})`,
  );
}

/** `childId` is one the resolver found in `record`. */
function resolveSingleTerminalChild(record: RunRecord, childId: string | undefined) {
  const matches = (c: RunRecord["children"][number]) =>
    c.status === "completed" || c.status === "failed" || c.status === "interrupted";
  if (childId) {
    const child = record.children.find((c) => c.childId === childId)!;
    if (child.status === "pending") {
      // Queued for an admission slot (a launch or an earlier resume): steer
      // would fail too, and a second resume adds nothing.
      throw new Error(fill("tools.subagent.error.resume-queued", { name: child.name, childId: child.childId }));
    }
    if (!matches(child)) {
      throw new Error(`subagent ${child.name} (${child.childId}) is still ${child.status}; use steer instead`);
    }
    return child;
  }
  const terminal = record.children.filter(matches);
  if (terminal.length === 1 && record.children.length === 1) return terminal[0];
  throw new Error(
    `resume requires child_id (children: ${record.children.map((c) => `${c.name} (${c.childId}): ${c.status}`).join(", ") || "none"})`,
  );
}
