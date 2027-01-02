import { fill } from "./prompts.generated.ts";

/** Consecutive assistant turns hitting the poll guard before ending the run. */
export const POLL_TERMINATE_LIMIT = 2;

export interface PollGuardIndex {
  list(): { id: string; status: string; title?: string }[];
}

export interface PollGuardDecision {
  block: true;
  reason: string;
  terminate?: true;
  tool: string;
  taskId?: string;
}

const isActive = (status: string) => status === "pending" || status === "running";

/** A tool result that started background work (bash backgrounded, task_start, monitor started). */
export const POLL_GUARD_STARTED = /moved to background \(task_id: |Monitor started · task |^Task \S+ (?:continues in the background|is still queued|accepted; queued|started in the background)|^Monitor \S+ started/;

export class PollGuardTracker {
  private readonly news = new Set<string>();
  private listNews = true;
  private consecutiveBlockedTurns = 0;
  private blockedInCurrentTurn = false;

  resetBlocked(): void {
    this.consecutiveBlockedTurns = 0;
    this.blockedInCurrentTurn = false;
  }

  onUserMessage(): void {
    this.listNews = true;
    this.resetBlocked();
  }

  onAssistantTurn(hasToolCalls: boolean): void {
    if (hasToolCalls) this.blockedInCurrentTurn = false;
    else this.resetBlocked();
  }

  onToolResultText(text: string): void {
    if (POLL_GUARD_STARTED.test(text)) this.listNews = false;
  }

  onWake(ids: Iterable<string>): void {
    this.listNews = true;
    this.resetBlocked();
    for (const id of ids) this.news.add(id);
  }

  onCustomMessage(): void {
    this.listNews = true;
    this.resetBlocked();
  }

  checkToolCall(
    toolName: string,
    input: Record<string, unknown>,
    items: readonly { id: string; status: string; title?: string }[],
  ): PollGuardDecision | undefined {
    if (toolName !== "task_output" && toolName !== "task_list") {
      this.resetBlocked();
      return undefined;
    }
    const active = items.filter((i) => isActive(i.status));
    if (active.length === 0) {
      this.resetBlocked();
      return undefined;
    }
    if (toolName === "task_list") {
      if (this.listNews) {
        this.listNews = false;
        this.resetBlocked();
        return undefined;
      }
      return this.blockResult("task_list", fill("guards.error.poll-list", { count: active.length }));
    }
    const taskId = typeof input.task_id === "string" ? input.task_id : "";
    const target = active.find((i) => i.id === taskId);
    if (!target) {
      this.resetBlocked();
      return undefined;
    }
    if (typeof input.cursor === "number" && input.cursor > 0) {
      this.resetBlocked();
      return undefined;
    }
    if (this.news.delete(taskId)) {
      this.resetBlocked();
      return undefined;
    }
    return this.blockResult("task_output", fill("guards.error.poll-output", { id: taskId }), taskId);
  }

  private blockResult(tool: string, reason: string, taskId?: string): PollGuardDecision {
    if (!this.blockedInCurrentTurn) {
      this.blockedInCurrentTurn = true;
      this.consecutiveBlockedTurns += 1;
    }
    const terminate = this.consecutiveBlockedTurns >= POLL_TERMINATE_LIMIT;
    return {
      block: true,
      reason,
      tool,
      ...(taskId !== undefined ? { taskId } : {}),
      ...(terminate ? { terminate: true as const } : {}),
    };
  }
}
