/**
 * RunRegistry (design doc Appendix B) plus the M3 runtime limits (§4.6):
 *
 * - run/child id generation ("run_xxxxxxxx" / "ch_xxxxxxxx", crypto random);
 * - child status transitions with onTransition callbacks (fleet widget,
 *   notifications);
 * - per-generation admission (no session concurrency cap; excess children
 *   queue instead of being rejected);
 * - session spawn budget (default 32 child sessions per hour);
 * - lineage: v1 = same runId.
 *
 * Wiring contract: the runner must be constructed with
 * `acquire: (req, ticket) => registry.admitChild(req.childId, ticket)` so every
 * generation (initial start and resume) passes through admission. Forward the
 * ticket: without it admitChild falls back to the handle's current status and
 * a stale queued request can admit a newer resume. startChild() wires the
 * first generation's result; admitChild() wires subsequent generations.
 *
 * Zero pi dependency.
 */
import { randomBytes } from "node:crypto";
import { realClock, type Clock } from "../clock.ts";
import type {
  ChildHandle,
  ChildResult,
  ChildRunRequest,
  ChildRunner,
  ChildStatus,
  ChildTokenUsage,
  ChildWallUsage,
  ComposedPrompt,
  DisposableChildHandle,
} from "./types.ts";

async function awaitDisposals(disposals: Array<void | Promise<void>>): Promise<void> {
  const results = await Promise.allSettled(disposals);
  const errors = results.flatMap((result) => result.status === "rejected" ? [result.reason] : []);
  if (errors.length > 0) throw new AggregateError(errors, "Child session cleanup failed");
}

// ---------------------------------------------------------------------------
// Appendix B public record shape
// ---------------------------------------------------------------------------

export interface RunRecord {
  runId: string;
  kind: "tasks" | "chain";
  children: {
    childId: string;
    name: string;
    agent: string;
    workKind?: string;
    queueMs?: number;
    model?: string;
    status: ChildStatus;
    /** User-authored prompt (after chain interpolation), without injected preamble. */
    prompt?: string;
    /** Agent-authored instructions prepended to the task prompt. */
    preamble?: string;
    result?: ChildResult;
    startedAt: number;
    endedAt?: number;
    /** User turns so far: 1 for the launch, +1 per accepted resume. */
    turn?: number;
    /** Known only from its disk record, which must not be rewritten from here. */
    fromRecord?: boolean;
    tokenUsage?: ChildTokenUsage;
    wallUsage?: ChildWallUsage;
  }[];
  status: "running" | "completed" | "partial" | "failed" | "interrupted";
  createdAt: number;
}

export interface RunRegistry {
  createRun(kind: RunRecord["kind"]): RunRecord;
  get(runId: string): RunRecord | undefined;
  list(): RunRecord[];
  handle(childId: string): ChildHandle | undefined; // active and finished (not disposed)
  findChild(runId: string, childIdOrName: string): ChildHandle | undefined;
  lineage(runIdA: string, runIdB: string): boolean; // v1: same runId
  onTransition(cb: (run: RunRecord) => void): void; // fleet widget / notifications
  disposeRun(runId: string): Promise<void>;
}

// ---------------------------------------------------------------------------
// Registry implementation
// ---------------------------------------------------------------------------

export interface SubagentRegistryOptions {
  /** Shared time source. */
  clock?: Clock;
  /** Complete, delivered runs kept in memory; the oldest beyond it leave. */
  maxDeliveredRuns?: number;
  /** A child left memory with its run. */
  onEvict?: (childId: string) => void;
}

const MAX_DELIVERED_RUNS = 64;

/** What a disk record says about a child this process did not run. */
export interface PriorChild {
  turn?: number;
  model?: string;
  /** Terminal records only. */
  status?: ChildStatus;
  endedAt?: number;
  result?: ChildResult;
  tokenUsage?: ChildTokenUsage;
}

export interface StartChildOptions {
  /**
   * Re-checked after admission, just before the session is spawned. Returning
   * false cancels the child as interrupted (used for fail_fast while queued).
   * Cleared once the child reaches a terminal state.
   */
  shouldStart?: () => boolean;
}

export interface ActiveChildInfo {
  childId: string;
  runId: string;
  name: string;
  agent: string;
  workKind?: string;
  queueMs?: number;
  model?: string;
  status: ChildStatus;
  startedAt: number;
  lastEventAt: number;
}

