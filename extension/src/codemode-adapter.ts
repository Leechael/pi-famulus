/**
 * Thin Codemode adapter wrapping Pi's built-in `createCodemodeExtension` (§2).
 *
 * Keeps Pi's official QuickJS VM, grammar, store, models, and MCP discovery intact
 * while projecting the script-facing tool view so that:
 *   - `tools.bash` exposes ONLY `{ command: string, timeout?: number }` (additionalProperties: false)
 *     and rejects `run_in_background` and any unknown fields explicitly;
 *   - `tools.bash` always runs to completion (no 20s auto-backgrounding) and resolves with
 *     structured `{ output, truncated, exit_code, wall_time_seconds, full_output_path?, queued_seconds? }`
 *     on any real integer exit code (including non-zero);
 *   - `task_start` and `monitor` are excluded from `ALL_TOOLS`, `api()`, `searchTools()`,
 *     the `<codemode>` section, AND blocked at runtime if invoked from inside a script;
 *   - Every Codemode invocation binds a unique `leaseId` in `ScriptCallTracker` (per session),
 *     and atomically revokes that lease in the Rust manager on finish, throw, timeout, or abort.
 */
import { randomUUID } from "node:crypto";
import { Type } from "typebox";
import {
  createCodemodeExtension,
  type ExtensionAPI,
  type ExtensionToolContext,
  type ToolDefinition,
} from "@earendil-works/pi-coding-agent";
import type { ManagerClient } from "./manager-client.ts";
import { fill } from "./prompts.generated.ts";
import { safeShellDialect } from "./shell-dialect.ts";
import type { CodemodeMode, ScriptCallTracker } from "./session-policy.ts";

export const CODEMODE_TOOL_NAME = "codemode";
export const BLOCKED_IN_CODEMODE = new Set(["task_start", "monitor"]);

const ALLOWED_BASH_SCRIPT_KEYS = new Set(["command", "timeout"]);

export const codemodeBashParameters = Type.Object(
  {
    command: Type.String({
      description: "Command to run in the current working directory.",
    }),
    timeout: Type.Optional(
      Type.Number({
        description: "Execution limit in seconds from process start. Expiry rejects the call.",
      }),
    ),
  },
  { additionalProperties: false },
);

export const codemodeBashOutputSchema = Type.Object({
  output: Type.String(),
  truncated: Type.Boolean(),
  exit_code: Type.Number(),
  wall_time_seconds: Type.Number(),
  full_output_path: Type.Optional(Type.String()),
  queued_seconds: Type.Optional(Type.Number()),
});

/** Validate `tools.bash` args inside a Codemode script: strictly reject unknown keys (e.g. run_in_background). */
export function validateCodemodeBashArgs(
  args: unknown,
  opts?: { exposeTaskStart?: boolean },
): { command: string; timeout?: number } {
  const exposeTaskStart = opts?.exposeTaskStart ?? false;
  if (typeof args !== "object" || args === null || Array.isArray(args)) {
    throw new Error("tools.bash expects an object { command: string, timeout?: number }");
  }
  const rec = args as Record<string, unknown>;
  for (const key of Object.keys(rec)) {
    if (!ALLOWED_BASH_SCRIPT_KEYS.has(key)) {
      if (key === "run_in_background") {
        const hint = exposeTaskStart ? " Use task_start outside the script for background work." : "";
        throw new Error(
          `tools.bash does not accept run_in_background. Inside codemode scripts, shell calls always wait for exit.${hint}`,
        );
      }
      throw new Error(
        `tools.bash does not accept unknown field "${key}". Expected { command: string, timeout?: number }.`,
      );
    }
  }
  if (typeof rec.command !== "string") {
    throw new Error("tools.bash requires command: string");
  }
  if (rec.timeout !== undefined && (typeof rec.timeout !== "number" || !Number.isFinite(rec.timeout) || rec.timeout <= 0)) {
    throw new Error("tools.bash timeout must be a finite positive number of seconds");
  }
  return rec.timeout !== undefined
    ? { command: rec.command, timeout: rec.timeout }
    : { command: rec.command };
}

/** Build the projected script-view of tools (filtering blocked tools and reshaping bash). */
export function projectScriptTools<T extends { name: string; description?: string; parameters?: unknown; outputSchema?: unknown; promptGuidelines?: string[]; exposure?: string }>(
  tools: readonly T[],
  shellDialect: string,
): T[] {
  return tools
    .filter((t) => !BLOCKED_IN_CODEMODE.has(t.name))
    .map((t) => {
      if (t.name !== "bash") return t;
      return {
        ...t,
        description: fill("tools.bash.description.codemode", { shell: shellDialect }),
        parameters: codemodeBashParameters,
        outputSchema: codemodeBashOutputSchema,
        promptGuidelines: [],
      };
    });
}

