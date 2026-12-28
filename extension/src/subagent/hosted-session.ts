/**
 * ChildSessionAdapter over a daemon-hosted `pi --mode rpc` process.
 * The runner's timers stay; only the session lives in another process.
 */
import { randomUUID } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, readdirSync, realpathSync, statSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { basename, join, resolve } from "node:path";
import { CONFIG_DIR_NAME, getAgentDir } from "@earendil-works/pi-coding-agent";
import type { ManagerClient, ManagerEvent } from "../manager-client";
import { parentResourceArgs, resolvePiArgv } from "../pi-command";
import { resolveChildModel, type PiRuntimeDeps } from "./pi-runtime";
import {
  ConversationGoneError,
  type ChildRunRequest,
  type Conversation,
  ChildSessionAdapter,
  ChildSessionEvent,
  ChildTokenUsage,
  CreateSessionFn,
  NoConversationError,
  RevivalPlan,
} from "./types";

export interface HostedSessionDeps extends PiRuntimeDeps {
  getClient: () => ManagerClient | null;
  getHome: () => string;
  /**
   * Whether the child ever returned a result, so a session file must exist.
   * Assumed so when absent.
   */
  hadConversation?: (childId: string) => boolean;
  /** The child answered. Called again on a later event until it returns true. */
  noteConversation?: (childId: string) => boolean;
  /** This extension's entry file, passed to the child with -e. */
  extensionEntry: string;
  piCommand?: string | null;
  trustProject?: boolean;
}

interface HostingView {
  residency: string;
  activity: string;
  driver: string;
  cacheExpiresAt?: number;
  sessionFile?: string;
  sessionId?: string;
}

type InputOp = "prompt" | "prompt_steer" | "prompt_follow";

/** A child the daemon no longer knows, being created again. */
interface Recreation {
  lastFile?: string;
  plan?: RevivalPlan;
  /** What the text to deliver assumes; only `fresh` may go to a blank child. */
  conversation: Conversation;
  /** Set when the child was launched anew. */
  fresh?: boolean;
}

/**
 * One prompt whose turn the parent supervises.
 *
 * A prompt is not the same as its RPC acknowledgement: the daemon's cold
 * `get_state` handshake for a respawned parked child reports `idle` before the
 * prompt has run, and events may arrive before the RPC response. Completion is
 * therefore fenced by this turn's own `agent_start`/`agent_settled` lifecycle,
 * never by transport readiness.
 */
interface ActiveTurn {
  /** Resolves when this prompt's run lifecycle ends (or it was handled). */
  done: Promise<void>;
  resolve: () => void;
  /** The daemon's RPC response for the dispatch was processed. */
  accepted: boolean;
  /** `disposition` from that response (`started` | `queued` | `handled`). */
  disposition: string | undefined;
  /** A run for this turn is active (observed `agent_start`, or joined live). */
  sawStart: boolean;
  /** An `agent_settled` was observed and no newer run started since. */
  settled: boolean;
  /** The hosted process reported failure before the turn ended. */
  processFailed: boolean;
  /** The prompt was steered into a run already in flight (out-of-band work). */
  joinedRun: boolean;
}

/** Collects what stops a look from proving that there is no session file. */
type Unproven = (path: string, why: string, cause?: unknown) => void;

const isNotFound = (err: unknown): boolean => (err as NodeJS.ErrnoException | undefined)?.code === "ENOENT";

function sessionFileIn(dir: string, childId: string, accept: (file: string) => boolean = () => true, unproven?: Unproven): string | undefined {
  try {
    // pi names it `<timestamp>_<sessionId>.jsonl`; the newest wins.
    const names = readdirSync(dir).filter((file) => file.endsWith(`_${childId}.jsonl`)).sort().reverse();
    const name = names.find((file) => accept(join(dir, file)));
    return name === undefined ? undefined : join(dir, name);
  } catch (err) {
    if (!isNotFound(err)) unproven?.(dir, "it cannot be listed", err);
    return undefined;
  }
}

function sessionDirSetting(settingsFile: string): string | undefined {
  try {
    const value = (JSON.parse(readFileSync(settingsFile, "utf8")) as { sessionDir?: unknown }).sessionDir;
    return typeof value === "string" && value ? value : undefined;
  } catch {
    return undefined;
  }
}