interface InternalChild {
  childId: string;
  runId: string;
  name: string;
  agent: string;
  workKind?: string;
  /** Best-effort model id for fleet / ls (set when startChild runs). */
  model?: string;
  status: ChildStatus;
  prompt?: string;
  /** The whole task, when this process launched the child. */
  task?: string;
  preamble?: string;
  result?: ChildResult;
  startedAt: number;
  endedAt?: number;
  turn: number;
  handle?: ChildHandle;
  starting?: Promise<ChildHandle>;
  shouldStart?: () => boolean;
  /** Initial admission wait while runner.start() has not returned its handle. */
  queueStartedAt?: number;
  queueMs: number;
  /** Taken from a disk record, which stays the truth until there is a handle. */
  fromRecord?: boolean;
  priorUsage?: ChildTokenUsage;
}

interface InternalRun {
  runId: string;
  kind: "tasks" | "chain";
  status: RunRecord["status"];
  createdAt: number;
  children: InternalChild[];
}

/** Error thrown by admission when a queued child is cancelled (fail_fast). */
export class ChildCancelledError extends Error {
  constructor(message = "cancelled (fail_fast)") {
    super(message);
    this.name = "ChildCancelledError";
  }
}

/** Synthetic handle for children that never got a session (e.g. spawn budget). */
class FailedChildHandle implements ChildHandle {
  readonly childId: string;
  private readonly failure: ChildResult;
  private readonly at: number;
  constructor(
    childId: string,
    failure: ChildResult,
    at: number,
  ) {
    this.childId = childId;
    this.failure = failure;
    this.at = at;
  }

  get result(): Promise<ChildResult> {
    return Promise.resolve(this.failure);
  }

  private dead(): Error {
    return new Error(`subagent ${this.childId} never started: ${this.failure.error ?? "failed"}`);
  }

  steer(): Promise<void> {
    return Promise.reject(this.dead());
  }

  followUp(): Promise<void> {
    return Promise.reject(this.dead());
  }

  resume(): Promise<void> {
    return Promise.reject(this.dead());
  }

  extend(): never {
    throw this.dead();
  }

  interrupt(): Promise<void> {
    return Promise.resolve();
  }

  status(): ChildStatus {
    return "failed";
  }

  lastEventAt(): number {
    return this.at;
  }

  resolvedModel(): string | undefined {
    return undefined;
  }

  conversation() {
    return [];
  }

  tokenUsage() {
    return { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 };
  }

  wallUsage(): ChildWallUsage {
    return { llmMs: 0, toolMs: 0, queueMs: 0, otherMs: 0, approximate: false };
  }
}

export class SubagentRegistry implements RunRegistry {
  private readonly clock: Clock;

  private runner: ChildRunner | null = null;
  private readonly runs = new Map<string, InternalRun>();
  private readonly children = new Map<string, InternalChild>();
  private readonly transitionCbs = new Set<(run: RunRecord) => void>();
  /** Complete runs whose result the parent has, oldest delivery first. */
  private readonly delivered = new Set<string>();
  private readonly maxDeliveredRuns: number;
  private readonly onEvict?: (childId: string) => void;

  constructor(opts: SubagentRegistryOptions = {}) {
    this.clock = opts.clock ?? realClock;
    this.maxDeliveredRuns = opts.maxDeliveredRuns ?? MAX_DELIVERED_RUNS;
    this.onEvict = opts.onEvict;
  }

  private now(): number {
    return this.clock.now();
  }

  /** Late-bound to break the registry <-> runner construction cycle. */
  setRunner(runner: ChildRunner): void {
    this.runner = runner;
  }

  // -------------------------------------------------------------------------
  // RunRegistry interface
  // -------------------------------------------------------------------------

  createRun(kind: RunRecord["kind"]): RunRecord {
    const run: InternalRun = {
      runId: this.newId("run_"),
      kind,
      status: "running",
      createdAt: this.now(),
      children: [],
    };
    this.runs.set(run.runId, run);
    this.emit(run);
    return snapshot(run, this.now());
  }

  get(runId: string): RunRecord | undefined {
    const run = this.runs.get(runId);
    return run ? snapshot(run, this.now()) : undefined;
  }

  list(): RunRecord[] {
    const now = this.now();
    return [...this.runs.values()].map((run) => snapshot(run, now));
  }

