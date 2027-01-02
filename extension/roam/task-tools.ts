import { arr, bool, described, int, nul, num, obj, oneOf, opt, str, union } from "@earendil-works/pi-roam/v1";
import { ThisDevice } from "@earendil-works/pi-roam/v1/environments";
import { conversationKey } from "@earendil-works/pi-roam/v1/harness";
import { chord } from "@earendil-works/pi-roam/v1/worker";
import {
  defineTool,
  type HarnessTool,
  type Holding,
  type OpenHarness,
} from "@earendil-works/pi-roam/v1/worker/harness";
import {
  DEFAULT_TIMEOUT_MS,
  MAX_STALL_MS,
  MAX_TIMEOUT_MS,
  MIN_STALL_MS,
  MIN_TIMEOUT_MS,
} from "../src/monitor-registry.ts";
import { fill, PROMPTS } from "../src/prompts.generated.ts";
import { FamulusBridge, TaskItemSummary } from "./own.ts";

export interface TaskToolSources {
  readonly getHarness: () => OpenHarness | undefined;
  readonly getHolding: () => Holding | undefined | null;
}

function isThisDevice(holding: Holding | undefined | null, machineId: string): boolean {
  if (!holding) return false;
  for (const things of holding.things.values()) {
    if (things.some(({ thing, kind, granted }) => thing === machineId && kind === ThisDevice.name && granted.has("work"))) {
      return true;
    }
  }
  return false;
}

function textOut(text: string): { type: "text"; text: string }[] {
  return [{ type: "text", text }];
}

export function createMonitorRoamTool(sources: TaskToolSources): HarnessTool {
  return defineTool({
    name: "monitor",
    direct: true,
    scope: "main",
    description: PROMPTS["tools.monitor.description"],
    parameters: obj({
      command: described(str(), PROMPTS["tools.monitor.param.command"]),
      description: described(str(), PROMPTS["tools.monitor.param.description"]),
      timeout_ms: opt(
        described(
          num(),
          fill("tools.monitor.param.timeout_ms", {
            defaultMs: DEFAULT_TIMEOUT_MS,
            minMs: MIN_TIMEOUT_MS,
            maxMs: MAX_TIMEOUT_MS,
          }),
        ),
      ),
      persistent: opt(described(bool(), PROMPTS["tools.monitor.param.persistent"])),
      dedup_window_ms: opt(described(int({ min: 0, max: 3_600_000 }), PROMPTS["tools.monitor.param.dedup_window_ms"])),
      fingerprint_mode: opt(described(oneOf("exact", "ignore-timestamps"), PROMPTS["tools.monitor.param.fingerprint_mode"])),
      wake_on: opt(described(str({ min: 1 }), PROMPTS["tools.monitor.param.wake_on"])),
      stall_after_ms: opt(
        described(
          int({ min: MIN_STALL_MS, max: MAX_STALL_MS }),
          fill("tools.monitor.param.stall_after_ms", { minMs: MIN_STALL_MS, maxMs: MAX_STALL_MS }),
        ),
      ),
    }),
    structuredOutputSchema: obj({
      task_id: str(),
      timeout_ms: union([int(), nul()]),
    }),
    execute: async (args, api, context) => {
      const open = sources.getHarness();
      const loc = open ? await open.location(conversationKey(api.conversationId), context).catch(() => undefined) : undefined;
      if (loc && !isThisDevice(sources.getHolding(), loc.machine)) {
        throw new Error("monitor currently runs on This device only; move the session to This device to start a monitor.");
      }
      const cwd = loc?.folder ?? process.cwd();
      const res = await chord(
        async (ctx) =>
          (await ctx.get(FamulusBridge, {})).monitorStart(
            {
              command: args.command,
              description: args.description,
              cwd,
              ...(args.timeout_ms !== undefined ? { timeoutMs: Math.round(args.timeout_ms) } : {}),
              ...(args.persistent !== undefined ? { persistent: args.persistent } : {}),
              ...(args.dedup_window_ms !== undefined ? { dedupWindowMs: args.dedup_window_ms } : {}),
              ...(args.fingerprint_mode !== undefined ? { fingerprintMode: args.fingerprint_mode } : {}),
              ...(args.wake_on !== undefined ? { wakeOn: args.wake_on } : {}),
              ...(args.stall_after_ms !== undefined ? { stallAfterMs: args.stall_after_ms } : {}),
            },
            ctx,
          ),
        context,
      );
      return {
        output: textOut(res.text),
        structuredOutput: { task_id: res.taskId, timeout_ms: res.timeoutMs },
      };
    },
  });
}