/** PI_CODING_AGENT_SESSION_DIR, else the `sessionDir` setting; undefined when pi uses its per-cwd default. */
function configuredSessionDir(cwd: string, agentDir: string, envDir: string | undefined, trusted: boolean): string | undefined {
  const configured =
    envDir ||
    (trusted ? sessionDirSetting(join(cwd, CONFIG_DIR_NAME, "settings.json")) : undefined) ||
    sessionDirSetting(join(agentDir, "settings.json"));
  return configured ? resolve(cwd, configured.replace(/^~(?=$|[/\\])/, homedir())) : undefined;
}

/** Where pi started without `--session-dir` puts sessions: one flat directory, or per-cwd directories under it. */
export function defaultSessionRoot(cwd: string, agentDir: string, envDir: string | undefined, trusted: boolean): string {
  return configuredSessionDir(cwd, agentDir, envDir, trusted) ?? join(agentDir, "sessions");
}

interface SessionDir {
  dir: string;
  /** Only this cwd's sessions live there, so an id found in it is this child's. */
  ownCwd: boolean;
}

export interface SessionLookup {
  cwd: string;
  agentDir: string;
  envDir: string | undefined;
  trusted: boolean;
}

/**
 * Where a pi started without `--session-dir` keeps this cwd's sessions.
 * Read-only, and pi's own helper for the per-cwd directory is not used because
 * it creates the directory.
 */
function legacySessionDirs({ cwd, agentDir, envDir, trusted }: SessionLookup): SessionDir[] {
  const configured = configuredSessionDir(cwd, agentDir, envDir, trusted);
  if (configured) return [{ dir: configured, ownCwd: false }];
  // The child sees its cwd with symlinks resolved.
  return [...new Set([realCwd(cwd), resolve(cwd)])].map((dir) => ({
    dir: join(agentDir, "sessions", `--${dir.replace(/^[/\\]/, "").replace(/[/\\:]/g, "-")}--`),
    ownCwd: true,
  }));
}

function realCwd(cwd: string): string {
  try {
    return realpathSync(cwd);
  } catch {
    return resolve(cwd);
  }
}

/** The cwd pi recorded in a session file's header line. */
function sessionCwdOf(file: string, unproven: Unproven): string | undefined {
  let text: string;
  try {
    text = readFileSync(file, "utf8");
  } catch (err) {
    if (!isNotFound(err)) unproven(file, "it cannot be read", err);
    return undefined;
  }
  try {
    const header = JSON.parse(text.split("\n", 1)[0]!) as { cwd?: unknown };
    return typeof header.cwd === "string" ? header.cwd : undefined;
  } catch {
    return undefined;
  }
}

/** The dedicated directory for hosted children, shared by every cwd. */
const archiveDir = (home: string): string => join(home, "agents", "sessions");

/** Whether any session file on disk already carries this child id, so the id is taken. */
export function childSessionExists(home: string, childId: string, lookup: SessionLookup): boolean {
  return [archiveDir(home), ...legacySessionDirs(lookup).map((entry) => entry.dir)]
    .some((dir) => sessionFileIn(dir, childId) !== undefined);
}

/**
 * Whether `path` holds a conversation. pi re-initialises an empty file, so that
 * and a missing one hold none. Anything else that is not a readable size proves
 * neither, and is reported to `unproven`.
 */
function hasContent(path: string, unproven: Unproven): boolean {
  try {
    const stat = statSync(path);
    if (stat.isFile()) return stat.size > 0;
    unproven(path, "it is not a file");
  } catch (err) {
    if (!isNotFound(err)) unproven(path, "it cannot be read", err);
  }
  return false;
}

/**
 * The file an existing child reopens: archive first, then where it was before.
 * A known file name is the only one accepted; without it the id has to be
 * found among this cwd's sessions. `unproven` is set when none was found and
 * some place could not be ruled out.
 */
function resumeFile(home: string, childId: string, known: string | undefined, lookup: SessionLookup): { file?: string; unproven?: Error } {
  const dirs: SessionDir[] = [{ dir: archiveDir(home), ownCwd: false }, ...legacySessionDirs(lookup)];
  let failure: Error | undefined;
  const unproven: Unproven = (path, why, cause) => {
    const code = (cause as NodeJS.ErrnoException | undefined)?.code;
    failure ??= new Error(
      `subagent ${childId} was not started: whether it has a conversation cannot be told from ${path}: ${why}${code ? ` (${code})` : ""}`,
      { cause },
    );
  };
  const search = (): string | undefined => {
    if (known) {
      const name = basename(known);
      return [join(dirs[0]!.dir, name), known, ...dirs.slice(1).map((entry) => join(entry.dir, name))]
        .find((path) => hasContent(path, unproven));
    }
    const cwd = realCwd(lookup.cwd);
    for (const { dir, ownCwd } of dirs) {
      const found = sessionFileIn(dir, childId, (file) => {
        if (!hasContent(file, unproven)) return false;
        if (ownCwd) return true;
        const recorded = sessionCwdOf(file, unproven);
        return recorded !== undefined && realCwd(recorded) === cwd;
      }, unproven);
      if (found) return found;
    }
    return undefined;
  };
  const file = search();
  if (file !== undefined) return { file };
  return failure ? { unproven: failure } : {};
}

