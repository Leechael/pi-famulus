/**
 * monitor tool (design doc §4.4) — pi-coding-agent tool binding around MonitorRegistry.
 */
import { Type } from "typebox";
import type { ExtensionContext, ToolDefinition } from "@earendil-works/pi-coding-agent";
import { resolveSessionShell } from "./shell-dialect";
import { fill, PROMPTS } from "./prompts.generated";
import { statusGlyph, toolComponent } from "./tui/tool-component";
import type { WorkIndex } from "./work-index";
import {
  DEFAULT_TIMEOUT_MS,
  MAX_STALL_MS,
  MAX_TIMEOUT_MS,
  MIN_STALL_MS,
  MIN_TIMEOUT_MS,
  MONITOR_STARTED_INSTRUCTION,
  MonitorRegistry as BaseMonitorRegistry,
  exitEventFromRecord,
  type MonitorDeps as BaseMonitorDeps,
} from "./monitor-registry";

export { exitEventFromRecord, MONITOR_STARTED_INSTRUCTION };
export type MonitorDeps = BaseMonitorDeps<ExtensionContext>;

export class MonitorRegistry extends BaseMonitorRegistry<ExtensionContext> {
  constructor(deps: MonitorDeps) {
    super({
      resolveShell: (shellPath) => resolveSessionShell(shellPath).spec,
      ...deps,
    });
  }
}

const monitorParameters = Type.Object({
  command: Type.String({ description: PROMPTS["tools.monitor.param.command"] }),
  description: Type.String({ description: PROMPTS["tools.monitor.param.description"] }),
  timeout_ms: Type.Optional(
    Type.Number({
      description: fill("tools.monitor.param.timeout_ms", {
        defaultMs: DEFAULT_TIMEOUT_MS,
        minMs: MIN_TIMEOUT_MS,
        maxMs: MAX_TIMEOUT_MS,
      }),
    }),
  ),
  persistent: Type.Optional(Type.Boolean({ description: PROMPTS["tools.monitor.param.persistent"] })),
  dedup_window_ms: Type.Optional(Type.Integer({ minimum: 0, maximum: 3_600_000, description: PROMPTS["tools.monitor.param.dedup_window_ms"] })),
  fingerprint_mode: Type.Optional(Type.Union([Type.Literal("exact"), Type.Literal("ignore-timestamps")], { description: PROMPTS["tools.monitor.param.fingerprint_mode"] })),
  wake_on: Type.Optional(Type.String({ minLength: 1, description: PROMPTS["tools.monitor.param.wake_on"] })),
  stall_after_ms: Type.Optional(
    Type.Integer({
      minimum: MIN_STALL_MS,
      maximum: MAX_STALL_MS,
      description: fill("tools.monitor.param.stall_after_ms", { minMs: MIN_STALL_MS, maxMs: MAX_STALL_MS }),
    }),
  ),
});

export function createMonitorTool(
  registry: MonitorRegistry,
  getIndex?: () => WorkIndex | null,
  getPolicy?: () => { hostCanWake: boolean },
): ToolDefinition<typeof monitorParameters, { task_id: string; timeout_ms: number | null }> {
  return {
    name: "monitor",
    label: "Monitor",
    description: PROMPTS["tools.monitor.description"],
    promptSnippet: PROMPTS["tools.monitor.snippet"],
    promptGuidelines: [...PROMPTS["tools.monitor.rules"]],
    parameters: monitorParameters,
    // Strictly Direct parent only: never projected into Codemode scripts.
    exposure: "model-only",
    async execute(_toolCallId, params, _signal, _onUpdate, ctx) {
      if (getPolicy && !getPolicy().hostCanWake) {
        throw new Error("monitor is unavailable in print mode (session cannot receive completion wakes)");
      }
      const { taskId, timeoutMs } = await registry.start(params, ctx);
      const timeoutText =
        timeoutMs === null ? "persistent" : `timeout ${Math.round(timeoutMs / 1000)}s`;
      return {
        content: [
          {
            type: "text",
            text: `Monitor ${taskId} started (${timeoutText}). ${MONITOR_STARTED_INSTRUCTION}`,
          },
        ],
        details: { task_id: taskId, timeout_ms: timeoutMs },
      };
    },
    renderCall(args, theme) {
      const desc = String((args as { description?: string }).description ?? "monitor");
      return toolComponent([
        `${theme.fg("toolTitle", "Monitor")} ${theme.fg("muted", desc)}`,
      ]) as never;
    },
    renderResult(result, { expanded }, theme, context) {
      const text = result.content
        .filter((c): c is { type: "text"; text: string } => c.type === "text")
        .map((c) => c.text)
        .join("\n");
      const firstLine = text.split("\n")[0];
      // Live status from the work index (a started monitor is running, not
      // done); the tool's own error flag when the start itself failed.
      const taskId = (result.details as { task_id?: string } | undefined)?.task_id;
      const index = getIndex?.() ?? null;
      const item = taskId ? index?.get(taskId) : undefined;
      const state = context.state as { unsubscribe?: () => void } | undefined;
      if (index && taskId && state && !state.unsubscribe && (item?.status === "running" || item?.status === "pending")) {
        state.unsubscribe = index.onChange(() => {
          const now = index.get(taskId)?.status;
          if (now !== "running" && now !== "pending") {
            state.unsubscribe?.();
            state.unsubscribe = () => {};
          }
          context.invalidate?.();
        });
      }
      // Live monitors are indexed before this renders, so a missing row is a
      // finished one that was pruned or predates a reload.
      const status = context.isError ? "failed" : item?.status ?? (taskId && !index ? "running" : "completed");
      const { color, glyph } = statusGlyph(status, context.isError);
      const line = `${theme.fg(color as "error", glyph)} ${firstLine}${expanded ? "" : theme.fg("dim", " · /tasks")}`;
      return toolComponent([line]) as never;
    },
  };
}

