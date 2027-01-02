/** Reading children back from their disk records, without starting anything. */
import { isAgentStatusActive, type AgentChildRecord } from "./agent-records.ts";
import type { PriorChild, RunRecord } from "./registry.ts";
import type { ChildResult } from "./types.ts";

export function priorChildOf(rec: AgentChildRecord): PriorChild {
  const result: ChildResult | undefined = isAgentStatusActive(rec.status)
    ? undefined
    : {
        status: rec.status as ChildResult["status"],
        text: rec.result_tail ?? "",
        durationMs: Math.max(0, (rec.ended_at ?? rec.started_at) - rec.started_at),
        ...(rec.error !== undefined ? { error: rec.error } : {}),
        ...(rec.retry_after !== undefined ? { retryAfter: rec.retry_after } : {}),
        ...(rec.end_reason === "model-error" || rec.end_reason === "rate-limit" ? { endReason: rec.end_reason } : {}),
      };
  return {
    turn: rec.turn ?? 1,
    ...(rec.model !== undefined ? { model: rec.model } : {}),
    ...(result ? { status: result.status, result } : {}),
    ...(rec.ended_at !== undefined ? { endedAt: rec.ended_at } : {}),
    tokenUsage: {
      input: rec.tokens_input ?? 0,
      output: rec.tokens_output ?? 0,
      cacheRead: rec.tokens_cache_read ?? 0,
      cacheWrite: rec.tokens_cache_write ?? 0,
    },
  };
}

function runStatusOf(statuses: readonly AgentChildRecord["status"][]): RunRecord["status"] {
  return statuses.some(isAgentStatusActive) ? "running"
    : statuses.every((s) => s === "completed") ? "completed"
    : statuses.every((s) => s === "failed") ? "failed"
    : statuses.every((s) => s === "interrupted") ? "interrupted"
    : "partial";
}

/** A run held in memory, with the children that only its records name. */
export function withStoredChildren(held: RunRecord, stored: RunRecord | undefined): RunRecord {
  const rest = stored?.children.filter((c) => !held.children.some((h) => h.childId === c.childId)) ?? [];
  if (rest.length === 0) return held;
  const children = [...held.children, ...rest];
  return { ...held, children, status: runStatusOf(children.map((c) => c.status)) };
}

/** The run holding `ids.runId`, or else the child named `ids.childId` (the newest of a name). */
export function storedRunOf(
  records: readonly AgentChildRecord[],
  ids: { runId?: string; childId?: string },
): RunRecord | undefined {
  const named = ids.childId === undefined
    ? undefined
    : records.find((r) => r.child_id === ids.childId)
      ?? records.filter((r) => r.name === ids.childId).sort((a, b) => b.started_at - a.started_at)[0];
  const runId = ids.runId ?? named?.run_id;
  const run = records.filter((r) => r.run_id === runId).sort((a, b) => a.started_at - b.started_at);
  if (run.length === 0) return undefined;
  return {
    runId: run[0].run_id,
    // Records do not say whether it was a chain.
    kind: "tasks",
    status: runStatusOf(run.map((r) => r.status)),
    createdAt: run[0].started_at,
    children: run.map((r) => {
      const prior = priorChildOf(r);
      return {
        childId: r.child_id,
        name: r.name,
        agent: r.agent,
        status: r.status,
        startedAt: r.started_at,
        turn: prior.turn,
        ...(r.model !== undefined ? { model: r.model } : {}),
        ...(r.prompt_head !== undefined ? { prompt: r.prompt_head } : {}),
        ...(prior.endedAt !== undefined ? { endedAt: prior.endedAt } : {}),
        result: prior.result,
        tokenUsage: prior.tokenUsage,
      };
    }),
  };
}