/**
 * The one look at the evidence for reviving a child. A turn the daemon reports
 * is noted at once: its control record can be evicted at any later time.
 */
export async function planRevival(
  client: ManagerClient | null,
  home: string,
  childId: string,
  lastFile: string | undefined,
  lookup: SessionLookup,
  record: Pick<HostedSessionDeps, "hadConversation" | "noteConversation">,
): Promise<RevivalPlan> {
  const connected = await client?.ensureAvailable().catch(() => false);
  const hosted = (connected ? await client!.hostedLookup({ sessionId: childId }).catch(() => null) : null) ?? null;
  if (hosted?.had_turn === true) record.noteConversation?.(childId);
  const known = typeof hosted?.session_file === "string" ? hosted.session_file : lastFile;
  const { file, unproven } = resumeFile(home, childId, known, lookup);
  return {
    ...(unproven ? { unproven } : {}),
    hadTurn: hosted?.had_turn === true || (record.hadConversation?.(childId) ?? true),
    file,
    ...(file === undefined && hosted?.residency === "warm" ? { warm: hosted } : {}),
  };
}

export function createHostedSessionFn(deps: HostedSessionDeps): CreateSessionFn {
  return async (req) => {
    const client = deps.getClient();
    if (!client || !(await client.ensureAvailable())) {
      throw new Error("pi-famulus daemon is not connected; a subagent needs it to run pi --mode rpc.");
    }
    client.requireHostedProtocol();
    const pi = resolvePiArgv(deps.piCommand);
    if ("error" in pi) throw new Error(pi.error);
    const model = resolveChildModel(deps, req);
    const thinking =
      model.thinkingOverride ?? req.agent.thinking ?? deps.getParentThinkingLevel() ?? "off";
    const cwd = deps.getCwd();
    const promptPath = join(deps.getHome(), "agents", "prompts");
    const promptFile = join(promptPath, `${req.childId}.md`);
    // Keep subagent Pi session JSONLs in a dedicated directory under famulus
    // home (governed by `subagentSessionRetention`, default 60d) so ephemeral
    // subagents never pollute the user's `~/.pi/agent/sessions/` or `pi -r`.
    const sessionDir = archiveDir(deps.getHome());
    const lookup: SessionLookup = {
      cwd,
      agentDir: deps.getAgentDir?.() ?? getAgentDir(),
      envDir: process.env.PI_CODING_AGENT_SESSION_DIR,
      trusted: deps.getProjectTrusted?.() === true,
    };
    // A resume, including re-creating an evicted child, launches only a child
    // with no conversation to lose: `--session-id` starts it with no memory.
    let exists = req.resume !== undefined;
    const inherited = parentResourceArgs();
    const extensionPaths = inherited.filter((_, i) => inherited[i - 1] === "-e");
    const alreadyLoadsUs = extensionPaths.some((path) => path === deps.extensionEntry);
    const trustInherited = inherited.some((arg) => arg === "-a" || arg === "--approve" || arg === "-na" || arg === "--no-approve");
    const argvFor = (session: string[]) => [
      ...pi.argv,
      "--mode", "rpc",
      ...session,
      "--name", `${req.agent.name}: ${req.name}`,
      ...inherited,
      ...(alreadyLoadsUs ? [] : ["-e", deps.extensionEntry]),
      ...(model.model ? ["--model", `${model.model.provider}/${model.model.id}`] : []),
      "--thinking", String(thinking),
      "--append-system-prompt", promptFile,
      ...(trustInherited ? [] : [deps.getProjectTrusted?.() ? "-a" : "-na"]),
      ...(req.agent.tools ? ["--tools", hostedChildTools(req.agent.tools).join(",")] : []),
    ];
    const env = { ...process.env } as Record<string, string>;
    // A child must not inherit the pane's Herdr identity: the pane's status
    // is reported by the root session (herdr-status.ts), and a child holding
    // HERDR_SOCKET_PATH/HERDR_PANE_ID could write to the parent's pane.
    delete env.HERDR_ENV;
    delete env.HERDR_SOCKET_PATH;
    delete env.HERDR_PANE_ID;
    if (req.agent.tools) env.PI_FAMULUS_CHILD_TOOLS = hostedChildTools(req.agent.tools).join(",");
    env.PI_FAMULUS_CHILD_RUN = req.runId;
    env.PI_FAMULUS_CHILD_NAME = req.name;
    // Also re-creates a child whose record the daemon evicted, which deletes
    // its prompt file along with it.
    // `again` is set when the daemon no longer knows a child of this session.
    const spawn = async (again?: Recreation): Promise<Record<string, unknown>> => {
      const intent: Conversation = again ? again.conversation : req.conversation ?? "required";
      let session = ["--session-dir", sessionDir, "--session-id", req.childId];
      let sessionFile: string | undefined;
      if (exists) {
        const carried = again ? again.plan : req.resume?.plan;
        const plan = carried ?? await planRevival(
          client, deps.getHome(), req.childId, again?.lastFile ?? req.resume?.sessionFile, lookup, deps,
        );
        const refuse = (reason: string) => new Error(`subagent ${req.childId} was not started: ${reason}`);
        if (plan.file) {
          let cannot = "is gone or empty";
          if (!hasContent(plan.file, (_path, why) => { cannot = `cannot be opened: ${why}`; })) {
            throw refuse(`its session file ${plan.file} ${cannot}`);
          }
          session = ["--session", plan.file];
          sessionFile = plan.file;
        } else if (plan.warm) {
          if (carried && again) throw refuse("the process the message was meant for is gone");
          // A process the daemon still runs needs watching, not starting.
          await client.agentWatch(req.childId);
          return plan.warm;
        } else if (plan.unproven) {
          // Neither gone nor new until the file can be looked at.
          throw plan.unproven;
        } else if (plan.hadTurn || (deps.hadConversation?.(req.childId) ?? true)) {
          // pi creates the file only once a conversation starts, so a child
          // that never answered keeps the launch arguments.
          throw new ConversationGoneError(req.childId);
        } else if (intent !== "fresh") {
          throw new NoConversationError(req.childId);
        } else if (again) {
          again.fresh = true;
        }
      }
      mkdirSync(promptPath, { recursive: true });
      writeFileSync(promptFile, req.agent.systemPrompt);
      mkdirSync(sessionDir, { recursive: true });
      const spawned = await client.agentSpawn({
        childId: req.childId,
        runId: req.runId,
        name: req.name,
        argv: argvFor(session),
        sessionFile,
        cwd,
        env,
        // A spawn that names a file reopens it, whatever the text assumes.
        conversation: sessionFile === undefined ? intent : "required",
      }).catch((err: unknown) => {
        const reason = refusal(err) ?? (err instanceof Error ? err.message : String(err));
        throw new Error(`subagent ${req.childId} was not started: ${reason}`, { cause: err });
      });
      exists = true;
      await client.agentWatch(req.childId);
      return spawned;
    };
    const spawned = await spawn();
    const warning = model.warning;
    const session = new HostedRpcSession(client, req.childId, spawn, {
      warning,
      resolvedModel: model.model ? `${model.model.provider}/${model.model.id}` : undefined,
      effectiveThinkingLevel: typeof thinking === "string" ? thinking : undefined,
      sessionFile: typeof spawned.session_file === "string" ? spawned.session_file : undefined,
      sessionId: typeof spawned.session_id === "string" ? spawned.session_id : req.childId,
      hadTurn: spawned.had_turn === true,
      activity: typeof spawned.activity === "string" ? spawned.activity : undefined,
      onConversation: () => deps.noteConversation?.(req.childId) ?? true,
    });
    if (req.resume?.plan) session.carryRevival(req.resume.plan);
    return session;
  };
}