  handle(childId: string): ChildHandle | undefined {
    return this.children.get(childId)?.handle;
  }

  findChild(runId: string, childIdOrName: string): ChildHandle | undefined {
    const run = this.runs.get(runId);
    if (!run) return undefined;
    const child =
      run.children.find((c) => c.childId === childIdOrName) ??
      run.children.find((c) => c.name === childIdOrName);
    return child?.handle;
  }

  lineage(runIdA: string, runIdB: string): boolean {
    return runIdA === runIdB;
  }

  onTransition(cb: (run: RunRecord) => void): void {
    this.transitionCbs.add(cb);
  }

  async disposeRun(runId: string): Promise<void> {
    const run = this.runs.get(runId);
    if (!run) return;
    const now = this.now();
    // Settle while children are still in the map. interrupt() calls settleChild,
    // which no-ops once the child has been deleted — that used to emit a final
    // "running" record (ghost agents in ls).
    for (const child of run.children) {
      if (child.status === "pending" || child.status === "running") {
        if (child.status === "pending" && child.queueStartedAt !== undefined) {
          child.queueMs = Math.max(0, now - child.queueStartedAt);
          child.queueStartedAt = undefined;
        }
        child.status = "interrupted";
        child.endedAt = now;
        child.result = {
          status: "interrupted",
          text: child.result?.text ?? "",
          error: "disposed",
          durationMs: Math.max(0, now - child.startedAt),
        };
      }
    }
    this.recomputeRunStatus(run);
    this.emit(run);
    this.runs.delete(runId);
    this.delivered.delete(runId);
    const disposals: Array<void | Promise<void>> = [];
    for (const child of run.children) {
      this.children.delete(child.childId);
      const handle = child.handle as DisposableChildHandle | undefined;
      if (!handle) {
        // Custom runners may not expose a handle until startup completes.
        if (child.starting) disposals.push(child.starting.then(async (lateHandle) => {
          await lateHandle.interrupt().catch(() => {});
          await (lateHandle as DisposableChildHandle).dispose?.();
        }, () => {}));
        continue;
      }
      void handle.interrupt().catch(() => {});
      try {
        disposals.push(handle.dispose?.());
      } catch (error) {
        disposals.push(Promise.reject(error));
      }
    }
    await awaitDisposals(disposals);
  }

  // -------------------------------------------------------------------------
  // M3 extensions beyond Appendix B
  // -------------------------------------------------------------------------

  /**
   * Reconstruct a run/child the previous parent process wrote to disk
   * so resume can reattach by child_id.
   */
  adoptExisting(info: {
    runId: string;
    childId: string;
    name: string;
    agent: string;
    workKind?: string;
    startedAt?: number;
    prompt?: string;
    live?: boolean;
    prior?: PriorChild;
  }): void {
    if (this.children.has(info.childId)) return;
    let run = this.runs.get(info.runId);
    if (!run) {
      run = {
        runId: info.runId,
        kind: "tasks",
        status: info.live ? "running" : "interrupted",
        createdAt: info.startedAt ?? this.now(),
        children: [],
      };
      this.runs.set(info.runId, run);
    }
    const child: InternalChild = {
      childId: info.childId,
      runId: info.runId,
      name: info.name,
      agent: info.agent,
      workKind: info.workKind ?? "other",
      status: info.live ? "running" : info.prior?.status ?? "interrupted",
      startedAt: info.startedAt ?? this.now(),
      endedAt: info.live ? undefined : info.prior?.endedAt ?? this.now(),
      turn: info.prior?.turn ?? 1,
      queueMs: 0,
      prompt: info.prompt,
      model: info.prior?.model,
      result: info.live ? undefined : info.prior?.result,
      priorUsage: info.live ? undefined : info.prior?.tokenUsage,
      fromRecord: !info.live,
    };
    run.children.push(child);
    this.children.set(child.childId, child);
    this.recomputeRunStatus(run);
    this.emit(run);
  }

