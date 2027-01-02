import { bool, described, num, obj, opt, str } from "@earendil-works/pi-roam/v1";
import { ThisDevice } from "@earendil-works/pi-roam/v1/environments";
import { conversationKey } from "@earendil-works/pi-roam/v1/harness";
import { chord, type ToolRegistration, type Wrap } from "@earendil-works/pi-roam/v1/worker";
import {
  type Holding,
  type OpenHarness,
  topLevel,
} from "@earendil-works/pi-roam/v1/worker/harness";
import { formatDuration } from "../src/format.ts";
import { fill } from "../src/prompts.generated.ts";
import { formatWaitGuardReason, waitShape } from "../src/wait-guard-core.ts";
import { FamulusBridge } from "./own.ts";

const bashParameters = obj(
  {
    command: described(str(), "Bash command to execute"),
    timeout: opt(described(num(), "Hard kill timeout in seconds (optional, no default timeout)")),
    run_in_background: opt(
      described(
        bool(),
        "Start the command in the background immediately and return its task_id. Completion arrives as a <pi-famulus-wake kind=\"task\"> message.",
      ),
    ),
  },
  { open: true },
);

const bashStructuredOutput = obj(
  {
    output: str(),
    truncated: bool(),
    fullOutputPath: opt(str()),
    exitCode: num(),
    background: opt(bool()),
    taskId: opt(str()),
  },
  { open: true },
);

export interface BashWrapSources {
  readonly isEnabled: () => boolean;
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

export function createBashWrap(sources: BashWrapSources): Wrap {
  return {
    kind: "tool",
    tool: "bash",
    wrap(base: ToolRegistration): ToolRegistration {
      const famulusDesc = fill("tools.bash.description", {
        shell: "sh",
        foregroundBudget: "20s",
      });
      return {
        ...base,
        description: `${base.description}\n\n${famulusDesc}`,
        parameters: bashParameters,
        structuredOutputSchema: bashStructuredOutput,
        execute: async (rawArgs, api, context) => {
          if (!sources.isEnabled()) {
            return base.execute(rawArgs, api, context);
          }

          const args = (rawArgs ?? {}) as {
            command?: string;
            timeout?: number;
            run_in_background?: boolean;
          };
          const command = typeof args.command === "string" ? args.command : "";
          const isMain = await topLevel(api, context);

          if (args.run_in_background && (!isMain || api.caller === "tools")) {
            return {
              isError: true,
              output: textOut("Background bash (run_in_background: true) is not available inside subagents or code-mode scripts; run commands in the foreground."),
            };
          }

          const shape = waitShape(command);
          if (shape) {
            return {
              isError: true,
              output: textOut(
                formatWaitGuardReason(shape, {
                  hostCanWake: isMain,
                  autoBackgroundBash: isMain,
                  isScriptCall: api.caller === "tools",
                }),
              ),
            };
          }

          const open = sources.getHarness();
          const holding = sources.getHolding();
          const loc = open ? await open.location(conversationKey(api.conversationId), context).catch(() => undefined) : undefined;

          if (!loc || !isThisDevice(holding, loc.machine)) {
            return base.execute(rawArgs, api, context);
          }

          const res = await chord(
            async (ctx) =>
              (await ctx.get(FamulusBridge, {})).bashRun(
                {
                  command,
                  cwd: loc.folder,
                  ...(typeof args.timeout === "number" ? { timeoutSec: args.timeout } : {}),
                  ...(typeof args.run_in_background === "boolean" ? { runInBackground: args.run_in_background } : {}),
                  foregroundOnly: !isMain || api.caller === "tools",
                },
                ctx,
              ),
            context,
          );

          if (res.kind === "unavailable") {
            return base.execute(rawArgs, api, context);
          }

          if (res.kind === "backgrounded") {
            const elapsed = formatDuration(res.elapsedMs);
            const outputSoFar = res.output
              ? `Output so far (full log: ${res.outputPath}):\n${res.output}`
              : `Full log: ${res.outputPath}.`;
            const text = res.queued
              ? fill("tools.bash.result.backgrounded-queued", { taskId: res.taskId, elapsed })
              : fill("tools.bash.result.backgrounded", { taskId: res.taskId, elapsed, outputSoFar });
            return {
              output: textOut(text),
              structuredOutput: {
                output: res.output,
                truncated: false,
                fullOutputPath: res.outputPath,
                exitCode: 0,
                background: true,
                taskId: res.taskId,
              },
            };
          }

          const failed = res.exitCode !== 0;
          const tailNote = res.truncated && res.fullOutputPath
            ? `\n\n[Output truncated. Full output: ${res.fullOutputPath}]`
            : "";
          const exitNote = failed ? `\n\nCommand exited with code ${res.exitCode}` : "";
          const text =
            `${res.output}${tailNote}${exitNote}`.trim() ||
            (failed ? `Command exited with code ${res.exitCode}` : "(no output)");
          return {
            ...(failed ? { isError: true } : {}),
            output: textOut(text),
            structuredOutput: {
              output: res.output,
              truncated: res.truncated,
              ...(res.fullOutputPath ? { fullOutputPath: res.fullOutputPath } : {}),
              exitCode: res.exitCode,
              background: false,
              taskId: res.taskId,
            },
          };
        },
      };
    },
  };
}
