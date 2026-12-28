/**
 * M3 subagent core types (design doc Appendix B).
 *
 * This module is pi-free: no runtime dependency on
 * `@earendil-works/pi-coding-agent` (and no type imports either), so every
 * consumer stays testable with plain fakes.
 */

import type { OverrunTick } from "./overrun";

/**
 * Mirror of the M5 `AgentDefinition` (design doc Appendix B, src/agents/).
 * Structurally compatible with the M5 definition, so the real agent loader
 * can be wired in at integration time without changes here.
 */
export interface AgentDefinition {
  name: string; // ^[a-z][a-z0-9-]*$
  description: string; // required, non-empty
  tools?: string[]; // omitted: inherit user config; explicit list: allowlist; []: no user-configured tools (injected communication tools remain)
  model?: string; // "provider:id" | bare id
  // Mirror of src/agents/definition.ts — keep in sync with
  // src/thinking-levels.ts (VALID_THINKING_LEVELS), the single source.
  thinking?: "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max";
  systemPrompt: string; // frontmatter body, trimmed
  source: "builtin" | "user" | "project";
  path?: string; // builtins have no path
}

export type ChildStatus = "pending" | "running" | "completed" | "failed" | "interrupted";

export const AGENT_WORK_KINDS = [
  "test-suite",
  "test",
  "build",
  "lint/type",
  "other",
  "git",
  "read/search",
] as const;
export type AgentWorkKind = (typeof AGENT_WORK_KINDS)[number];

export interface ChildResult {
  status: "completed" | "failed" | "interrupted";
  text: string; // getLastAssistantText() or "(no output)"
  error?: string;
  /** Non-fatal caveat, e.g. agent-definition model fell back to parent model. */
  warning?: string;
  /** Set when the model itself stopped with an error (provider failure). */
  endReason?: "model-error" | "rate-limit";
  /** Seconds until a rate-limited provider may be retried, when known. */
  retryAfter?: number;
  /**
   * Total generations run (1 + resumes + stall retries). Omitted when 1.
   * Note: a user resume() also increments this; use `stalls` to count
   * stall retries specifically.
   */
  attempts?: number;
  /** Stall detections in the user turn that produced this result. */
  stalls?: number;
  durationMs: number;
  /** Time waiting for local and machine-wide admission in this turn. */
  queueMs?: number;
}

/** One turn of a child session, for the /tasks conversation view. */
export interface ConversationTurn {
  role: string;
  text: string;
  /** Monotonic sequence index (0-based) so FIFO-capped turn rings preserve incremental transcript offsets. */
  seq?: number;
}

export interface ChildRunRequest {
  childId: string; // assigned by the registry: "ch_" + 8
  runId: string; // "run_" + 8
  name: string; // display name (tasks[].name or agent name or ordinal)
  prompt: string; // actual first prompt sent to the session, including agent preamble
  /** User-authored task prompt without agent or model preamble. */
  taskPrompt?: string;
  agent: AgentDefinition; // already resolved
  model?: string; // subagent() parameter-level override
  /** Explicit planned workload class; natural-language prompts are not classified. */
  workKind?: AgentWorkKind;
  /** Soft budget per turn: reaching it wakes the parent; it does not abort. */
  timeoutMs: number;
  depth: number; // main session = 0, child = 1
  /**
   * Present when the child already exists: its own session file is reopened,
   * never a new one. `sessionFile` is the last one it was known to use.
   */
  resume?: { sessionFile?: string; plan?: RevivalPlan };
  /** What `prompt` assumes, set by whoever composed it; absent is `required`. */
  conversation?: Conversation;
}

/**
 * What a text sent to a hosted child assumes, stated on every `agent_spawn` and
 * `agent_input`. `required`: the child's conversation exists. `fresh`: the text
 * carries the child's whole task and the child has no conversation yet. The
 * daemon refuses a request that assumes wrongly and delivers nothing.
 */
export type Conversation = "required" | "fresh";

/**
 * A text for a child and what it assumes, decided by whatever composed the
 * text. A bare string is a message alone: `required`.
 */
export interface ComposedPrompt {
  text: string;
  conversation: Conversation;
}

export function composed(message: string | ComposedPrompt): ComposedPrompt {
  return typeof message === "string" ? { text: message, conversation: "required" } : message;
}

/**
 * What one revival found, deciding both the prompt and the spawn: reopen
 * `file`, else reach the `warm` process, else refuse a child that had a turn,
 * else launch anew with its `task`.
 */
export interface RevivalPlan {
  hadTurn: boolean;
  file?: string;
  /** The daemon's record of a process it still runs, when there is no file. */
  warm?: Record<string, unknown>;
  /** The child's recorded task, when the record holds all of it. */
  task?: string;
  /** No file was found and that does not prove there is none. */
  unproven?: Error;
}

/**
 * A child that never answered has no process to take a message and nothing on
 * disk to reopen; only a resume, which hands it its task again, may start it.
 */
export class NoConversationError extends Error {
  constructor(childId: string) {
    super(
      `subagent ${childId} is no longer running and has no conversation; ` +
        "start it again with resume, which gives it its task",
    );
    this.name = "NoConversationError";
  }
}

/** A resume found no session file: starting one would lose the child's memory unnoticed. */
export class ConversationGoneError extends Error {
  constructor(childId: string) {
    super(`subagent ${childId} cannot be resumed: its conversation is gone (no session file for it)`);
    this.name = "ConversationGoneError";
  }
}

export interface ChildTokenUsage {
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
}

export interface ChildWallUsage {
  llmMs: number;
  toolMs: number;
  queueMs: number;
  otherMs: number;
  approximate: boolean;
}