  /** Bind a live hosted session to an adopted child without sending its first prompt. */
  async attachChild(req: ChildRunRequest): Promise<ChildHandle> {
    const child = this.children.get(req.childId);
    if (!child) throw new Error(`unknown child ${req.childId} (adoptExisting first)`);
    const runner = this.runner;
    if (!runner?.attach) {
      throw new Error(`subagent ${req.childId} has no live session to resume`);
    }
    child.prompt = req.taskPrompt ?? req.prompt;
    child.preamble = req.agent.systemPrompt || undefined;
    child.model = req.model ?? req.agent.model;
    let handle: ChildHandle;
    try {
      handle = await runner.attach(req, (startingHandle) => {
        child.handle = startingHandle;
      });
    } catch (error) {
      const failed = child.handle as DisposableChildHandle | undefined;
      child.handle = undefined;
      await failed?.dispose?.();
      throw error;
    }
    if (!this.children.has(child.childId)) return handle;
    child.handle = handle;
    handle.result.then((result) => this.settleChild(child.childId, result));
    const resolved = handle.resolvedModel();
    if (resolved) {
      const thinking = handle.effectiveThinkingLevel?.();
      child.model = `${resolved}${thinking ? `:${thinking}` : ""}`;
    }
    const run = this.runs.get(child.runId);
    if (run) this.emit(run);
    return handle;
  }

  /** Bind a live hosted turn so its settle becomes this child's result. */
  async attachLiveChild(req: ChildRunRequest): Promise<ChildHandle> {
    const child = this.children.get(req.childId);
    if (!child) throw new Error(`unknown child ${req.childId} (adoptExisting first)`);
    const runner = this.runner;
    if (!runner?.attachLive) {
      throw new Error(`subagent ${req.childId} cannot attach a live turn`);
    }
    child.prompt = req.taskPrompt ?? req.prompt;
    child.preamble = req.agent.systemPrompt || undefined;
    child.model = req.model ?? req.agent.model;
    child.status = "running";
    child.endedAt = undefined;
    let handle: ChildHandle;
    try {
      handle = await runner.attachLive(req, (startingHandle) => {
        child.handle = startingHandle;
      });
    } catch (error) {
      const failed = child.handle as DisposableChildHandle | undefined;
      child.handle = undefined;
      await failed?.dispose?.();
      throw error;
    }
    if (!this.children.has(child.childId)) return handle;
    child.handle = handle;
    handle.result.then((result) => this.settleChild(child.childId, result));
    const resolved = handle.resolvedModel();
    if (resolved) {
      const thinking = handle.effectiveThinkingLevel?.();
      child.model = `${resolved}${thinking ? `:${thinking}` : ""}`;
    }
    const run = this.runs.get(child.runId);
    if (run) {
      run.status = "running";
      this.emit(run);
    }
    return handle;
  }

  /** Allocate a pending child inside a run. Returns the child id. */
  addChild(runId: string, info: { name: string; agent: string; workKind?: string }): string {
    const run = this.runs.get(runId);
    if (!run) throw new Error(`unknown run ${runId}`);
    const child: InternalChild = {
      childId: this.newId("ch_"),
      runId,
      name: info.name,
      agent: info.agent,
      workKind: info.workKind ?? "other",
      status: "pending",
      startedAt: this.now(),
      queueStartedAt: this.now(),
      turn: 1,
      queueMs: 0,
    };
    run.children.push(child);
    this.children.set(child.childId, child);
    this.emit(run);
    return child.childId;
  }

  /**
   * Start a previously added child: launch via the runner (which passes
   * through admission) and wire status transitions.
   * Never throws for expected failures — they are recorded as child results.
   */
  async startChild(req: ChildRunRequest, opts?: StartChildOptions): Promise<ChildHandle> {
    const child = this.children.get(req.childId);
    if (!child) throw new Error(`unknown child ${req.childId} (addChild first)`);
    child.shouldStart = opts?.shouldStart;
    child.workKind = req.workKind ?? child.workKind ?? "other";
    child.prompt = req.taskPrompt ?? req.prompt;
    child.task = child.prompt;
    child.preamble = req.agent.systemPrompt || undefined;
    child.model = req.model ?? req.agent.model;

    const runner = this.runner;
    if (!runner) {
      return this.failWithoutSession(child, "subagent runner is not initialized");
    }

    child.queueStartedAt = this.now();
    let handle: ChildHandle;
    try {
      child.starting = runner.start(req, (startingHandle) => { child.handle = startingHandle; });
      handle = await child.starting;
    } catch (error) {
      this.closeInitialQueue(child, this.now());
      throw error;
    } finally {
      child.starting = undefined;
    }
    // Teardown already owns this handle and its asynchronous cleanup.
    if (!this.children.has(child.childId)) return handle;
    this.closeInitialQueue(child, this.now());
    child.handle = handle;
    // Preserve the session's effective model and thinking setting, not a raw
    // request suffix that may have fallen back to a different parent model.
    const resolved = handle.resolvedModel();
    if (resolved) {
      const thinking = handle.effectiveThinkingLevel?.();
      child.model = `${resolved}${thinking ? `:${thinking}` : ""}`;
    }
    // Generation-1 result wiring (later generations are wired in admitChild,
    // where the handle is already visible).
    handle.result.then((result) => this.settleChild(child.childId, result));
    // Reflect "running" when the runner had no admission hook wired; terminal
    // states are left to the result wiring above so the result is recorded.
    if (handle.status() === "running" && child.status === "pending") {
      this.transitionChild(child, "running");
    } else if (resolved) {
      // Model became known after session create — refresh observers/disk.
      const run = this.runs.get(child.runId);
      if (run) this.emit(run);
    }
    return handle;
  }

