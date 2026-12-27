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
  /** Whether this session's registry instance ever held the run. */
  everHeld: (runId: string) => boolean;
  holdsWarm: (childId: string) => boolean;
  /** Whether the daemon reports the child warm or running. A rejection counts as yes. */
  daemonHolds: (childId: string) => Promise<boolean>;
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

/**
 * Written by this instance, whose run has since left the registry. The pid
 * alone does not say so: a session switch replaces the registry in the same
 * process.
 */
const owns = (deps: TrimDeps, rec: AgentChildRecord): boolean =>
  rec.writer_pid === deps.pid && deps.everHeld(rec.run_id);

/** The records that may be removed as they stand on disk, newest first. */
function trimmable(deps: TrimDeps): AgentChildRecord[] {
  const alive = deps.isPidAlive ?? pidAlive;
  const records = loadAgentChildRecords(deps.home, { sessionId: deps.sessionId, includeTerminal: true });
  const unfinishedRuns = new Set(records.filter((rec) => isAgentStatusActive(rec.status)).map((rec) => rec.run_id));
  return records
    .filter((rec) => {
      if (isAgentStatusActive(rec.status) || rec.wake_due === true) return false;
      if (deps.inRegistry(rec.run_id) || deps.holdsWarm(rec.child_id)) return false;
      if (owns(deps, rec)) return true;
      if (unfinishedRuns.has(rec.run_id)) return false;
      if (rec.writer_pid === undefined) return deps.now() - endedAt(rec) >= UNSTAMPED_MIN_AGE_MS;
      // Inherited from an earlier registry of this process: the daemon decides.
      return rec.writer_pid === deps.pid || !alive(rec.writer_pid);
    })
    .sort((a, b) => endedAt(b) - endedAt(a));
}

export async function trimAgentRecords(deps: TrimDeps): Promise<void> {
  if (!deps.fenced()) return;
  const retention = deps.retentionMs();
  const due = trimmable(deps).filter((rec, rank) => rank >= MAX_FINISHED_RECORDS || deps.now() - endedAt(rec) >= retention);
  const released = new Set<string>();
  for (const rec of due) {
    if (owns(deps, rec)) {
      released.add(rec.child_id);
      continue;
    }
    const held = await deps.daemonHolds(rec.child_id).catch(() => true);
    if (!deps.fenced()) return;
    if (!held) released.add(rec.child_id);
  }
  if (released.size === 0) return;
  // Judged again after the lookups, with nothing awaited before the unlinks.
  for (const rec of trimmable(deps)) {
    if (!released.has(rec.child_id)) continue;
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
