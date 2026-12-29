/**
 * Taking over the children a session had when it last stopped (scale design
 * §10), run by run: the records still marked running or owing a notice. Every
 * child of a run is resolved before anything is written or reported, and a run
 * the daemon could not be asked about is left untouched for a later attempt.
 */
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import type { Clock, ClockTimer } from "../clock";
import type { ManagerClient } from "../manager-client";
import { AGENT_WORK_KINDS, type AgentDefinition, type AgentWorkKind, type ChildSessionAdapter } from "./types";
import {
  agentEndReason,
  isAgentStatusActive,
  loadAgentChildRecords,
  tailOf,
  writeAgentChildRecord,
  type AgentChildRecord,
} from "./agent-records";
import { isLiveChild, settledStatusOf, UNRECORDED_END, watchHostedChild } from "./hosted-session";
import type { SubagentRegistry } from "./registry";
import { priorChildOf } from "./stored-run";

const RETRY_MS = [1_000, 5_000, 30_000];

export interface AdoptDeps {
  home: string;
  sessionId: string;
  clock: Clock;
  manager: ManagerClient;
  registry: SubagentRegistry;
  timeoutMs: number;
  /** The session, its client or its registry is no longer this one. */
  replaced: () => boolean;
  /** Ids whose terminal notice is already in the session file. */
  noticed: () => Set<string>;
  resolveAgent: (name: string) => AgentDefinition;
  watchResume: (childId: string) => void;
  /** Sends the run's one completion notice, once no child of it is live. */
  reportRun: (runId: string) => void;
  warn: (error: unknown, record?: AgentChildRecord) => void;
}

export interface Adopter {
  /** Every run of the session. */
  start(): Promise<void>;
  /** The runs the daemon could not be asked about. */
  retry(): Promise<void>;
  /** Such a run is not to be settled by anyone else. */
  isDeferred(runId: string): boolean;
  stop(): void;
}

interface LiveChild {
  record: AgentChildRecord;
  session: ChildSessionAdapter;
}

const workKindOf = (record: AgentChildRecord): AgentWorkKind | undefined =>
  AGENT_WORK_KINDS.find((kind) => kind === record.work_kind);