export interface CodemodeAdapterOptions {
  mode: CodemodeMode;
  tracker: ScriptCallTracker;
  getSessionKey: () => string;
  getClient: () => ManagerClient | null;
  getShellPath?: () => string | undefined;
  /** Whether the enclosing session exposes `task_start` outside scripts. */
  exposeTaskStart?: boolean;
  /** Optional override for tests: inject a custom factory instead of Pi's built-in. */
  factory?: typeof createCodemodeExtension;
}

/**
 * Wrap a tool-definition's `execute` so any Codemode invocation:
 *   1. Registers its `(sessionKey, toolCallId) -> leaseId` in `tracker`
 *   2. Projects `ctx.tools` (hides `task_start`/`monitor`, reshapes `bash`)
 *   3. Atomically revokes the lease in the Rust manager on completion, error, timeout, or abort.
 */
function wrapCodemodeTool(
  def: ToolDefinition<any, any>,
  opts: CodemodeAdapterOptions,
): ToolDefinition<any, any> {
  const exposeTaskStart = opts.exposeTaskStart ?? false;
  const modeDesc = exposeTaskStart
    ? "Combine calls, filter output or branch on results in JavaScript. Shell calls wait for exit. For background work, call task_start directly outside the script."
    : "Combine calls, filter output or branch on results in JavaScript. Shell calls wait for exit. Use finite commands.";

  return {
    ...def,
    description: `${modeDesc}\n\n${def.description}`,
    defaultActive: true,
    execute: async (toolCallId, params, signal, onUpdate, ctx) => {
      const sessionKey = opts.getSessionKey();
      const leaseId = `script_${randomUUID()}`;
      opts.tracker.enter(sessionKey, toolCallId, leaseId);
      const shellDialect = safeShellDialect(opts.getShellPath?.());
      const wrappedCtx: ExtensionToolContext | undefined = ctx
        ? (Object.create(ctx, {
            tools: {
              enumerable: true,
              get() {
                return projectScriptTools((ctx as ExtensionToolContext).tools ?? [], shellDialect);
              },
            },
          }) as ExtensionToolContext)
        : undefined;
      try {
        return await def.execute(toolCallId, params, signal, onUpdate, wrappedCtx ?? ctx);
      } finally {
        opts.tracker.leave(sessionKey, toolCallId);
        const client = opts.getClient();
        if (client?.isAvailable()) {
          await client.revokeScriptLease(leaseId).catch(() => {});
        }
      }
    },
  } as ToolDefinition<any, any>;
}

/**
 * Install the Codemode thin adapter when `mode` is `"on"` or `"only"`.
 * In `"off"` mode this is a complete no-op.
 */
export function registerCodemodeAdapter(
  pi: ExtensionAPI,
  opts: CodemodeAdapterOptions,
): void {
  if (opts.mode === "off") return;

  const factory = opts.factory ?? createCodemodeExtension;
  const builtin = factory({ mode: opts.mode });

  // Intercept tool registration & prompt-section queries from Pi's official extension.
  const proxyPi = new Proxy(pi, {
    get(target, prop, receiver) {
      if (prop === "registerTool") {
        return (def: ToolDefinition<any, any>) => {
          if (def.name === CODEMODE_TOOL_NAME) {
            return target.registerTool(wrapCodemodeTool(def, opts));
          }
          return target.registerTool(def);
        };
      }
      if (prop === "getAllTools") {
        return () => {
          const all = target.getAllTools();
          const shellDialect = safeShellDialect(opts.getShellPath?.());
          return projectScriptTools(all, shellDialect);
        };
      }
      if (prop === "getActiveTools") {
        return () => target.getActiveTools().filter((name) => !BLOCKED_IN_CODEMODE.has(name));
      }
      const value = Reflect.get(target, prop, receiver);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });

  builtin(proxyPi);

  // Hard runtime guard: block `task_start` / `monitor` from any Codemode script,
  // and strictly reject unknown fields (including `run_in_background`) on `tools.bash`.
  pi.on("tool_call", async (event) => {
    const parentId = (event as { parentToolCallId?: string }).parentToolCallId;
    const lease = opts.tracker.lookup(opts.getSessionKey(), parentId);
    if (!lease) return undefined;
    const exposeTaskStart = opts.exposeTaskStart ?? false;
    if (BLOCKED_IN_CODEMODE.has(event.toolName)) {
      const hint = exposeTaskStart
        ? " For background work or monitoring, call it directly outside the script."
        : " Run finite commands in the foreground instead.";
      return {
        block: true,
        reason: `Tool "${event.toolName}" is not available inside codemode scripts.${hint}`,
      };
    }
    if (event.toolName === "bash") {
      try {
        validateCodemodeBashArgs(event.input, { exposeTaskStart });
      } catch (err) {
        return {
          block: true,
          reason: err instanceof Error ? err.message : String(err),
        };
      }
    }
    return undefined;
  });
}
