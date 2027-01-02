import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { famulusWakeDetails } from "./wake-delivery.ts";
import { wakeIds } from "./wake.ts";
import { POLL_TERMINATE_LIMIT, PollGuardTracker, type PollGuardIndex } from "./poll-guard-core.ts";

export { POLL_TERMINATE_LIMIT, type PollGuardIndex };

export interface PollGuardOptions {
  enabled: boolean;
  getIndex: () => PollGuardIndex | null;
  onBlock?: (info: { tool: string; taskId?: string; terminated?: boolean }) => void;
}

function resultText(content: unknown): string {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content.map((c: { type?: string; text?: string }) => (c?.type === "text" ? c.text ?? "" : "")).join("\n");
}

function hasToolCalls(content: unknown): boolean {
  return Array.isArray(content) && content.some((p: { type?: string }) => p?.type === "toolCall");
}

export function installPollGuard(pi: Pick<ExtensionAPI, "on">, opts: PollGuardOptions): void {
  if (!opts.enabled) return;
  const tracker = new PollGuardTracker();

  pi.on("agent_start", async () => tracker.resetBlocked());

  pi.on("message_end", async (event) => {
    const message = event.message as { role?: string; content?: unknown };
    if (message.role === "user") {
      tracker.onUserMessage();
      return;
    }
    if (message.role === "assistant") {
      tracker.onAssistantTurn(hasToolCalls(message.content));
      return;
    }
    if (message.role === "toolResult") {
      tracker.onToolResultText(resultText(message.content));
      return;
    }
    const wake = famulusWakeDetails(event.message);
    if (wake) {
      tracker.onWake(wakeIds(wake));
      return;
    }
    if (message.role === "custom") {
      tracker.onCustomMessage();
    }
  });

  pi.on("tool_call", async (event) => {
    const decision = tracker.checkToolCall(
      event.toolName,
      (event.input ?? {}) as Record<string, unknown>,
      opts.getIndex()?.list() ?? [],
    );
    if (!decision) return;
    opts.onBlock?.({
      tool: decision.tool,
      ...(decision.taskId !== undefined ? { taskId: decision.taskId } : {}),
      ...(decision.terminate ? { terminated: true } : {}),
    });
    return decision.terminate
      ? { block: true, reason: decision.reason, terminate: true }
      : { block: true, reason: decision.reason };
  });
}