export function createAdopter(deps: AdoptDeps): Adopter {
  const { manager, registry, home } = deps;
  const deferred = new Set<string>();
  let stopped = false;
  let timer: ClockTimer | null = null;
  let attempt = 0;
  let queue: Promise<void> = Promise.resolve();
  const gone = () => stopped || deps.replaced();

  /** The child's record as it ended, from the daemon's answer. */
  const endedBy = async (rec: AgentChildRecord, found: Record<string, unknown> | null): Promise<AgentChildRecord> => {
    let text = typeof found?.last_text === "string" ? found.last_text : "";
    if (found && !text && !rec.result_tail) {
      try {
        const stored = JSON.parse(await readFile(join(home, "agents", `${rec.child_id}.json`), "utf8")) as { last_text?: unknown };
        if (typeof stored.last_text === "string") text = stored.last_text;
      } catch {
        // No control record left.
      }
    }
    const settled = found ? settledStatusOf(found) : undefined;
    const status = settled ?? "interrupted";
    const error = status === "completed" ? undefined
      : rec.error ?? (status === "failed" ? "hosted child process failed"
        : !settled && found && text ? UNRECORDED_END : "parent session ended");
    return {
      ...rec,
      status,
      ended_at: rec.ended_at ?? deps.clock.now(),
      end_reason: agentEndReason(status, { error }),
      error,
      ...(text ? { result_tail: tailOf(text) } : {}),
    };
  };

  /** Throws when the daemon cannot be asked. */
  const resolveChild = async (rec: AgentChildRecord): Promise<LiveChild | AgentChildRecord> => {
    // A terminal record that owes a notice already says how the child ended.
    if (!isAgentStatusActive(rec.status)) return rec;
    let found = await manager.hostedLookup({ sessionId: rec.child_id });
    if (found && isLiveChild(found)) {
      // Listen first, then ask again: it may have ended in between.
      const session = await watchHostedChild(manager, rec.child_id, { resolvedModel: rec.model });
      try {
        found = await manager.hostedLookup({ sessionId: rec.child_id });
      } catch (error) {
        void session.dispose();
        throw error;
      }
      if (found && isLiveChild(found)) return { record: rec, session };
      void session.dispose();
    }
    return endedBy(rec, found);
  };

  const attach = async ({ record: rec, session }: LiveChild): Promise<void> => {
    let agent: AgentDefinition;
    try {
      agent = deps.resolveAgent(rec.agent);
    } catch (error) {
      // Watching needs no definition; only its name is shown.
      deps.warn(error, rec);
      agent = { name: rec.agent, description: "", systemPrompt: "", source: "builtin" };
    }
    const workKind = workKindOf(rec);
    await registry.attachLiveChild({
      childId: rec.child_id,
      runId: rec.run_id,
      name: rec.name,
      prompt: rec.prompt_head ?? "",
      agent,
      model: rec.model,
      timeoutMs: deps.timeoutMs,
      depth: 1,
      session,
      ...(workKind ? { workKind } : {}),
    });
    deps.watchResume(rec.child_id);
  };

  const takeOver = async (runId: string, records: AgentChildRecord[]): Promise<void> => {
    const owed = records.filter((r) => isAgentStatusActive(r.status) || r.wake_due === true);
    // A run the registry holds was launched or taken over here already.
    if (owed.length === 0 || registry.get(runId)) return;
    const noticed = deps.noticed();
    const told = (r: AgentChildRecord): boolean => {
      const turn = r.turn ?? 1;
      const runChild = `${r.run_id}:${r.child_id}`;
      return noticed.has(`${runChild}:${turn}`) || (turn === 1 && (noticed.has(runChild) || noticed.has(r.child_id)));
    };

    const live: LiveChild[] = [];
    const ended: AgentChildRecord[] = [];
    try {
      for (const rec of owed) {
        const resolved = await resolveChild(rec);
        if (gone()) break;
        if ("session" in resolved) live.push(resolved);
        else ended.push(resolved);
      }
    } catch (error) {
      for (const child of live) void child.session.dispose();
      if (gone()) return;
      deps.warn(error, owed[0]);
      deferred.add(runId);
      return;
    }
    if (gone()) {
      for (const child of live) void child.session.dispose();
      return;
    }

    // The session file has the notice of every child: only the flags are left.
    const news = live.length > 0 || !owed.every(told);
    for (const rec of ended) {
      try {
        // Ahead of the report, which may wait for a live sibling.
        writeAgentChildRecord(home, { ...rec, wake_due: news });
      } catch (error) {
        deps.warn(error, rec);
      }
    }
    if (!news) return;

    // All are registered before any is attached, so the run never looks finished early.
    for (const rec of records) {
      const running = live.some((child) => child.record === rec);
      const settled = ended.find((r) => r.child_id === rec.child_id) ?? rec;
      registry.adoptExisting({
        runId,
        childId: rec.child_id,
        name: rec.name,
        agent: rec.agent,
        workKind: workKindOf(rec),
        startedAt: rec.started_at,
        prompt: rec.prompt_head,
        live: running,
        prior: priorChildOf(settled),
      });
    }
    for (const child of live) {
      try {
        await attach(child);
      } catch (error) {
        deps.warn(error, child.record);
      }
    }
    if (!gone()) deps.reportRun(runId);
  };

  const pass = async (only?: ReadonlySet<string>): Promise<void> => {
    if (gone() || !manager.isAvailable()) return;
    const runs = new Map<string, AgentChildRecord[]>();
    for (const rec of loadAgentChildRecords(home, { sessionId: deps.sessionId, includeTerminal: true })) {
      runs.set(rec.run_id, [...(runs.get(rec.run_id) ?? []), rec]);
    }
    for (const [runId, records] of runs) {
      if (gone()) return;
      if (only && !only.has(runId)) continue;
      deferred.delete(runId);
      try {
        await takeOver(runId, records.sort((a, b) => a.started_at - b.started_at));
      } catch (error) {
        // One bad run must not stop the others.
        deps.warn(error, records[0]);
      }
    }
  };

  const schedule = (): void => {
    if (gone() || timer !== null || deferred.size === 0 || attempt >= RETRY_MS.length) return;
    timer = deps.clock.setTimeout(() => {
      timer = null;
      void run(new Set(deferred));
    }, RETRY_MS[attempt++]);
    deps.clock.unref?.(timer);
  };

  const run = (only?: ReadonlySet<string>): Promise<void> => {
    queue = queue.then(() => pass(only)).catch((error) => deps.warn(error)).then(schedule);
    return queue;
  };

  return {
    start: () => run(),
    retry: () => queue.then(() => (deferred.size > 0 ? run(new Set(deferred)) : undefined)),
    isDeferred: (runId) => deferred.has(runId),
    stop: () => {
      stopped = true;
      if (timer !== null) deps.clock.clearTimeout(timer);
      timer = null;
    },
  };
}