  /**
   * Admission hook invoked by the runner once per generation. Re-checks
   * shouldStart, marks the child running, and wires result settlement for
   * resumed generations. Returns a no-op slot releaser (no concurrency cap).
   */
  async reserveChildSlot(
    childId: string,
    ticket?: { current: () => boolean },
  ): Promise<{ admit: () => void; release: () => void }> {
    let released = false;
    const release = () => {
      if (released) return;
      released = true;
    };
    const child = this.children.get(childId);
    if (!child) {
      release();
      throw new Error(`unknown child ${childId}`);
    }
    const checkCurrent = () => {
      if (child.shouldStart && !child.shouldStart()) throw new ChildCancelledError();
      // A request settled while waiting (interrupt/dispose or a newer resume
      // queued behind other children) must hand this local reservation on.
      const stale = ticket ? !ticket.current() : (child.handle?.status() ?? "pending") !== "pending";
      if (stale) throw new ChildCancelledError("settled while queued");
    };
    try {
      checkCurrent();
    } catch (error) {
      this.closeInitialQueue(child, this.now());
      release();
      throw error;
    }
    let admitted = false;
    return {
      release,
      admit: () => {
        if (admitted) return;
        checkCurrent();
        this.closeInitialQueue(child, this.now());
        admitted = true;
        this.transitionChild(child, "running");
        const handle = child.handle;
        if (handle) {
          // Resume generations: wire settlement only once global admission also succeeds.
          handle.result.then((result) => this.settleChild(childId, result));
        }
      },
    };
  }

  async admitChild(childId: string, ticket?: { current: () => boolean }): Promise<() => void> {
    const reservation = await this.reserveChildSlot(childId, ticket);
    try {
      reservation.admit();
      return reservation.release;
    } catch (error) {
      reservation.release();
      throw error;
    }
  }

  /**
   * Resume an ended child: a new user turn on its session. Returns once the
   * request is accepted; admission runs in the background (design.md §4.6
   * "Child lifecycle", resume rows). Until a slot is granted the child is
   * pending. `queuedBehind` is null when a slot was free at request time,
   * otherwise how many children were already waiting for one.
   */
  async resumeChild(
    childId: string,
    message: string | ComposedPrompt,
    opts: { timeoutMs?: number } = {},
  ): Promise<{ queuedBehind: number | null }> {
    const child = this.children.get(childId);
    if (!child) throw new Error(`unknown child ${childId}`);
    const handle = child.handle;
    if (!handle) throw new Error(`subagent ${childId} has no live session to resume`);
    const queuedBehind = null;
    const previous = {
      status: child.status,
      result: child.result,
      startedAt: child.startedAt,
      endedAt: child.endedAt,
      queueMs: child.queueMs,
      queueStartedAt: child.queueStartedAt,
    };
    const accepted = handle.resume(message, opts);
    // Mark the child queued before awaiting: with a free slot, admitChild's
    // continuation can run first and move it to running, which must win.
    child.status = "pending";
    child.result = undefined;
    child.endedAt = undefined;
    child.startedAt = this.now();
    child.queueMs = 0;
    child.queueStartedAt = child.startedAt;
    child.turn += 1;
    // The new turn has a result to deliver.
    const wasDelivered = this.delivered.delete(child.runId);
    try {
      await accepted;
    } catch (err) {
      // Undo this attempt's +1 even if a concurrent accepted resume has
      // already moved the child to running (the pending guard would skip).
      child.turn -= 1;
      if (child.status === "pending") {
        child.status = previous.status;
        child.result = previous.result;
        child.startedAt = previous.startedAt;
        child.endedAt = previous.endedAt;
        child.queueMs = previous.queueMs;
        child.queueStartedAt = previous.queueStartedAt;
      }
      if (wasDelivered) this.markDelivered(child.runId);
      throw err;
    }
    // Wired at request time, not admission: a turn that never gets a slot
    // (interrupt/dispose while queued, abort drain bound) still settles here.
    handle.result.then((result) => this.settleChild(childId, result));
    if (child.status === "pending") {
      const run = this.runs.get(child.runId);
      if (run) {
        this.recomputeRunStatus(run);
        this.emit(run);
      }
    }
    return { queuedBehind };
  }

