/** Reading children back from their disk records, without starting anything. */
import { isAgentStatusActive, type AgentChildRecord } from "./agent-records";
import type { PriorChild } from "./registry";
import type { ChildResult } from "./types";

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
