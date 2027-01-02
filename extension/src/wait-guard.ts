import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import {
  formatWaitGuardReason,
  shellWords,
  WAIT_SLEEP_MIN_S,
  waitShape,
  type WaitGuardContext,
  type WaitShape,
} from "./wait-guard-core.ts";

export { formatWaitGuardReason, shellWords, WAIT_SLEEP_MIN_S, waitShape, type WaitGuardContext, type WaitShape };

export interface WaitGuardOptions {
  enabled: boolean;
  onBlock?: (info: { kind: WaitShape["kind"]; what: string }) => void;
  getContext?: (event: { toolCallId: string; parentToolCallId?: string }) => WaitGuardContext;
}

export function installWaitGuard(pi: Pick<ExtensionAPI, "on">, opts: WaitGuardOptions): void {
  if (!opts.enabled) return;
  pi.on("tool_call", async (event) => {
    if (event.toolName !== "bash") return;
    const command = (event.input as { command?: unknown } | null)?.command;
    if (typeof command !== "string") return;
    const shape = waitShape(command);
    if (!shape) return;
    opts.onBlock?.({ kind: shape.kind, what: shape.what });
    const ctx = opts.getContext?.({
      toolCallId: event.toolCallId,
      parentToolCallId: (event as { parentToolCallId?: string }).parentToolCallId,
    });
    return { block: true, reason: formatWaitGuardReason(shape, ctx) };
  });
}