  /**
   * The run's result reached the parent, as the tool result or as its notice.
   * Ignored while a child is unfinished.
   */
  markDelivered(runId: string): void {
    const run = this.runs.get(runId);
    if (!run || run.children.some((c) => c.status === "pending" || c.status === "running")) return;
    this.delivered.delete(runId);
    this.delivered.add(runId);
    for (const oldest of this.delivered) {
      if (this.delivered.size <= this.maxDeliveredRuns) break;
      this.evict(oldest);
    }
  }

  /** Forget a finished run. Its hosted processes are left to the daemon. */
  private evict(runId: string): void {
    const run = this.runs.get(runId);
    this.delivered.delete(runId);
    this.runs.delete(runId);
    for (const child of run?.children ?? []) {
      this.children.delete(child.childId);
      const handle = child.handle as DisposableChildHandle | undefined;
      try {
        void Promise.resolve(handle?.dispose?.()).catch(() => {});
      } catch {
        // Releasing a finished session must not disturb the delivery.
      }
      this.onEvict?.(child.childId);
    }
  }

  /** The task as the child was launched with it; unknown for one read from disk. */
  taskOf(childId: string): string | undefined {
    return this.children.get(childId)?.task;
  }

  /** Current generation's result promise for a child (post-resume aware). */
  getResult(childId: string): Promise<ChildResult> | undefined {
    return this.children.get(childId)?.handle?.result;
  }

  /**
   * After a pool/chain finishes, mark children that were never submitted
   * (still pending, no handle) as interrupted. Submitted-but-queued children
   * settle through their own handle wiring.
   */
  finalizeRun(runId: string, error: string): void {
    const run = this.runs.get(runId);
    if (!run) return;
    const now = this.now();
    let changed = false;
    for (const child of run.children) {
      if (child.status === "pending" && !child.handle) {
        if (child.queueStartedAt !== undefined) {
          child.queueMs = (child.queueMs ?? 0) + Math.max(0, now - child.queueStartedAt);
          child.queueStartedAt = undefined;
        }
        child.status = "interrupted";
        child.result = { status: "interrupted", text: "", error, durationMs: 0 };
        child.endedAt = now;
        changed = true;
      }
    }
    if (changed) {
      this.recomputeRunStatus(run);
      this.emit(run);
    }
  }

  /** Active (pending or running) children across all runs, oldest first. */
  activeChildren(): ActiveChildInfo[] {
    const out: ActiveChildInfo[] = [];
    for (const child of this.children.values()) {
      if (child.status !== "pending" && child.status !== "running") continue;
      out.push({
        childId: child.childId,
        runId: child.runId,
        name: child.name,
        agent: child.agent,
        workKind: child.workKind,
        queueMs:
          child.status === "pending" && child.queueStartedAt !== undefined
            ? (child.queueMs ?? 0) + Math.max(0, this.now() - child.queueStartedAt)
            : child.queueMs,
        model: child.model,
        status: child.status,
        startedAt: child.startedAt,
        lastEventAt: child.handle?.lastEventAt() ?? child.startedAt,
      });
    }
    out.sort((a, b) => a.startedAt - b.startedAt);
    return out;
  }

  /** Dispose every run (session shutdown). */
  async disposeAll(): Promise<void> {
    await awaitDisposals([...this.runs.keys()].map((runId) => this.disposeRun(runId)));
  }

  // -------------------------------------------------------------------------
  // Internals
  // -------------------------------------------------------------------------

