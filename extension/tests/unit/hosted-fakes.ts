/**
 * A ManagerClient stand-in that speaks the hosted-subagent protocol (level 6).
 * Tests mock `../../src/manager-client` with it, so the extension runs its
 * production child path: createHostedSessionFn and HostedRpcSession. Child
 * activity reaches the extension the way the daemon sends it, as
 * `agent_state` / `agent_rpc` / `agent_ui` / `agent_comms` events.
 *
 * State lives on globalThis: tests that call vi.resetModules() load a new
 * copy of this module through the mock, and both copies must share it.
 */
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { requireHermetic } from "../setup/require-hermetic";
import type { Conversation } from "../../src/subagent/types";

// Loading this file without the sandbox must fail before any test runs.
requireHermetic();

/**
 * A recorded spawn environment. The values sit in a private field, which
 * assertion diffs, JSON.stringify, util.inspect and error serialisation cannot
 * reach, so a failing assertion on a recorded call prints no environment.
 * Read one variable at a time with get(). Comparing two of these with toEqual
 * proves nothing: assert on the variables.
 */
export class RecordedEnv {
  readonly #values: Readonly<Record<string, string>>;

  constructor(values: Record<string, string>) {
    this.#values = { ...values };
  }

  get(name: string): string | undefined {
    return Object.hasOwn(this.#values, name) ? this.#values[name] : undefined;
  }
}

export interface SpawnCall {
  childId: string;
  runId: string;
  name: string;
  argv: string[];
  cwd: string;
  env: RecordedEnv;
  sessionFile?: string;
  conversation: Conversation;
}

/** What the extension passes to agentSpawn, before the fake records it. */
export type SpawnInput = Omit<SpawnCall, "env"> & { env: Record<string, string> };

export interface InputCall {
  childId: string;
  op: string;
  text: string;
  source: string;
  conversation: Conversation;
}

export interface UiResponseCall {
  childId: string;
  rpcId: string;
  value: Record<string, unknown>;
  cancelled: boolean;
}

interface HostedFakeState {
  instances: FakeHostedManager[];
  /** When set, connect() resolves only after the promise does. */
  connectGate: Promise<void> | null;
  /** What list() returns. */
  tasks: Array<Record<string, unknown>>;
  /** When set, list() rejects. */
  listError: Error | null;
  /** When false, tools degrade to the local bash fallback. */
  available: boolean;
  /** hostedLookup answers keyed by session/child id. */
  lookups: Map<string, Record<string, unknown>>;
  /** `warm_agents` of the status reply; null leaves the field out. */
  warmAgents: string[] | null;
  /** When set, shutdownSession() rejects. */
  shutdownError: Error | null;
}

const KEY = Symbol.for("pi-famulus.test.hosted-fakes");

export function hostedFakeState(): HostedFakeState {
  const scope = globalThis as typeof globalThis & { [KEY]?: HostedFakeState };
  scope[KEY] ??= {
    instances: [],
    connectGate: null,
    tasks: [],
    listError: null,
    available: true,
    lookups: new Map(),
    warmAgents: [],
    shutdownError: null,
  };
  scope[KEY].lookups ??= new Map();
  scope[KEY].listError ??= null;
  scope[KEY].shutdownError ??= null;
  return scope[KEY];
}

export function resetHostedFakes(): void {
  const state = hostedFakeState();
  state.instances.length = 0;
  state.connectGate = null;
  state.tasks = [];
  state.listError = null;
  state.available = true;
  state.lookups.clear();
  state.shutdownError = null;
  state.warmAgents = [];
}

export class FakeHostedManager {
  readonly spawns: SpawnCall[] = [];
  readonly inputs: InputCall[] = [];
  readonly uiResponses: UiResponseCall[] = [];
  readonly commsReplies: Array<{ requestId: string; childId: string; message: string }> = [];
  readonly stops: Array<{ taskId: string; reason?: string }> = [];
  readonly listCalls: Array<{ all?: boolean; options?: Record<string, unknown> }> = [];
  reboundState = false;
  shutdownCalls = 0;
  closeCalls = 0;
  private connected: boolean;
  private connecting: Promise<boolean> | null = null;
  private readonly handlers: Array<(event: Record<string, unknown>) => void> = [];
  private readonly reconnectHandlers: Array<() => void> = [];
  private readonly helloHandlers: Array<() => void> = [];

