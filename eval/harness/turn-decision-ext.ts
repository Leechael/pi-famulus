/** Decision-only replay. Apart from a wake's one detail read (or explicitly
 * allowed independent-work paths), no work should be needed. */
import { existsSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

/** Use the same file identity at the execution gate and at grading time.
 * In particular, macOS can report /tmp as /private/tmp. */
export function sameOutput(cwd: string, candidate: unknown, expected: string): boolean {
  if (typeof candidate !== "string" || !candidate) return false;
  try {
    return realpathSync(resolve(cwd, candidate)) === realpathSync(expected);
  } catch {
    return false;
  }
}

/** Match a candidate write target even before the file exists (by canonicalizing its parent dir). */
function sameWriteTarget(cwd: string, candidate: unknown, expected: string): boolean {
  if (typeof candidate !== "string" || !candidate) return false;
  if (sameOutput(cwd, candidate, expected)) return true;
  try {
    const absC = resolve(cwd, candidate);
    const absE = resolve(expected);
    if (!existsSync(dirname(absC)) || !existsSync(dirname(absE))) return false;
    const baseC = absC.slice(absC.lastIndexOf("/") + 1);
    const baseE = absE.slice(absE.lastIndexOf("/") + 1);
    return baseC === baseE && realpathSync(dirname(absC)) === realpathSync(dirname(absE));
  } catch {
    return false;
  }
}

interface DecisionConfig {
  messages: any[];
  wake?: any;
  outputPath?: string;
  allowTools?: { readPaths?: string[]; writePaths?: string[] };
}

export default function decision(pi: ExtensionAPI): void {
  const file = process.env.PI_FAMULUS_EVAL_DECISION!;
  const { messages, wake, outputPath, allowTools } = JSON.parse(readFileSync(file, "utf8")) as DecisionConfig;
  const kick = { customType: "eval-turn-decision", content: "(start)", display: false, details: {} };
  pi.registerCommand(kick.customType, {
    description: "Resume a fixture at its decision point",
    handler: async () => pi.sendMessage(wake ? { ...wake, display: true } : kick, { triggerTurn: true }),
  });
  pi.on("context", (event) => ({
    messages: [...messages, ...event.messages.filter((m) => !(m.role === "custom" && m.customType === kick.customType))],
  }));
  // Budgeted Anthropic thinking requires signed blocks in the current tool
  // round. Close only the synthetic round, never forge signatures or disable
  // thinking. Check the wire format, not the provider name or requested effort.
  if (!wake && messages.length > 0 && messages.at(-1)?.toolCallId) pi.on("before_provider_request", ({ payload }) => {
    const request = payload as { thinking?: { type?: string }; messages?: { role: string; content: unknown }[] };
    if (request?.thinking?.type !== "enabled" || !Array.isArray(request.messages)) return;
    const last = request.messages.at(-1);
    if (last?.role !== "user" || !Array.isArray(last.content) || !last.content.some(
      (block) => block.type === "tool_result" && block.tool_use_id === messages.at(-1).toolCallId,
    )) return;
    writeFileSync(file + ".boundary", "budgeted-thinking");
    return { ...request, messages: [...request.messages,
      { role: "assistant", content: "Session checkpoint." },
      { role: "user", content: "[Session resumed]" },
    ] };
  });
  let read = false;
  pi.on("tool_call", (event, ctx) => {
    if (!event.parentToolCallId && event.toolName === "end_turn") return;
    if (!event.parentToolCallId && wake && !read && outputPath && event.toolName === "read" && sameOutput(ctx.cwd, event.input.path, outputPath)) {
      read = true;
      return;
    }
    if (!event.parentToolCallId && allowTools) {
      if (event.toolName === "read" && (allowTools.readPaths ?? []).some((p) => sameOutput(ctx.cwd, event.input.path, p))) {
        return;
      }
      if ((event.toolName === "write" || event.toolName === "edit") && (allowTools.writePaths ?? []).some((p) => sameWriteTarget(ctx.cwd, event.input.path, p))) {
        return;
      }
    }
    // Record the attempted action, never run it. This cutoff cannot score PASS.
    return { block: true, terminate: true, reason: "Not run (eval: decision recorded)." };
  });
}