export function createTaskRoamTools(): HarnessTool[] {
  const taskList = defineTool({
    name: "task_list",
    direct: true,
    scope: "main",
    description: PROMPTS["tools.task_list.description"],
    parameters: obj({
      include_finished: opt(described(bool(), "Include recently finished tasks (default false)")),
    }),
    structuredOutputSchema: obj({
      tasks: arr(TaskItemSummary),
    }),
    replay: "safe",
    execute: async (args, _api, context) => {
      const res = await chord(
        async (ctx) =>
          (await ctx.get(FamulusBridge, {})).taskList(
            { ...(args.include_finished !== undefined ? { includeFinished: args.include_finished } : {}) },
            ctx,
          ),
        context,
      );
      return {
        output: textOut(res.text),
        structuredOutput: { tasks: res.tasks },
      };
    },
  });

  const taskOutput = defineTool({
    name: "task_output",
    direct: true,
    scope: "main",
    description: PROMPTS["tools.task_output.description"],
    parameters: obj({
      task_id: described(str(), "Task or monitor ID to inspect"),
      cursor: opt(described(int({ min: 0 }), "Byte offset to read from (omit for last 65536 bytes)")),
      max_bytes: opt(described(int({ min: 1, max: 1024 * 1024 }), "Maximum bytes to return (default 65536, max 1 MiB)")),
    }),
    structuredOutputSchema: obj({
      task_id: str(),
      chunk: str(),
      next_cursor: int(),
      total_size: int(),
      status: str(),
      exit_code: opt(union([int(), nul()])),
    }),
    replay: "safe",
    execute: async (args, _api, context) => {
      const res = await chord(
        async (ctx) =>
          (await ctx.get(FamulusBridge, {})).taskOutput(
            {
              taskId: args.task_id,
              ...(args.cursor !== undefined ? { cursor: args.cursor } : {}),
              ...(args.max_bytes !== undefined ? { maxBytes: args.max_bytes } : {}),
            },
            ctx,
          ),
        context,
      );
      return {
        output: textOut(res.text),
        structuredOutput: {
          task_id: res.taskId,
          chunk: res.chunk,
          next_cursor: res.nextCursor,
          total_size: res.totalSize,
          status: res.status,
          ...(res.exitCode !== undefined ? { exit_code: res.exitCode } : {}),
        },
      };
    },
  });

  const taskStop = defineTool({
    name: "task_stop",
    direct: true,
    scope: "main",
    description: PROMPTS["tools.task_stop.description"],
    parameters: obj({
      task_id: described(str(), "Task or monitor ID to stop"),
    }),
    structuredOutputSchema: obj({
      task_id: str(),
      stopped: bool(),
      already_ended: opt(str()),
    }),
    execute: async (args, _api, context) => {
      const res = await chord(
        async (ctx) => (await ctx.get(FamulusBridge, {})).taskStop({ taskId: args.task_id, reason: "tool" }, ctx),
        context,
      );
      return {
        output: textOut(res.text),
        structuredOutput: {
          task_id: res.taskId,
          stopped: res.stopped,
          ...(res.alreadyEnded !== undefined ? { already_ended: res.alreadyEnded } : {}),
        },
      };
    },
  });

  return [taskList, taskOutput, taskStop];
}