  constructor(readonly opts: Record<string, unknown> = {}) {
    const state = hostedFakeState();
    // Without a gate the daemon counts as already connected.
    this.connected = state.connectGate === null;
    state.instances.push(this);
  }

  connect(): Promise<boolean> {
    this.connecting ??= (async () => {
      const gate = hostedFakeState().connectGate;
      if (gate) {
        await gate;
      }
      this.connected = true;
      this.fireHello();
      return true;
    })();
    return this.connecting;
  }

  async ensureAvailable(): Promise<boolean> {
    if (hostedFakeState().available === false) return false;
    if (this.connected) return true;
    return this.connect();
  }

  isAvailable(): boolean {
    return this.connected && hostedFakeState().available !== false;
  }

  protocolLevel(): number {
    return this.connected ? 6 : 0;
  }

  requireHostedProtocol(): void {
    if (this.protocolLevel() < 6) throw new Error(`this pi-famulus daemon does not host subagents (protocol ${this.protocolLevel()}; need 6).`);
  }

  lastError(): string {
    return "";
  }

  useManagerPath(): void {}

  onEvent(handler: (event: Record<string, unknown>) => void): () => void {
    this.handlers.push(handler);
    return () => {
      const i = this.handlers.indexOf(handler);
      if (i >= 0) this.handlers.splice(i, 1);
    };
  }

  onHello(handler: () => void): void {
    this.helloHandlers.push(handler);
  }

  private fireHello(): void {
    for (const handler of [...this.helloHandlers]) handler();
  }

  onReconnect(handler: () => void): void {
    this.reconnectHandlers.push(handler);
  }

  emit(event: Record<string, unknown>): void {
    for (const handler of [...this.handlers]) handler(event);
  }

  /** One JSONL record from the hosted pi, as the daemon forwards it. */
  rpc(childId: string, record: Record<string, unknown>): void {
    this.emit({ event: "agent_rpc", child_id: childId, record });
  }

  state(childId: string, activity: string, residency = "warm"): void {
    this.emit({ event: "agent_state", child_id: childId, residency, activity, driver: "parent", pid: 4242 });
  }

  /** The child's run: agent_start, one assistant message, then agent_settled. */
  finish(childId: string, message: Record<string, unknown>): void {
    this.rpc(childId, { type: "agent_start" });
    this.rpc(childId, { type: "message_end", message: { role: "assistant", ...message } });
    this.rpc(childId, { type: "agent_settled" });
  }

  isRebound(): boolean {
    return this.reboundState;
  }

  async list(all?: boolean, options?: Record<string, unknown>): Promise<Array<Record<string, unknown>>> {
    this.listCalls.push({ all, options });
    const error = hostedFakeState().listError;
    if (error) throw error;
    return hostedFakeState().tasks;
  }

  async start(): Promise<{ task_id: string; pid: number }> {
    return { task_id: "sh_late", pid: 1 };
  }

  async markBackground(): Promise<void> {}

  async wait(): Promise<{ done: boolean; exit_code: number | null }> {
    return { done: false, exit_code: null };
  }

  async output(): Promise<Record<string, unknown>> {
    return { chunk: "", next_cursor: 0, status: "running", exit_code: null, total_size: 0 };
  }

  readonly watches: string[] = [];

  async watch(taskId?: string): Promise<void> {
    if (taskId) this.watches.push(taskId);
  }

  async stop(taskId: string, reason?: string): Promise<void> {
    this.stops.push({ taskId, reason });
  }

  async shutdownSession(): Promise<unknown[]> {
    this.shutdownCalls++;
    const error = hostedFakeState().shutdownError;
    if (error) throw error;
    return [];
  }

  async close(): Promise<void> {
    this.closeCalls++;
    this.handlers.length = 0;
    this.reconnectHandlers.length = 0;
    this.helloHandlers.length = 0;
  }

  async status(): Promise<{ sessions: unknown[]; warm_agents?: string[] }> {
    const warm = hostedFakeState().warmAgents;
    return { sessions: [], ...(warm ? { warm_agents: [...warm] } : {}) };
  }