export interface ChildSessionEvent {
  type: string;
  role?: string;
  /** Pi's stable tool-call id, used to pair execution start/end events. */
  toolCallId?: string;
  toolName?: string;
  args?: unknown;
  isError?: boolean;
  usage?: ChildTokenUsage;
  /** A tool end whose call cannot be named: an older daemon trimmed its ids away. */
  unidentified?: boolean;
}

export interface ChildHandle {
  readonly childId: string;
  readonly result: Promise<ChildResult>; // resolves exactly once per generation;
  // after resume() the new generation's promise is exposed via
  // registry.getResult() (and via this getter, which always returns the
  // current generation's promise).
  steer(message: string): Promise<void>; // while running; terminal -> throw
  followUp(message: string): Promise<void>; // same, queued delivery
  /** False when no session is behind this handle; absent means there is one. */
  hasSession?(): boolean;
  /** terminal -> continue running; opts.timeoutMs is the new turn's soft budget (default: spawn budget). */
  resume(message: string | ComposedPrompt, opts?: { timeoutMs?: number }): Promise<void>;
  /** Hold the next turn to the plan its prompt was composed from. */
  carryRevival?(plan: RevivalPlan): void;
  /**
   * running -> soft deadline = now + timeoutMs (default: spawn budget);
   * otherwise throws. Returns the new deadline and the unmoved hard ceiling.
   */
  extend(timeoutMs?: number): { deadlineAt: number; hardDeadlineAt: number | null };
  interrupt(): Promise<void>; // abort; result resolves as interrupted
  status(): ChildStatus;
  lastEventAt(): number; // for the stall watchdog / status display
  /** Resolved `provider/id` once the child session has been constructed. */
  resolvedModel(): string | undefined;
  /** Effective thinking level applied when the child session was constructed. */
  effectiveThinkingLevel?(): string | undefined;
  /** Collect and reschedule a reminder if this child is overdue at the given time. */
  collectDueOverrun?(now: number): OverrunTick | undefined;
  /** Live child transcript. Empty when the session never started. */
  conversation(): ConversationTurn[];
  /** Cumulative provider input/output and cache counts for this child. */
  tokenUsage(): ChildTokenUsage;
  /** Cumulative observed LLM, tool, admission-queue and approximate wall time. */
  wallUsage(): ChildWallUsage;
  /** Hosted-process view, when this child runs as `pi --mode rpc`. */
  hosting?(): { residency?: string; driver?: string; cacheExpiresAt?: number; sessionFile?: string; sessionId?: string } | undefined;
  /** False once the child's session is known to be unrecoverable. */
  resumable?(): boolean;
  conversationGone?(): boolean;
}

/**
 * Child session adapter — the dynamic-import product of pi-runtime.ts is
 * wrapped into this interface; tests use fakes.
 */
export interface ChildSessionAdapter {
  /** Non-fatal setup caveat (e.g. model fallback); copied to ChildResult. */
  readonly warning?: string;
  /**
   * Resolved model label (`provider/id`) after session construction.
   * Used for fleet/ls persistence and so the child prompt can name its model.
   */
  readonly resolvedModel?: string;
  /** Effective thinking level passed to createAgentSession, after model fallbacks. */
  readonly effectiveThinkingLevel?: string;
  /** `conversation` is what `text` assumes of the child; absent is `required`. */
  prompt(text: string, conversation?: Conversation): Promise<void>;
  /** Any re-creation up to the next prompt's delivery follows `plan`. */
  carryRevival?(plan: RevivalPlan): void;
  steer(text: string): Promise<void>;
  followUp(text: string): Promise<void>;
  abort(): Promise<void>;
  waitForIdle(): Promise<void>;
  getLastAssistantText(): string | undefined;
  /** Provider/model failure outcome of the last assistant turn, when any. */
  getLastAssistantFailure?(): { stopReason: "error" | "aborted"; errorMessage?: string } | undefined;
  getConversation(): ConversationTurn[];
  tokenUsage(): ChildTokenUsage;
  /** Introspection for child-session orchestration and contract tests. */
  getActiveToolNames?(): string[];
  getSystemPrompt?(): string;
  isStreaming(): boolean;
  /** False once the session cannot be brought back for another turn. */
  resumable?(): boolean;
  /** The session file could not be found again. */
  conversationGone?(): boolean;
  /** Current queued steering drain mode, when supported by the runtime. */
  getSteeringMode?(): "all" | "one-at-a-time";
  subscribe(listener: (event: ChildSessionEvent) => void): () => void;
  /** Wait until a hosted run already in flight settles. No-op if idle. */
  joinLiveRun?(): Promise<void>;
  /** Await extension cleanup before releasing the underlying session. */
  dispose(): void | Promise<void>;
}

export type CreateSessionFn = (req: ChildRunRequest) => Promise<ChildSessionAdapter>;

export interface ChildRunner {
  start(req: ChildRunRequest, onHandle?: (handle: ChildHandle) => void): Promise<ChildHandle>;
  /** Reattach a child the daemon still hosts, without sending its first prompt. */
  attach?(req: ChildRunRequest, onHandle?: (handle: ChildHandle) => void): Promise<ChildHandle>;
  /** Reattach a child whose turn is still running and wait for it to settle. */
  attachLive?(req: ChildRunRequest, onHandle?: (handle: ChildHandle) => void): Promise<ChildHandle>;
}

/**
 * Extension beyond Appendix B: handles produced by InProcessRunner own a
 * live session that must be disposed on run/session teardown. The registry
 * duck-types this to release sessions in disposeRun().
 */
export interface DisposableChildHandle extends ChildHandle {
  /** Settles immediately; an optional promise tracks asynchronous session cleanup. */
  dispose(): void | Promise<void>;
}
