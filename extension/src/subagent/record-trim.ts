/**
 * Removing finished agent records and their transcripts, in the session this
 * process owns (scale design §7.7). The daemon removes only whole session
 * directories.
 */
import { readFileSync, rmSync } from "node:fs";
import type { Clock } from "../clock.ts";
import { famulusPaths } from "../config.ts";
import { agentRecordPath, isAgentStatusActive, loadAgentChildRecords, type AgentChildRecord } from "./agent-records.ts";
import { transcriptPath } from "./transcript.ts";

const TRIM_INTERVAL_MS = 5 * 60_000;
const MAX_FINISHED_RECORDS = 200;
const DEFAULT_RETENTION_MS = 24 * 3_600_000;
const DURATION_UNIT_MS = { ms: 1, s: 1000, m: 60_000, h: 3_600_000, d: 86_400_000 };

export interface TrimDeps {
  home: string;
  sessionId: string;
  now: () => number;
  /** Connected, and no other connection has taken the session over. */
  mayTrim: () => boolean;
  holdsRun: (runId: string) => boolean;
  /** The children the daemon lists as alive; undefined or a rejection: unknown. */
  warmChildren: () => Promise<readonly string[] | undefined>;
}

/** `finishedAgentRetention`, written as the daemon's durations are. */
function retentionMs(home: string): number {
  try {
    const value = (JSON.parse(readFileSync(famulusPaths(home).config, "utf8")) as { finishedAgentRetention?: unknown })
      .finishedAgentRetention;
    const match = typeof value === "string" ? /^(\d+)(ms|s|m|h|d)?$/.exec(value.trim()) : null;
    if (match) return Number(match[1]) * DURATION_UNIT_MS[(match[2] ?? "s") as keyof typeof DURATION_UNIT_MS];
  } catch {
    // No config, or an unreadable one: the default.
  }
  return DEFAULT_RETENTION_MS;
}

/** Only "no such process" shows a writer is gone; a record without a usable stamp has an unknown one. */
function writerMayBeAlive(pid: number | undefined): boolean {
  if (pid === process.pid) return false;
  if (typeof pid !== "number" || !Number.isInteger(pid) || pid <= 0) return true;
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code !== "ESRCH";
  }
}

const endedAt = (record: AgentChildRecord): number => record.ended_at ?? record.started_at;

/** One round. Nothing is removed unless the daemon says which children are alive. */
export async function trimAgentRecords(deps: TrimDeps): Promise<void> {
  if (!deps.mayTrim()) return;
  const warm = await deps.warmChildren().catch(() => undefined);
  if (!warm || !deps.mayTrim()) return;
  // Read after the reply, with nothing awaited from here to the removals.
  const records = loadAgentChildRecords(deps.home, { sessionId: deps.sessionId, includeTerminal: true });
  const unfinishedRuns = new Set(records.filter((r) => isAgentStatusActive(r.status)).map((r) => r.run_id));
  const retention = retentionMs(deps.home);
  const due = records
    .filter((r) => !isAgentStatusActive(r.status))
    .sort((a, b) => endedAt(b) - endedAt(a))
    .filter((r, newer) => newer >= MAX_FINISHED_RECORDS || deps.now() - endedAt(r) >= retention)
    .filter((r) =>
      r.wake_due !== true
      && !deps.holdsRun(r.run_id)
      && !unfinishedRuns.has(r.run_id)
      && !writerMayBeAlive(r.writer_pid)
      && !warm.includes(r.child_id));
  for (const record of due) {
    try {
      // The transcript first: a record left behind is trimmed again.
      rmSync(transcriptPath(deps.home, deps.sessionId, record.child_id), { force: true });
      rmSync(agentRecordPath(deps.home, deps.sessionId, record.child_id), { force: true });
    } catch {
      // The next round retries.
    }
  }
}

/** One round when first started, then one every five minutes until stopped. */
export function createRecordTrimmer(deps: TrimDeps, clock: Clock): { start(): void; stop(): void } {
  let started = false;
  let stopped = false;
  let timer: unknown;
  const round = async (): Promise<void> => {
    try {
      await trimAgentRecords({ ...deps, mayTrim: () => !stopped && deps.mayTrim() });
    } catch {
      // Retention must not disturb the session.
    }
    if (stopped) return;
    timer = clock.setTimeout(() => void round(), TRIM_INTERVAL_MS);
    clock.unref?.(timer);
  };
  return {
    start: () => {
      if (started || stopped) return;
      started = true;
      void round();
    },
    stop: () => {
      stopped = true;
      if (timer !== undefined) clock.clearTimeout(timer);
    },
  };
}