  async hostedLookup(query: { sessionId?: string; sessionFile?: string }): Promise<Record<string, unknown> | null> {
    const id = query.sessionId;
    if (id && hostedFakeState().lookups.has(id)) {
      return hostedFakeState().lookups.get(id) ?? null;
    }
    return null;
  }

  fireReconnect(): void {
    this.fireHello();
    for (const handler of [...this.reconnectHandlers]) handler();
  }

  async acquireAgent(): Promise<{ granted: boolean }> {
    return { granted: true };
  }

  async releaseAgent(): Promise<void> {}

  async agentSpawn(input: SpawnInput): Promise<Record<string, unknown>> {
    this.requireHostedProtocol();
    requireConversation(input.conversation);
    // In place, so that a spy's mock.calls, which holds this object, is covered too.
    const call: SpawnCall = Object.assign(input, { env: new RecordedEnv(input.env) });
    this.spawns.push(call);
    writeLaunchedSession(call);
    const found = hostedFakeState().lookups.get(input.childId);
    const activity = typeof found?.activity === "string" ? found.activity : "idle";
    const residency = typeof found?.residency === "string" ? found.residency : "warm";
    return { child_id: input.childId, residency, activity, session_id: input.childId };
  }

  async agentInput(childId: string, op: string, text: string, source: string, conversation: Conversation): Promise<Record<string, unknown>> {
    this.requireHostedProtocol();
    requireConversation(conversation);
    this.inputs.push({ childId, op, text, source, conversation });
    return {};
  }

  async agentWatch(): Promise<void> {}

  async agentUnwatch(): Promise<void> {}

  async agentPark(): Promise<void> {}

  async agentPeers(): Promise<unknown[]> {
    return [];
  }

  async agentUiResponse(childId: string, rpcId: string, value: Record<string, unknown>, cancelled: boolean): Promise<void> {
    this.uiResponses.push({ childId, rpcId, value, cancelled });
  }

  async agentCommsReply(requestId: string, childId: string, message: string): Promise<void> {
    this.commsReplies.push({ requestId, childId, message });
  }

