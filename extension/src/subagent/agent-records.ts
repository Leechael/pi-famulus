/**
 * On-disk agent child records so `pi-famulus ls` can see in-process subagents
 * (design doc §4.3: task_list merges manager tasks with subagent runs).
 *
 * Layout: <home>/sessions/<session_id>/agents/<child_id>.json
 */
import { randomBytes } from "node:crypto";
import { mkdirSync, readFileSync, readdirSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";

export interface AgentChildRecord {
  v: 1;
  kind: "agent";
  child_id: string;
  run_id: string;
  session_id: string;
  name: string;
  agent: string;
  /** Explicit planned work class; old records default to `other`. */
  work_kind?: string;
  /** Time spent waiting for admission, when measured. */
  queue_ms?: number;
  /** Resolved model id when known (param override or agent definition). */
  model?: string;
  status: "pending" | "running" | "completed" | "failed" | "interrupted";
  /** Total generations run (1 + resumes + stall retries); omitted when 1. */
  attempts?: number;
  /** User-turn index (1 = launch, +1 per resume). */
  turn?: number;
  /** Stall detections in the final user turn. */
  stalls?: number;
  started_at: number;
  ended_at?: number;
  error?: string;
  /** Why the child ended (terminal statuses only). */
  end_reason?: AgentEndReason;
  /** Seconds until a rate-limited provider may be retried, when known. */
  retry_after?: number;
  /** Task prompt without the agent preamble, capped. */
  prompt_head?: string;
  /** Tail of the final result text, capped. */
  result_tail?: string;
  /** Tool results seen in the transcript so far. */
  tool_calls?: number;
  /** Cumulative provider usage.input and usage.output as reported. */
  tokens_input?: number;
  tokens_output?: number;
  /** Separate cumulative provider cache counters; not folded into tokens_input. */
  tokens_cache_read?: number;
  tokens_cache_write?: number;
  /** Observed assistant-message, tool-execution, and admission-queue wall time. */
  llm_ms?: number;
  tool_ms?: number;
  /** Wall time that did not fit the observed phase boundaries. */
  wall_other_ms?: number;
  wall_approximate?: boolean;
  /** Absolute path of the live `<child_id>.jsonl` transcript. */
  transcript?: string;
  /** A subagent-done wake still needs to land in the session file. */
  wake_due?: boolean;
  /** The child's Pi session file, once it has reported one. */
  session_file?: string;
  /** Some turn of this child returned a result; never cleared once true. */
  completed_turn?: boolean;
  /** The child has answered (text or a tool call), whether or not the turn
   * ended; never cleared once true. */
  had_turn?: boolean;
  /** A resume found no session file. */
  conversation_gone?: boolean;
  /** Process that last wrote this record; absent from older extensions. */
  writer_pid?: number;
  /** Last coded reconcile/delivery warning for this child, if any. */
  reconcile_error?: string;
  reconcile_code?: string;
}

export type AgentEndReason =
  | "completed"
  | "failed"
  | "model-error"
  | "rate-limit"
  | "stalled"
  | "timeout"
  | "interrupted"
  | "disposed";

/** Map a terminal child status + result to the end_reason recorded on disk. */
export function agentEndReason(
  status: AgentChildRecord["status"],
  result: { error?: string; endReason?: "model-error" | "rate-limit" } | undefined,
): AgentEndReason | undefined {
  if (status === "completed") return "completed";
  if (status === "failed") {
    if (result?.endReason === "rate-limit") return "rate-limit";
    if (result?.endReason === "model-error") return "model-error";
    return result?.error === "stalled" ? "stalled" : "failed";
  }
  if (status === "interrupted") {
    if (result?.error === "timeout") return "timeout";
    if (result?.error === "disposed") return "disposed";
    return "interrupted";
  }
  return undefined;
}

/**
 * Whether the child ever returned a result. A record without the flag is from
 * an older extension, where a later turn is taken to follow a conversation.
 */
function completedTurn(record: AgentChildRecord): boolean {
  return record.completed_turn ?? (record.status === "completed" || (record.turn ?? 1) > 1);
}

/** Whether there is a conversation that a blank restart would lose. */
export function hadConversation(record: AgentChildRecord): boolean {
  return record.had_turn === true || completedTurn(record);
}

/**
 * Whether `child` is the one `value` means. A value shaped like the ids the
 * registry issues (`ch_` and 8 hex digits) is an id and never matches a name,
 * so a child that cannot be found by id is unknown rather than a namesake.
 */
export function namesChild(child: { childId: string; name?: string }, value: string): boolean {
  return child.childId === value || (!isChildId(value) && child.name === value);
}

export function isChildId(value: string): boolean {
  return /^ch_[0-9a-f]{8}$/.test(value);
}

const HEAD_TAIL_CHARS = 2000;

export function headOf(text: string): string {
  return text.length <= HEAD_TAIL_CHARS ? text : `${text.slice(0, HEAD_TAIL_CHARS)}…`;
}

/** A recorded `prompt_head`, unless there is none or `headOf` cut it. */
export function wholePrompt(head: string | undefined): string | undefined {
  return head && head.length <= HEAD_TAIL_CHARS ? head : undefined;
}

export function tailOf(text: string): string {
  return text.length <= HEAD_TAIL_CHARS ? text : `…${text.slice(-HEAD_TAIL_CHARS)}`;
}

export function agentRecordsDir(home: string, sessionId: string): string {
  return join(home, "sessions", sessionId, "agents");
}

export function agentRecordPath(home: string, sessionId: string, childId: string): string {
  return join(agentRecordsDir(home, sessionId), `${childId}.json`);
}

/**
 * Write one child record atomically (mkdir + same-directory temp file + rename).
 * `owned` says this instance holds the child's run, which alone puts this
 * process's stamp on the record; any other rewrite keeps what is on disk.
 */
export function writeAgentChildRecord(home: string, record: AgentChildRecord, { owned = false }: { owned?: boolean } = {}): void {
  const dir = agentRecordsDir(home, record.session_id);
  mkdirSync(dir, { recursive: true });
  const path = agentRecordPath(home, record.session_id, record.child_id);
  let next: AgentChildRecord = owned ? { ...record, writer_pid: process.pid } : record;
  next = { ...next, completed_turn: record.completed_turn === true || record.status === "completed" };
  try {
    const prev = parseRecord(readFileSync(path, "utf8"));
    if (prev && completedTurn(prev)) next = { ...next, completed_turn: true };
    if (prev?.had_turn) next = { ...next, had_turn: true };
    if (record.wake_due !== false && prev?.wake_due === true) next = { ...next, wake_due: true };
    if (record.session_file === undefined && prev?.session_file) next = { ...next, session_file: prev.session_file };
    if (!owned && prev) next = { ...next, writer_pid: prev.writer_pid };
    if (record.reconcile_error === undefined && prev?.reconcile_error) {
      next = {
        ...next,
        reconcile_error: prev.reconcile_error,
        ...(prev.reconcile_code ? { reconcile_code: prev.reconcile_code } : {}),
      };
    }
  } catch {
    /* no previous record */
  }
  // Only a finished child has a completion wake to deliver.
  if (next.wake_due === true && isAgentStatusActive(next.status)) next = { ...next, wake_due: false };
  const tempPath = `${path}.${process.pid}.${randomBytes(6).toString("hex")}.tmp`;
  try {
    writeFileSync(tempPath, JSON.stringify(next), { flag: "wx" });
    renameSync(tempPath, path);
  } finally {
    try {
      unlinkSync(tempPath);
    } catch {
      // rename consumed the temporary file, or a failed write left none.
    }
  }
}

export type AgentChildTelemetry = Partial<Pick<AgentChildRecord,
  "tokens_input" | "tokens_output" | "tokens_cache_read" | "tokens_cache_write" | "llm_ms" | "tool_ms" | "queue_ms" | "wall_other_ms" | "wall_approximate"
>>;

/** Refresh live telemetry without waiting for a child state transition. */
export function updateAgentChildMetrics(
  home: string,
  sessionId: string,
  childId: string,
  metrics: AgentChildTelemetry,
): void {
  const path = agentRecordPath(home, sessionId, childId);
  try {
    const record = JSON.parse(readFileSync(path, "utf8")) as Partial<AgentChildRecord>;
    if (record.v !== 1 || record.kind !== "agent" || record.session_id !== sessionId || record.child_id !== childId) return;
    writeAgentChildRecord(home, { ...(record as AgentChildRecord), ...metrics });
  } catch {
    // A metrics refresh must never interfere with the in-process child.
  }
}

export function updateAgentChildTokens(
  home: string,
  sessionId: string,
  childId: string,
  tokens: { input: number; output: number; cacheRead: number; cacheWrite: number },
): void {
  updateAgentChildMetrics(home, sessionId, childId, {
    tokens_input: tokens.input,
    tokens_output: tokens.output,
    tokens_cache_read: tokens.cacheRead,
    tokens_cache_write: tokens.cacheWrite,
  });
}

/**
 * The child's first output was observed. Nothing else in the record changes.
 * False when there is no record to read it onto.
 */
export function noteAgentConversation(home: string, sessionId: string, childId: string): boolean {
  let record: AgentChildRecord | null;
  try {
    record = parseRecord(readFileSync(agentRecordPath(home, sessionId, childId), "utf8"));
  } catch {
    return false;
  }
  if (!record) return false;
  if (record.had_turn !== true) writeAgentChildRecord(home, { ...record, had_turn: true });
  return true;
}

/**
 * The completion wake for (run, child, turn) is in the parent session: clear
 * `wake_due`, unless the record has since moved on to another run or turn.
 */
export function acknowledgeWake(home: string, sessionId: string, runId: string, childId: string, turn: number): void {
  let record: AgentChildRecord | null;
  try {
    record = parseRecord(readFileSync(agentRecordPath(home, sessionId, childId), "utf8"));
  } catch {
    return;
  }
  if (!record || record.run_id !== runId || record.wake_due !== true || (record.turn ?? 1) !== turn) return;
  if (isAgentStatusActive(record.status)) return;
  writeAgentChildRecord(home, { ...record, wake_due: false });
}

export function removeAgentChildRecord(home: string, sessionId: string, childId: string): void {
  try {
    unlinkSync(agentRecordPath(home, sessionId, childId));
  } catch {
    // already gone
  }
}

function parseRecord(raw: string): AgentChildRecord | null {
  try {
    const v = JSON.parse(raw) as Partial<AgentChildRecord>;
    if (v.v !== 1 || v.kind !== "agent") return null;
    if (typeof v.child_id !== "string" || typeof v.session_id !== "string") return null;
    if (typeof v.name !== "string" || typeof v.agent !== "string") return null;
    if (typeof v.status !== "string" || typeof v.started_at !== "number") return null;
    return v as AgentChildRecord;
  } catch {
    return null;
  }
}

/** Load agent child records from disk (all sessions under home). */
/** Hosted children the daemon still has warm. They outlive a gone parent session. */
export function warmHostedChildIds(home: string): Set<string> {
  const out = new Set<string>();
  try {
    const { pid } = JSON.parse(readFileSync(join(home, "manager.pid"), "utf8")) as { pid?: unknown };
    if (typeof pid !== "number" || !Number.isInteger(pid) || pid <= 0) return out;
    try {
      process.kill(pid, 0);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EPERM") return out;
    }
  } catch {
    return out;
  }
  let files: string[];
  try {
    files = readdirSync(join(home, "agents")).filter((name) => name.endsWith(".json"));
  } catch {
    return out;
  }
  for (const file of files) {
    try {
      const value = JSON.parse(readFileSync(join(home, "agents", file), "utf8")) as {
        residency?: string;
        child_id?: string;
      };
      if (value.residency === "warm" && typeof value.child_id === "string") {
        out.add(value.child_id);
      }
    } catch {
      // skip bad hosted records
    }
  }
  return out;
}

export function loadAgentChildRecords(
  home: string,
  opts: { sessionId?: string; includeTerminal?: boolean; connectedSessionIds?: ReadonlySet<string> } = {},
): AgentChildRecord[] {
  const sessionsRoot = join(home, "sessions");
  let sessionIds: string[];
  try {
    sessionIds = opts.sessionId
      ? [opts.sessionId]
      : readdirSync(sessionsRoot, { withFileTypes: true })
          .filter((d) => d.isDirectory())
          .map((d) => d.name);
  } catch {
    return [];
  }
  const warm = opts.connectedSessionIds === undefined ? new Set<string>() : warmHostedChildIds(home);
  const out: AgentChildRecord[] = [];
  for (const sid of sessionIds) {
    const dir = agentRecordsDir(home, sid);
    let files: string[];
    try {
      files = readdirSync(dir).filter((f) => f.endsWith(".json"));
    } catch {
      continue;
    }
    for (const file of files) {
      try {
        const rec = parseRecord(readFileSync(join(dir, file), "utf8"));
        if (!rec) continue;
        const disconnected =
          opts.connectedSessionIds !== undefined && !opts.connectedSessionIds.has(rec.session_id);
        const shown: AgentChildRecord =
          disconnected &&
          (rec.status === "pending" || rec.status === "running") &&
          !warm.has(rec.child_id)
            ? { ...rec, status: "interrupted" }
            : rec;
        const terminal =
          shown.status === "completed" || shown.status === "failed" || shown.status === "interrupted";
        if (!opts.includeTerminal && terminal && rec.wake_due !== true) continue;
        out.push(shown);
      } catch {
        // skip bad files
      }
    }
  }
  return out;
}

/**
 * One child of `sessionId` by id or name. Never looks in another session, and
 * throws when the name belongs to more than one child.
 */
export function findAgentChildRecord(
  home: string,
  childIdOrName: string,
  sessionId: string | undefined,
): AgentChildRecord | undefined {
  if (!sessionId) return undefined;
  // An id names its own file, and no name matches it: nothing else is read.
  if (isChildId(childIdOrName)) {
    try {
      const record = parseRecord(readFileSync(agentRecordPath(home, sessionId, childIdOrName), "utf8"));
      return record?.child_id === childIdOrName ? record : undefined;
    } catch {
      return undefined;
    }
  }
  const records = loadAgentChildRecords(home, { sessionId, includeTerminal: true });
  const byId = records.find((rec) => rec.child_id === childIdOrName);
  if (byId) return byId;
  const named = records.filter((rec) => namesChild({ childId: rec.child_id, name: rec.name }, childIdOrName));
  if (named.length > 1) {
    const ids = named.map((rec) => rec.child_id).sort().join(", ");
    throw new Error(`child name "${childIdOrName}" is ambiguous (${ids}); pass one of these child ids`);
  }
  return named[0];
}

export function isAgentStatusActive(status: AgentChildRecord["status"]): boolean {
  return status === "pending" || status === "running";
}

/** Display command column for CLI / task_list. */
export function formatAgentCommand(rec: AgentChildRecord): string {
  const model = rec.model ? ` ${rec.model}` : "";
  return `agent:${rec.name} (${rec.agent})${model}`;
}
