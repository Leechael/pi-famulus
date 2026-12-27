/**
 * Candidate B explicit background shell tool: `task_start`.
 *
 * Registered with `exposure: "model-only"` ONLY for Direct parent sessions
 * on continuing hosts outside Codemode `only`. Never projected into Codemode
 * scripts and never exposes `.output` file paths while queued or running.
 */
import { Type } from "typebox";
import type { ExtensionContext, ToolDefinition } from "@earendil-works/pi-coding-agent";
import { taskOutputPath } from "./config.ts";
import { realClock, type Clock } from "./clock.ts";
import type { ManagerClient } from "./manager-client.ts";
import { fill, PROMPTS } from "./prompts.generated.ts";
import { bareSleepError } from "./shell-exec.ts";
import { resolveSessionShell, safeShellDialect } from "./shell-dialect.ts";
import { backgroundRowText } from "./format.ts";
import { toolComponent } from "./tui/tool-component.ts";
import type { WorkIndex } from "./work-index.ts";

export const TASK_START_TOOL_NAME = "task_start";

const taskStartParameters = Type.Object(
  {
    command: Type.String({ description: PROMPTS["tools.task_start.param.command"] }),
    timeout: Type.Optional(
      Type.Number({ description: PROMPTS["tools.task_start.param.timeout"] }),
    ),
    description: Type.Optional(
      Type.String({ description: PROMPTS["tools.task_start.param.description"] }),
    ),
  },
  { additionalProperties: false },
);

export type TaskStartParams = {
  command: string;
  timeout?: number;
  description?: string;
};

export interface TaskStartDetails {
  backgrounded: true;
  task_id: string;
  queued: boolean;
  /** Kept for TUI rendering only; never emitted in model-visible text. */
  fullOutputPath?: string;
}

export interface TaskStartToolDeps {
  getClient: () => ManagerClient | null;
  home: string;
  sessionId: () => string;
  sessionEnv: (ctx: ExtensionContext) => Record<string, string>;
  trackTask: (taskId: string, meta: { kind: string; command: string; cwd?: string; queued?: boolean; nice?: number }) => void;
  markNotifyOnExit: (taskId: string) => void;
  getShellPath?: () => string | undefined;
  clock?: Clock;
  getIndex?: () => WorkIndex | null;
  getPolicy?: () => { hostCanWake: boolean };
}

function resolveTimeoutMs(timeoutSeconds: number | undefined): number | null {
  if (timeoutSeconds === undefined) return null;
  if (!Number.isFinite(timeoutSeconds) || timeoutSeconds <= 0) {
    throw new Error("Invalid timeout: must be a finite number of seconds");
  }
  return Math.round(timeoutSeconds * 1000);
}

function fullEnv(ctx: ExtensionContext, deps: TaskStartToolDeps): Record<string, string> {
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value !== undefined) env[key] = value;
  }
  Object.assign(env, deps.sessionEnv(ctx));
  return env;
}

function isActiveStatus(status: string | undefined): boolean {
  return status === undefined || status === "running" || status === "pending";
}

export function createTaskStartTool(
  deps: TaskStartToolDeps,
): ToolDefinition<typeof taskStartParameters, TaskStartDetails> {
  const dialect = safeShellDialect(deps.getShellPath?.());
  return {
    name: TASK_START_TOOL_NAME,
    label: "Task Start",
    description: fill("tools.task_start.description", { shell: dialect }),
    promptSnippet: PROMPTS["tools.task_start.snippet"],
    parameters: taskStartParameters,
    // Strictly Direct parent only: never projected into Codemode scripts.
    exposure: "model-only",
    renderResult(result, _opts, theme, context) {
      const details = result.details as TaskStartDetails | undefined;
      if (details?.task_id) {
        const taskId = details.task_id;
        const index = deps.getIndex?.() ?? null;
        const state = context.state as { unsubscribe?: () => void };
        const item = index?.get(taskId);
        if (index && !state.unsubscribe && (!item || isActiveStatus(item.status))) {
          state.unsubscribe = index.onChange(() => {
            const now = index.get(taskId);
            if (now && !isActiveStatus(now.status)) {
              state.unsubscribe?.();
              state.unsubscribe = () => {};
            }
            context.invalidate();
          });
        }
        const row = backgroundRowText(taskId, item, (deps.clock ?? realClock).now(), index !== null);
        return toolComponent([`${theme.fg(row.color as never, row.glyph)} ${theme.fg("muted", row.text)}`]) as never;
      }
      const text = result.content
        .filter((c): c is { type: "text"; text: string } => c.type === "text")
        .map((c) => c.text)
        .join("\n");
      return toolComponent([theme.fg("toolOutput", text)]) as never;
    },
    async execute(_toolCallId, params, _signal, _onUpdate, ctx) {
      if (deps.getPolicy && !deps.getPolicy().hostCanWake) {
        throw new Error("task_start is unavailable in print mode (session cannot receive completion wakes)");
      }
      const input = params as TaskStartParams;
      const sleepError = bareSleepError(input.command, "tools.bash.error.bare-sleep");
      if (sleepError) throw new Error(sleepError);

      const client = deps.getClient();
      if (!client || !(await client.ensureAvailable())) {
        throw new Error("pi-famulus is not available; task_start requires the background manager.");
      }

      const timeoutMs = resolveTimeoutMs(input.timeout);
      const shell = resolveSessionShell(deps.getShellPath?.());
      let start;
      try {
        start = await client.start({
          kind: "shell",
          command: input.command,
          cwd: ctx.cwd,
          env: fullEnv(ctx, deps),
          run_in_background: true,
          timeout_ms: timeoutMs,
          origin: { via: "bash-bg" },
          shell: shell.spec,
          ...(input.description?.trim() ? { label: input.description.trim() } : {}),
        });
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        throw new Error(`${PROMPTS["tools.bash.result.unconfirmed"]} (${msg})`);
      }

      const queued = start.queued === true || start.pid === 0;
      deps.trackTask(start.task_id, {
        kind: "shell",
        command: input.command,
        cwd: ctx.cwd,
        queued,
        nice: start.nice,
      });
      deps.markNotifyOnExit(start.task_id);
      const outputPath = taskOutputPath(deps.home, deps.sessionId(), start.task_id);
      const receipt = queued
        ? fill("tools.task_start.result.queued", { taskId: start.task_id })
        : fill("tools.task_start.result.running", { taskId: start.task_id });
      // Deferred .output exposure: NEVER include outputPath in content[].text here!
      return {
        content: [{ type: "text", text: receipt }],
        details: {
          backgrounded: true,
          task_id: start.task_id,
          queued,
          fullOutputPath: outputPath,
        },
      };
    },
  };
}