  async agentCache(): Promise<void> {}
}

/** This extension states on every spawn and input what it assumes of the child. */
function requireConversation(value: unknown): void {
  if (value !== "required" && value !== "fresh") throw new Error(`a request without a conversation value: ${String(value)}`);
}

/** What a launched pi leaves in `--session-dir`, so that a later resume finds it. */
function writeLaunchedSession({ argv, cwd, childId }: SpawnCall): void {
  const dir = argv[argv.indexOf("--session-dir") + 1];
  if (argv.includes("--session-dir") && dir) writeSessionFile(dir, childId, cwd);
}

/** A child's session file, as pi names it and heads it. */
export function writeSessionFile(dir: string, childId: string, cwd: string): string {
  mkdirSync(dir, { recursive: true });
  const file = join(dir, `2026-12-01T00-00-00-000Z_${childId}.jsonl`);
  writeFileSync(file, `${JSON.stringify({ type: "session", id: childId, cwd })}\n`);
  return file;
}

export type Handler = (event: unknown, ctx: unknown) => unknown;

export type ExecutableTool = {
  name: string;
  execute: (
    toolCallId: string,
    params: Record<string, unknown>,
    signal: AbortSignal | undefined,
    onUpdate: undefined,
    ctx: unknown,
  ) => Promise<{ content?: Array<{ type: string; text?: string }>; details?: unknown }>;
};

export interface SentMessage {
  message: { customType?: string; content?: string; details?: unknown };
  options: { triggerTurn?: boolean; deliverAs?: string } | undefined;
}

/** The pi surface the extension registers on, recording what it sends. */
export function fakeHostPi() {
  const handlers = new Map<string, Handler[]>();
  const tools = new Map<string, ExecutableTool>();
  const sent: SentMessage[] = [];
  const api = {
    events: { emit: () => {}, on: () => () => {} },
    on: (name: string, handler: Handler) => handlers.set(name, [...(handlers.get(name) ?? []), handler]),
    registerTool: (tool: ExecutableTool) => tools.set(tool.name, tool),
    registerCommand: () => {},
    registerMessageRenderer: () => {},
    registerShortcut: () => {},
    registerFlag: () => {},
    registerProvider: () => {},
    sendMessage: (message: SentMessage["message"], options?: SentMessage["options"]) => {
      sent.push({ message, options });
    },
  };
  const emit = async (name: string, event: Record<string, unknown>, ctx: unknown = {}) => {
    for (const handler of handlers.get(name) ?? []) {
      await handler({ type: name, ...event }, ctx);
    }
  };
  const tool = (name: string): ExecutableTool => {
    const found = tools.get(name);
    if (!found) throw new Error(`tool ${name} was not registered`);
    return found;
  };
  return { api: api as unknown as ExtensionAPI, sent, emit, tool };
}

export function fakeHostCtx(sessionId: string, cwd: string, options: { idle?: () => boolean; mode?: string; sessionFile?: string } = {}) {
  return {
    cwd,
    hasUI: false,
    mode: options.mode ?? "rpc",
    ui: { notify: () => {}, setWidget: () => {} },
    isIdle: options.idle ?? (() => true),
    sessionManager: { getSessionId: () => sessionId, getSessionFile: () => options.sessionFile },
    modelRegistry: null,
    scopedModels: [],
    isProjectTrusted: () => false,
  };
}

/**
 * Load the extension on a fake pi and start a session. The calling test file
 * must mock `../../src/manager-client` with FakeHostedManager, and should
 * also `import "../../src/index"` at top level: the first import of the
 * extension graph takes seconds on a loaded runner (4.5s locally with every
 * worker transforming, more on Windows CI), and done here it would land
 * inside the first test's 5s timeout. Imported at collection time, the
 * dynamic import below is a cache hit.
 */
export async function startHostedExtension(opts: { sessionId: string; cwd: string; idle?: () => boolean; reason?: string; mode?: string; sessionFile?: string }) {
  const pi = fakeHostPi();
  const ctx = fakeHostCtx(opts.sessionId, opts.cwd, { idle: opts.idle, mode: opts.mode, sessionFile: opts.sessionFile });
  const { default: extension } = await import("../../src/index");
  // FakeHostedManager has no messaging bridge: load the extension the way a
  // harness without one does, so it registers no messaging.
  process.env.PI_FAMULUS_NO_INTERCOM = "1";
  extension(pi.api);
  await pi.emit("session_start", { reason: opts.reason ?? "startup" }, ctx);
  const state = hostedFakeState();
  const manager = state.instances[state.instances.length - 1];
  const run = async (params: Record<string, unknown>) => pi.tool("subagent").execute("call", params, undefined, undefined, ctx);
  /** Start one background child and wait until the daemon was asked to prompt it. */
  const spawnChild = async (prompt = "work", name = "worker"): Promise<string> => {
    const before = manager.spawns.length;
    await run({ async: true, tasks: [{ prompt, name }] });
    await until(() => manager.spawns.length > before && manager.inputs.some((input) => input.op === "prompt" && input.childId === manager.spawns[before]?.childId), "the hosted child to be prompted");
    return manager.spawns[before].childId;
  };
  const shutdown = async () => {
    try {
      await pi.emit("session_shutdown", { reason: "quit" }, ctx);
    } catch {
      // best-effort cleanup
    }
  };
  return { pi, ctx, manager, run, spawnChild, shutdown };
}

export function wakeDetails(sent: SentMessage[], kind: string): Array<Record<string, unknown>> {
  return sent
    .map((entry) => entry.message.details as Record<string, unknown> | undefined)
    .filter((details): details is Record<string, unknown> => details?.kind === kind);
}

export function textOf(result: { content?: Array<{ type: string; text?: string }> }): string {
  return (result.content ?? []).map((part) => part.text ?? "").join("\n");
}

/** Resolve floating promises and timers that are already due. */
export async function settleAsync(rounds = 5): Promise<void> {
  for (let i = 0; i < rounds; i++) {
    await new Promise((resolve) => setImmediate(resolve));
  }
}

export async function until(predicate: () => boolean, label: string, timeoutMs = 2000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!predicate()) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${label}`);
    await new Promise((resolve) => setImmediate(resolve));
  }
}