/** What the daemon's refusal of a request's `conversation` means; it delivered nothing. */
function refusal(err: unknown): string | undefined {
  const { code, message } = (err ?? {}) as { code?: unknown; message?: unknown };
  const why =
    code === "E_NO_SESSION" ? "the daemon holds no conversation of it to continue"
    : code === "E_SESSION_EXISTS" ? "it already has a conversation, so its task was not sent again"
    : undefined;
  return why && `nothing was delivered because ${why} (${String(message)}). Resume it to try again from its current state.`;
}

function isUnknownChild(err: unknown): boolean {
  const { code, message } = (err ?? {}) as { code?: unknown; message?: unknown };
  return code === "E_NOT_FOUND" && message === "unknown child";
}

class HostedRpcSession implements ChildSessionAdapter {
  readonly warning?: string;
  readonly resolvedModel?: string;
  readonly effectiveThinkingLevel?: string;
  private readonly listeners = new Set<(event: ChildSessionEvent) => void>();
  private readonly unsubscribe: () => void;
  private streaming = false;
  private lastText = "";
  private lastFailure: { stopReason: "error" | "aborted"; errorMessage?: string } | undefined;
  private turns: { role: string; text: string; seq: number }[] = [];
  private nextTurnSeq = 0;
  private usage: ChildTokenUsage = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 };
  /** The prompt turn awaiting its own completion; null between turns. */
  private activeTurn: ActiveTurn | null = null;
  private hostingView: HostingView;
  private disposed = false;
  /** Re-creating an evicted child failed; cleared when a later attempt works. */
  private lost = false;
  private gone = false;
  private answerSeen = false;
  private answerRecorded = false;
  /** False when the answer could not be recorded, so it is tried again. */
  private readonly onConversation: () => boolean;
  /** Counts hosting reports, so a slow reply cannot overwrite a newer one. */
  private stateReports = 0;
  private recreating: Promise<boolean> | null = null;
  private revival: RevivalPlan | undefined;

  constructor(
    private readonly client: ManagerClient,
    private readonly childId: string,
    private readonly spawn: (again: Recreation) => Promise<Record<string, unknown>>,
    init: { warning?: string; resolvedModel?: string; effectiveThinkingLevel?: string; sessionFile?: string; sessionId?: string; activity?: string; hadTurn: boolean; onConversation: () => boolean },
  ) {
    this.onConversation = init.onConversation;
    this.warning = init.warning;
    this.resolvedModel = init.resolvedModel;
    this.effectiveThinkingLevel = init.effectiveThinkingLevel;
    const activity = init.activity ?? "starting";
    this.hostingView = {
      residency: "warm",
      activity,
      driver: "parent",
      sessionFile: init.sessionFile,
      sessionId: init.sessionId,
    };
    if (activity === "running") this.streaming = true;
    this.noteAnswer(init.hadTurn, true);
    this.unsubscribe = this.client.onEvent((event) => this.onManagerEvent(event as ManagerEvent & Record<string, unknown>));
  }

  carryRevival(plan: RevivalPlan): void {
    this.revival = plan;
  }

  hosting(): HostingView {
    return { ...this.hostingView };
  }

  async prompt(text: string, conversation: Conversation = "required"): Promise<void> {
    // A run already in flight is not ours: a user/UI attach or a sibling drove
    // it. Steering delivers this prompt into that run, and its settle is this
    // turn's completion — returning early would report the child finished while
    // the run is still executing.
    const joinedRun = this.streaming;
    // A new prompt supersedes any turn still armed (defensive: the runner
    // serializes generations, so this should not happen).
    if (this.activeTurn) this.finishTurn(this.activeTurn);
    const turn = this.beginTurn(joinedRun);
    try {
      // Re-read on a retry: a re-created child has no run to join.
      const response = await this.input(() => (turn.joinedRun ? "prompt_steer" : "prompt"), text, conversation, () => this.activeTurn === turn);
      this.acceptPrompt(turn, response);
    } catch (err) {
      this.finishTurn(turn);
      throw err;
    } finally {
      this.revival = undefined;
    }
    await turn.done;
  }

  async steer(text: string): Promise<void> {
    await this.input("prompt_steer", text, "required");
  }

  async followUp(text: string): Promise<void> {
    await this.input("prompt_follow", text, "required");
  }

  resumable(): boolean {
    return !this.lost;
  }

  conversationGone(): boolean {
    return this.gone;
  }

  /**
   * Send input, re-creating a child the daemon no longer knows (it drops old
   * parked records without a notice). One re-creation and one retry.
   */
  private async input(
    op: InputOp | (() => InputOp),
    text: string,
    conversation: Conversation,
    stillWanted = () => true,
  ): Promise<Record<string, unknown>> {
    const carriesTask = conversation === "fresh";
    const send = () =>
      this.client.agentInput(this.childId, typeof op === "function" ? op() : op, text, "parent", conversation).catch((err: unknown) => {
        const refused = refusal(err);
        throw refused ? new Error(`subagent ${this.childId}: ${refused}`, { cause: err }) : err;
      });
    try {
      return await send();
    } catch (err) {
      if (!isUnknownChild(err)) throw err;
    }
    // A message alone is not for a child another caller's text just launched.
    if ((await this.recreate(conversation)) && !carriesTask) throw new NoConversationError(this.childId);
    if (this.disposed || !stillWanted()) throw new Error(`subagent ${this.childId} turn ended while it was being re-created`);
    return await send();
  }

  private recreate(conversation: Conversation): Promise<boolean> {
    this.recreating ??= (async () => {
      try {
        const again: Recreation = { lastFile: this.hostingView.sessionFile, plan: this.revival, conversation };
        const spawned = await this.spawn(again);
        this.noteAnswer(spawned.had_turn === true, true);
        this.stateReports++;
        this.lost = false;
        this.gone = false;
        this.streaming = false;
        // The run a waiting prompt meant to join died with the old process.
        if (this.activeTurn) Object.assign(this.activeTurn, { joinedRun: false, sawStart: false, settled: false });
        this.hostingView = {
          ...this.hostingView,
          residency: "warm",
          activity: typeof spawned.activity === "string" ? spawned.activity : "starting",
          ...(typeof spawned.session_file === "string" ? { sessionFile: spawned.session_file } : {}),
        };
        return again.fresh === true;
      } catch (err) {
        if (err instanceof NoConversationError) {
          // The run died with its process. The session stays resumable.
          this.hostingView.residency = "none";
          if (this.activeTurn) {
            this.lastFailure = { stopReason: "error", errorMessage: err.message };
            this.finishTurn(this.activeTurn);
          }
          throw err;
        }
        this.lost = true;
        this.gone = err instanceof ConversationGoneError;
        this.hostingView.residency = "none";
        const reason = err instanceof Error ? err.message : String(err);
        throw new Error(`subagent ${this.childId} cannot be resumed: the daemon no longer holds it and re-creating it failed: ${reason}`);
      } finally {
        this.recreating = null;
      }
    })();
    return this.recreating;
  }

  async abort(): Promise<void> {
    try {
      await this.client.agentInput(this.childId, "abort", "", "parent", "required");
    } finally {
      // The abort response is sent after the child became idle, so the turn can
      // end now; its `agent_settled` is already drained or no longer relevant.
      // A failed abort (dead child) must not leave the turn supervised forever.
      this.streaming = false;
      if (this.activeTurn) this.finishTurn(this.activeTurn);
    }
  }

  async park(): Promise<void> {
    const reported = this.stateReports;
    try {
      await this.client.agentPark(this.childId);
    } catch (err) {
      if (!isUnknownChild(err)) throw err;
      // Evicted: there is no process to park. The next input re-creates it.
      if (this.stateReports === reported) this.hostingView.residency = "none";
      return;
    }
    if (this.stateReports === reported) this.hostingView.residency = "parked";
  }

  async waitForIdle(): Promise<void> {
    const turn = this.activeTurn;
    if (!turn || !this.streaming) return;
    await turn.done;
  }

  async joinLiveRun(): Promise<void> {
    const live =
      this.streaming || this.hostingView.activity === "running" || this.hostingView.activity === "starting";
    if (!live) return;
    this.streaming = true;
    const turn = this.beginTurn(true);
    turn.accepted = true;
    turn.disposition = "queued";
    this.maybeFinishTurn(turn);
    await turn.done;
  }

  getLastAssistantText(): string | undefined {
    return this.lastText || undefined;
  }

  getLastAssistantFailure(): { stopReason: "error" | "aborted"; errorMessage?: string } | undefined {
    return this.lastFailure;
  }

  getConversation() {
    return this.turns.map((turn) => ({ ...turn }));
  }

  tokenUsage(): ChildTokenUsage {
    return { ...this.usage };
  }

  isStreaming(): boolean {
    return this.streaming;
  }

  subscribe(listener: (event: ChildSessionEvent) => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.unsubscribe();
    // Otherwise the daemon keeps pushing this child's events to the connection.
    if (this.client.isAvailable()) void this.client.agentUnwatch(this.childId).catch(() => {});
    if (this.activeTurn) this.finishTurn(this.activeTurn);
  }

  /**
   * Put a sign that the child has answered on its record, from whatever carries
   * it. Until that write works, `retry` says whether to try again now.
   */
  private noteAnswer(sign: boolean, retry: boolean): void {
    const first = sign && !this.answerSeen;
    this.answerSeen ||= sign;
    if (this.answerSeen && !this.answerRecorded && (first || retry)) this.answerRecorded = this.onConversation();
  }

  private beginTurn(joinedRun: boolean): ActiveTurn {
    let resolve!: () => void;
    const done = new Promise<void>((res) => {
      resolve = res;
    });
    // Failure/result state is turn-scoped: the previous turn's abort error must
    // not describe this one.
    this.lastFailure = undefined;
    const turn: ActiveTurn = {
      done,
      resolve,
      accepted: false,
      disposition: undefined,
      sawStart: joinedRun,
      settled: false,
      processFailed: false,
      joinedRun,
    };
    this.activeTurn = turn;
    return turn;
  }

  /** Apply the prompt RPC's disposition, then wait or finish accordingly. */
  private acceptPrompt(turn: ActiveTurn, response: Record<string, unknown>): void {
    if (this.activeTurn !== turn) return;
    turn.accepted = true;
    turn.disposition = typeof response.disposition === "string" ? response.disposition : undefined;
    if (turn.disposition === "handled" && !turn.joinedRun) {
      // An extension command or input handler consumed the prompt: no run
      // starts for it, so there is nothing to wait for. A handled prompt that
      // was steered into a live run still waits for that run to end.
      this.streaming = false;
      this.finishTurn(turn);
      return;
    }
    if (turn.disposition === "queued") {
      // The prompt joined a run that was already streaming (our view said
      // idle). That run's `agent_settled` is this turn's completion.
      turn.sawStart = true;
    }
    if (turn.processFailed) {
      this.lastFailure = { stopReason: "error", errorMessage: "hosted child process failed" };
      this.finishTurn(turn);
      return;
    }
    this.maybeFinishTurn(turn);
  }

  private maybeFinishTurn(turn: ActiveTurn): void {
    if (this.activeTurn !== turn || !turn.accepted || !turn.settled) return;
    // `started` (or a legacy response without a disposition) must have shown a
    // run start after this turn was armed: a stale `agent_settled` from the
    // previous generation is not this prompt's completion.
    if (turn.disposition !== "queued" && !turn.sawStart) return;
    this.finishTurn(turn);
  }

  private finishTurn(turn: ActiveTurn): void {
    if (this.activeTurn !== turn) return;
    this.activeTurn = null;
    this.streaming = false;
    turn.resolve();
  }

  private onManagerEvent(event: ManagerEvent & Record<string, unknown>): void {
    if (event.child_id !== this.childId) return;
    if (event.event === "agent_state") {
      this.stateReports++;
      // The daemon repeats its state after every record, so a failed write
      // waits for the state to change.
      this.noteAnswer(
        event.had_turn === true,
        event.activity !== this.hostingView.activity || event.residency !== this.hostingView.residency,
      );
      this.hostingView = {
        residency: String(event.residency ?? this.hostingView.residency),
        activity: String(event.activity ?? this.hostingView.activity),
        driver: String(event.driver ?? this.hostingView.driver),
        cacheExpiresAt: typeof event.cache_expires_at === "number" ? event.cache_expires_at : this.hostingView.cacheExpiresAt,
        sessionFile: typeof event.session_file === "string" ? event.session_file : this.hostingView.sessionFile,
        sessionId: typeof event.session_id === "string" ? event.session_id : this.hostingView.sessionId,
      };
      if (event.activity === "running") this.streaming = true;
      if (event.activity === "idle") {
        // Transport/process readiness, not turn completion: a respawned parked
        // child reports idle from its cold get_state handshake before the
        // resumed prompt has run. Completion comes from `agent_settled`.
        this.streaming = false;
        return;
      }
      if (event.activity === "failed") {
        this.streaming = false;
        // Explicit process failure is a real terminal signal even before the
        // run starts (the daemon filters stale generations). Before the RPC
        // response the failure is held on the turn and applied on acceptance,
        // so an accepted prompt cannot wait forever for a settle that will
        // never come.
        const turn = this.activeTurn;
        if (turn) {
          turn.processFailed = true;
          if (turn.accepted) {
            this.lastFailure = { stopReason: "error", errorMessage: "hosted child process failed" };
            this.finishTurn(turn);
          }
        }
      }
      return;
    }
    if (event.event !== "agent_rpc" || !event.record || typeof event.record !== "object") return;
    const record = event.record as {
      type?: string;
      message?: {
        role?: string;
        content?: { type?: string; text?: string }[];
        usage?: Record<string, unknown>;
        stopReason?: string;
        errorMessage?: string;
      };
      toolCallId?: string;
      toolName?: string;
      args?: unknown;
      isError?: boolean;
      original_type?: string;
      payload_truncated?: boolean;
    };
    // An older daemon replaces an oversized event, ids and all, with this.
    const unidentified = record.type === "truncated" && record.original_type === "tool_execution_end";
    const type = record.type ?? "";
    if (type === "agent_start") {
      this.streaming = true;
      const turn = this.activeTurn;
      if (turn) {
        turn.sawStart = true;
        // A run that starts after a settle means the record was not terminal
        // for this prompt (Pi is still working), so it cannot close the turn.
        turn.settled = false;
      }
    }
    if (type === "agent_settled") {
      this.streaming = false;
      const turn = this.activeTurn;
      if (turn) {
        turn.settled = true;
        this.maybeFinishTurn(turn);
      }
    }
    // Whoever drove the run, an answer is a conversation to lose. A truncated
    // message may have lost all of its content.
    const answer = type === "message_end" && record.message?.role === "assistant" &&
      (record.payload_truncated === true ||
        (record.message.content ?? []).some((part) => part.type === "toolCall" || Boolean(part.text)));
    // A failed write is retried on a later event, but not on every delta.
    this.noteAnswer(
      answer || unidentified || type === "tool_execution_start" || type === "tool_execution_end",
      !type.endsWith("_update"),
    );
    // Content bookkeeping belongs only to work the parent is supervising: a
    // late record from a drained generation must not rewrite this turn.
    const owned = this.streaming || this.activeTurn?.sawStart === true;
    const pushTurn = (role: string, text: string) => {
      this.turns.push({ role, text, seq: this.nextTurnSeq++ });
      if (this.turns.length > 200) {
        this.turns.splice(0, this.turns.length - 200);
      }
    };
    if (owned && type === "message_end" && record.message?.role === "assistant") {
      const text = (record.message.content ?? []).map((part) => part.text ?? "").join("");
      if (text) {
        this.lastText = text;
        pushTurn("assistant", text);
      }
      const stopReason = record.message.stopReason;
      if (stopReason === "error" || stopReason === "aborted") {
        this.lastFailure = {
          stopReason,
          ...(record.message.errorMessage ? { errorMessage: record.message.errorMessage } : {}),
        };
        if (record.message.errorMessage) {
          pushTurn("assistant error", record.message.errorMessage);
        }
      } else {
        this.lastFailure = undefined;
      }
      const usage = record.message.usage;
      if (usage) {
        this.usage.input += num(usage.input);
        this.usage.output += num(usage.output);
        this.usage.cacheRead += num(usage.cacheRead);
        this.usage.cacheWrite += num(usage.cacheWrite);
      }
    }
    if (owned && type === "message_end" && record.message?.role === "user") {
      const text = (record.message.content ?? []).map((part) => part.text ?? "").join("");
      if (text) pushTurn("user", text);
    }
    if (owned && type === "tool_execution_end") {
      const name = record.toolName ?? "tool";
      const text = record.args === undefined ? name : `${name} ${JSON.stringify(record.args)}`;
      pushTurn(record.isError ? `tool ${name} error` : `tool ${name}`, text);
    }
    const adapted: ChildSessionEvent = {
      type: unidentified ? "tool_execution_end" : type,
      ...(unidentified ? { unidentified } : {}),
      ...(record.message?.role ? { role: record.message.role } : {}),
      ...(record.toolCallId ? { toolCallId: record.toolCallId } : {}),
      ...(record.toolName ? { toolName: record.toolName } : {}),
      ...(record.args !== undefined ? { args: record.args } : {}),
      ...(record.isError !== undefined ? { isError: record.isError } : {}),
    };
    for (const listener of this.listeners) listener(adapted);
  }
}

function num(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) ? value : 0;
}

const SUPERVISOR_TOOLS = ["contact_supervisor", "agent_message"];

/** Agent allowlists still keep the two supervisor tools. */
export function hostedChildTools(tools: string[]): string[] {
  const kept = new Set(tools);
  for (const name of SUPERVISOR_TOOLS) kept.add(name);
  return [...kept];
}

/** Request id for a child→parent decision. */
export function newCommsRequestId(): string {
  return `rq_${randomUUID().slice(0, 8)}`;
}
