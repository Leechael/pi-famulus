/**
 * Reading a finished child back from its disk record, for a run this process
 * no longer holds.
 */
import type { AgentChildRecord } from "./agent-records";
import type { RunRecord } from "./registry";
import type { ChildResult, ChildStatus, ChildTokenUsage, ChildWallUsage } from "./types";

/** What an adopted child already did; the new process has seen none of it. */
export interface PriorChildState {
  /** Set only for a terminal record; a child left running counts as interrupted. */
  status?: ChildStatus;
  turn: number;
  endedAt?: number;
  result?: ChildResult;
  resultText?: string;
  tokenUsage: ChildTokenUsage;
  wallUsage: ChildWallUsage;
  toolCalls?: number;
  transcript?: string;
  model?: string;
  conversationGone?: boolean;
}

export function priorStateOf(rec: AgentChildRecord): PriorChildState {
  const terminal = rec.status === "completed" || rec.status === "failed" || rec.status === "interrupted";
  return {
    ...(terminal
      ? {
          status: rec.status,
          result: {
            status: rec.status as ChildResult["status"],
            text: rec.result_tail ?? "",
            durationMs: Math.max(0, (rec.ended_at ?? rec.started_at) - rec.started_at),
            ...(rec.error !== undefined ? { error: rec.error } : {}),
            ...(rec.attempts !== undefined ? { attempts: rec.attempts } : {}),
            ...(rec.stalls !== undefined ? { stalls: rec.stalls } : {}),
            ...(rec.retry_after !== undefined ? { retryAfter: rec.retry_after } : {}),
            ...(rec.end_reason === "model-error" || rec.end_reason === "rate-limit" ? { endReason: rec.end_reason } : {}),
          },
        }
      : {}),
    turn: rec.turn ?? 1,
    ...(rec.ended_at !== undefined ? { endedAt: rec.ended_at } : {}),
    ...(rec.result_tail !== undefined ? { resultText: rec.result_tail } : {}),
    tokenUsage: {
      input: rec.tokens_input ?? 0,
      output: rec.tokens_output ?? 0,
      cacheRead: rec.tokens_cache_read ?? 0,
      cacheWrite: rec.tokens_cache_write ?? 0,
    },
    wallUsage: {
      llmMs: rec.llm_ms ?? 0,
      toolMs: rec.tool_ms ?? 0,
      queueMs: rec.queue_ms ?? 0,
      otherMs: rec.wall_other_ms ?? 0,
      approximate: rec.wall_approximate ?? false,
    },
    ...(rec.tool_calls !== undefined ? { toolCalls: rec.tool_calls } : {}),
    ...(rec.transcript !== undefined ? { transcript: rec.transcript } : {}),
    ...(rec.model !== undefined ? { model: rec.model } : {}),
    ...(rec.conversation_gone ? { conversationGone: true } : {}),
  };
}

/** The records of one run, as a run to report on. It is not registered. */
export function runRecordOf(runId: string, records: readonly AgentChildRecord[]): RunRecord {
  const children = [...records]
    .sort((a, b) => a.started_at - b.started_at)
    .map((rec) => {
      const prior = priorStateOf(rec);
      return {
        childId: rec.child_id,
        name: rec.name,
        agent: rec.agent,
        status: rec.status,
        ...(rec.model !== undefined ? { model: rec.model } : {}),
        ...(rec.conversation_gone ? { resumable: false, conversationGone: true } : {}),
        ...(prior.result ? { result: prior.result } : {}),
        startedAt: rec.started_at,
        ...(rec.ended_at !== undefined ? { endedAt: rec.ended_at } : {}),
        turn: prior.turn,
      };
    });
  return { runId, kind: "tasks", status: runStatusOf(children), createdAt: children[0]?.startedAt ?? 0, children };
}

/** A run's status from its children's. */
export function runStatusOf(children: RunRecord["children"]): RunRecord["status"] {
  const statuses = new Set(children.map((c) => c.status));
  if (statuses.has("running") || statuses.has("pending")) return "running";
  return statuses.size === 1 ? (children[0].status as RunRecord["status"]) : "partial";
}