  private failWithoutSession(child: InternalChild, error: string): ChildHandle {
    const result: ChildResult = { status: "failed", text: "", error, durationMs: 0 };
    const handle = new FailedChildHandle(child.childId, result, this.now());
    child.handle = handle;
    this.settleChild(child.childId, result);
    return handle;
  }

  private settleChild(childId: string, result: ChildResult): void {
    const child = this.children.get(childId);
    if (!child) return;
    if (child.status !== "pending" && child.status !== "running") return; // already terminal
    const settledAt = this.now();
    if (child.status === "pending" && child.queueStartedAt !== undefined) {
      child.queueMs = Math.max(0, settledAt - child.queueStartedAt);
      child.queueStartedAt = undefined;
    }
    if (child.queueMs === undefined && result.queueMs !== undefined) child.queueMs = result.queueMs;
    child.status = result.status;
    child.result = result;
    child.endedAt = settledAt;
    child.shouldStart = undefined;
    const run = this.runs.get(child.runId);
    if (run) {
      this.recomputeRunStatus(run);
      this.emit(run);
    }
  }

  private transitionChild(child: InternalChild, status: ChildStatus): void {
    if (child.status === status) return;
    child.status = status;
    if (status === "running") {
      const startedAt = this.now();
      child.queueMs = Math.max(0, startedAt - (child.queueStartedAt ?? child.startedAt));
      child.queueStartedAt = undefined;
      // (Re-)start: elapsed time and any previous generation's result reset.
      child.startedAt = startedAt;
      child.result = undefined;
      child.endedAt = undefined;
    }
    const run = this.runs.get(child.runId);
    if (run) {
      this.recomputeRunStatus(run);
      this.emit(run);
    }
  }

  private recomputeRunStatus(run: InternalRun): void {
    if (run.children.length === 0) {
      run.status = "running";
      return;
    }
    const terminal = (s: ChildStatus) => s === "completed" || s === "failed" || s === "interrupted";
    if (run.children.some((c) => !terminal(c.status))) {
      run.status = "running";
      return;
    }
    const statuses = run.children.map((c) => c.status);
    if (statuses.every((s) => s === "completed")) run.status = "completed";
    else if (statuses.every((s) => s === "interrupted")) run.status = "interrupted";
    else if (statuses.every((s) => s === "failed")) run.status = "failed";
    else run.status = "partial";
  }

  private closeInitialQueue(child: InternalChild, at: number): void {
    if (child.queueStartedAt === undefined) return;
    child.queueMs += Math.max(0, at - child.queueStartedAt);
    child.queueStartedAt = undefined;
  }

  private emit(run: InternalRun): void {
    if (this.transitionCbs.size === 0) return;
    const record = snapshot(run, this.now());
    for (const cb of this.transitionCbs) {
      try {
        cb(record);
      } catch {
        // observer errors must not break the registry
      }
    }
  }

  private newId(prefix: string): string {
    for (;;) {
      const id = prefix + randomBytes(4).toString("hex");
      if (!this.runs.has(id) && !this.children.has(id)) return id;
    }
  }

}

function snapshot(run: InternalRun, now: number): RunRecord {
  return {
    runId: run.runId,
    kind: run.kind,
    status: run.status,
    createdAt: run.createdAt,
    children: run.children.map((c) => ({
      childId: c.childId,
      name: c.name,
      agent: c.agent,
      ...(c.workKind !== undefined ? { workKind: c.workKind } : {}),
      ...(c.queueMs !== undefined ? { queueMs: c.queueMs } : {}),
      ...(c.model !== undefined ? { model: c.model } : {}),
      status: c.status,
      ...(c.prompt !== undefined ? { prompt: c.prompt } : {}),
      ...(c.preamble !== undefined ? { preamble: c.preamble } : {}),
      result: c.result,
      startedAt: c.startedAt,
      endedAt: c.endedAt,
      turn: c.turn,
      ...(c.fromRecord && !c.handle ? { fromRecord: true } : {}),
      tokenUsage: c.handle?.tokenUsage() ?? c.priorUsage ?? { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
      wallUsage: c.handle?.wallUsage() ?? {
        llmMs: 0,
        toolMs: 0,
        queueMs: c.queueMs + (c.queueStartedAt === undefined ? 0 : Math.max(0, now - c.queueStartedAt)),
        otherMs: c.status === "running" ? Math.max(0, now - c.startedAt) : 0,
        approximate: c.status === "running",
      },
    })),
  };
}
