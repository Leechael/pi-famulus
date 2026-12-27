/**
 * Removing finished agent records and their transcripts. The daemon removes
 * only whole session directories; this is the one place a single record is
 * deleted, and only in the session this process owns.
 */
import { unlinkSync } from "node:fs";
import { realClock, type Clock } from "../clock";
import { parseDuration } from "../config";
import { readConfig } from "../tui/famulus-settings";
import { agentRecordPath, isAgentStatusActive, loadAgentChildRecords, type AgentChildRecord } from "./agent-records";
import { transcriptPath } from "./transcript";

export const TRIM_INTERVAL_MS = 5 * 60_000;
const MAX_FINISHED_RECORDS = 200;
/** A record without a writer stamp may belong to an older extension still running. */
const UNSTAMPED_MIN_AGE_MS = 24 * 3_600_000;
const DEFAULT_RETENTION_MS = 24 * 3_600_000;

/** `finishedAgentRetention` as the daemon reads it; anything it rejects means its default. */
export function finishedAgentRetentionMs(configPath: string): number {
  try {
    const value = readConfig(configPath).finishedAgentRetention;
    const parsed = typeof value === "string" ? parseDuration(value) : undefined;
    if (parsed !== undefined) return parsed;
  } catch {
    // An unreadable config means the daemon runs with its default too.
  }
  return DEFAULT_RETENTION_MS;
}

export interface TrimDeps {
  home: string;
  sessionId: string;
  /** This instance's identity, compared with a record's `writer_pid`. */
  pid: number;
  isPidAlive?: (pid: number) => boolean;
  now: () => number;
  retentionMs: () => number;
  /** False unless this process is connected, greeted and still owns the session. */
  fenced: () => boolean;
  inRegistry: (runId: string) => boolean;
  holdsWarm: (childId: string) => boolean;
  /** The children the daemon holds warm; undefined or a rejection: unknown. */
  warmChildren: () => Promise<readonly string[] | undefined>;
  forget: (childId: string) => void;
}

/** Only "no such process" proves a writer dead. */
function pidAlive(pid: number): boolean {
  if (!Number.isInteger(pid) || pid <= 0) return true;
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code !== "ESRCH";
  }
}

const endedAt = (rec: AgentChildRecord): number => rec.ended_at ?? rec.started_at;

/** The records that may be removed as they stand on disk, newest first. */
function trimmable(deps: TrimDeps): AgentChildRecord[] {
  const alive = deps.isPidAlive ?? pidAlive;
  const records = loadAgentChildRecords(deps.home, { sessionId: deps.sessionId, includeTerminal: true });
  const unfinishedRuns = new Set(records.filter((rec) => isAgentStatusActive(rec.status)).map((rec) => rec.run_id));
  return records
    .filter((rec) => {
      if (isAgentStatusActive(rec.status) || rec.wake_due === true) return false;
      if (deps.inRegistry(rec.run_id) || deps.holdsWarm(rec.child_id)) return false;
      if (unfinishedRuns.has(rec.run_id)) return false;
      if (rec.writer_pid === undefined) return deps.now() - endedAt(rec) >= UNSTAMPED_MIN_AGE_MS;
      // This process's own: the daemon decides, as for every candidate.
      return rec.writer_pid === deps.pid || !alive(rec.writer_pid);
    })
    .sort((a, b) => endedAt(b) - endedAt(a));
}

export async function trimAgentRecords(deps: TrimDeps): Promise<void> {
  if (!deps.fenced()) return;
  const retention = deps.retentionMs();
  const isDue = (rec: AgentChildRecord, rank: number) => rank >= MAX_FINISHED_RECORDS || deps.now() - endedAt(rec) >= retention;
  const candidates = trimmable(deps);
  if (!candidates.some(isDue)) return;
  // A child can be warmed from outside this registry (/attach): only the daemon knows.
  const listed = await deps.warmChildren().catch(() => undefined);
  if (!listed || !deps.fenced()) return;
  const warm = new Set(listed);
  const asked = new Set(candidates.map((rec) => rec.child_id));
  // Judged again after the lookup, with nothing awaited before the unlinks.
  const due = trimmable(deps)
    .filter((rec) => asked.has(rec.child_id) && !warm.has(rec.child_id))
    .filter(isDue);
  for (const rec of due) {
    try {
      unlinkSync(transcriptPath(deps.home, deps.sessionId, rec.child_id));
    } catch {
      // No transcript, or already gone.
    }
    try {
      unlinkSync(agentRecordPath(deps.home, deps.sessionId, rec.child_id));
    } catch {
      continue;
    }
    deps.forget(rec.child_id);
  }
}

/** Trims once when started, then on a timer. */
export class RecordTrimmer {
  private timer: unknown;
  private started = false;
  private disposed = false;

  constructor(
    private readonly deps: TrimDeps,
    private readonly clock: Clock = realClock,
  ) {}

  start(): void {
    if (this.started || this.disposed) return;
    this.started = true;
    void this.tick();
  }

  dispose(): void {
    this.disposed = true;
    if (this.timer !== undefined) this.clock.clearTimeout(this.timer);
  }

  private async tick(): Promise<void> {
    try {
      await trimAgentRecords({ ...this.deps, fenced: () => !this.disposed && this.deps.fenced() });
    } catch {
      // Retention must not disturb the session; the next tick retries.
    }
    if (this.disposed) return;
    this.timer = this.clock.setTimeout(() => void this.tick(), TRIM_INTERVAL_MS);
    this.clock.unref?.(this.timer);
  }
}
