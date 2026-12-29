/**
 * bash tool override (design doc §4.2).
 *
 * Routes bash commands through pi-famulus:
 * - foreground commands wait up to `foregroundBudgetMs` (default 20000,
 *   configurable) and are then moved to the background instead of blocking;
 * - bare sleep / idle-loop commands are rejected with guidance;
 * - when the manager is unavailable, execution falls back to a local
 *   child_process implementation that mimics the built-in bash tool
 *   (degraded but never broken).
 *
 * Result details stay compatible with BashToolDetails
 * ({ truncation?, fullOutputPath? }); extension fields are added alongside.
 */
import { closeSync, fstatSync, openSync, readSync, statSync } from "node:fs";
import { spawn } from "node:child_process";
import { BoundedOutput } from "./bounded-output";
import { Type, type Static } from "typebox";
import {
  getShellConfig,
  type AgentToolResult,
  type BashToolDetails,
  type ExtensionContext,
  type ToolDefinition,
} from "@earendil-works/pi-coding-agent";
import { taskOutputPath, type FamulusConfig } from "./config";
import { realClock, type Clock, type ClockTimer } from "./clock";
import { backgroundRowText, formatBackgroundNotice, truncateTail } from "./format";
import { toolComponent } from "./tui/tool-component";
import { scrubTty } from "./tui/conversation-view";
import type { WorkIndex } from "./work-index";
import type { ManagerClient } from "./manager-client";
import { fill, PROMPTS } from "./prompts.generated";
import { resolveSessionShell, safeShellDialect } from "./shell-dialect";
import type { ResolvedSessionPolicy } from "./session-policy";
import { validateCodemodeBashArgs } from "./codemode-adapter";
import {
  appendStatus,
  bareSleepError,
  collectOutput,
  formatFinishedOutput,
  killedBy,
  exitedStatus,
  killedStatus,
  timedOutStatus,
  SHELL_MAX_BYTES,
  SHELL_MAX_LINES,
  waitForShell,
  withAbort,
} from "./shell-exec";

/** After a timeout or abort kill, how long to still read output. */
const LOCAL_KILL_GRACE_MS = 500;

/** Kills of the local commands now running. */
const runningLocal = new Set<() => void>();

/** A command in its own group misses a terminal's Ctrl-C, so pass it on. */
function onSigint(): void {
  for (const kill of runningLocal) kill();
  process.off("SIGINT", onSigint);
  // With no other listener, die of the signal as we would have without this one.
  if (process.listenerCount("SIGINT") === 0) process.kill(process.pid, "SIGINT");
}

/** Listen for SIGINT only while a local command runs; returns the untrack. */
function trackLocal(kill: () => void): () => void {
  if (process.platform === "win32") return () => {};
  // First in line, so the count above still includes one-time listeners.
  if (runningLocal.size === 0) process.prependListener("SIGINT", onSigint);
  runningLocal.add(kill);
  return () => {
    runningLocal.delete(kill);
    if (runningLocal.size === 0) process.off("SIGINT", onSigint);
  };
}

/** Same limits as the built-in bash tool. */
const MAX_LINES = SHELL_MAX_LINES;
const MAX_BYTES = SHELL_MAX_BYTES;

const bashParameters = Type.Object(
  {
    command: Type.String({ description: PROMPTS["tools.bash.param.command"] }),
    timeout: Type.Optional(
      Type.Number({ description: PROMPTS["tools.bash.param.timeout"] }),
    ),
  },
  { additionalProperties: false },
);

type BashParams = { command: string; timeout?: number; run_in_background?: boolean };

/** Wait slice when running in foreground / focus / codemode mode (no auto-background). */
const FOREGROUND_WAIT_SLICE_MS = 60_000;

/**
 * Mirrors the built-in bash outputSchema (pi ≥0.99) so codemode scripts calling
 * `bash()` resolve to the same structured shape the built-in tool returns.
 * pi does not export `bashOutputSchema`, so keep this in sync with BashToolOutput.
 */
const bashOutputSchema = Type.Object({
  output: Type.String(),
  truncated: Type.Boolean(),
  full_output_path: Type.Optional(Type.String()),
  exit_code: Type.Number(),
  wall_time_seconds: Type.Number(),
  queued_seconds: Type.Optional(Type.Number()),
});
type BashToolOutput = Static<typeof bashOutputSchema>;

/** Same cap as the built-in structured output (1 MiB). */
const STRUCTURED_OUTPUT_MAX_BYTES = 1024 * 1024;

/** Full-output slice for structuredContent, keeping the tail like the built-in. */
function structuredOutput(fullText: string): { output: string; truncated: boolean } {
  if (Buffer.byteLength(fullText, "utf8") <= STRUCTURED_OUTPUT_MAX_BYTES) {
    return { output: fullText, truncated: false };
  }
  // Keep the largest tail that fits the cap without materializing the whole
  // output as a second buffer: search a UTF-16 index near the end (each code
  // unit encodes to at least one byte, so the tail starts within `cap` units
  // of the end) and only encode that slice.
  let lo = Math.max(0, fullText.length - STRUCTURED_OUTPUT_MAX_BYTES);
  let hi = fullText.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (Buffer.byteLength(fullText.slice(mid), "utf8") <= STRUCTURED_OUTPUT_MAX_BYTES) hi = mid;
    else lo = mid + 1;
  }
  return { output: fullText.slice(lo), truncated: true };
}

function wallSeconds(startedAtMs: number, endedAtMs: number): number {
  return Math.round((endedAtMs - startedAtMs) / 100) / 10;
}

/** Details shape returned by this override; superset of BashToolDetails. */
export interface FamulusBashDetails extends BashToolDetails {
  backgrounded?: boolean;
  task_id?: string;
}

export interface BashOverrideDeps {
  getClient: () => ManagerClient | null;
  config: FamulusConfig;
  home: string;
  sessionId: () => string;
  /** Extra environment injected into managed child processes (PI_* vars). */
  sessionEnv: (ctx: ExtensionContext) => Record<string, string>;
  /** Register task metadata so exit notifications can describe the task. */
  trackTask: (taskId: string, meta: { kind: string; command: string; cwd?: string; queued?: boolean; nice?: number }) => void;
  /**
   * Mark a task so its task_exited event becomes a parent <pi-famulus-wake kind="task">.
   * Only backgrounded parent bash should call this — sync waits (foreground
   * budget hit, child-bash) must not wake the parent session.
   */
  markNotifyOnExit: (taskId: string) => void;
  clock?: Clock;
  /** Live background work, so a backgrounded row can show its final status. */
  getIndex?: () => WorkIndex | null;
  /** Effective session policy (orchestrate vs focus, continuation capability). */
  getPolicy?: () => Pick<ResolvedSessionPolicy, "autoBackgroundBash" | "hostCanWake">;
  /** Resolve active shellPath from Pi session settings. */
  getShellPath?: () => string | undefined;
  /** Fixed shell dialect override for deterministic cross-OS rendering in tests. */
  shellDialect?: string;
  /** Returns active codemode script lease ID when this call originated inside a codemode script. */
  getScriptLease?: (toolCallId: string) => string | undefined;
}

/** Same collapsed preview as pi's default tool-result view. */
const PREVIEW_LINES = 10;

function isActiveStatus(status: string | undefined): boolean {
  return status === undefined || status === "running" || status === "pending";
}

function rejectBareSleep(command: string, foregroundOnly = false): string | null {
  return bareSleepError(
    command,
    foregroundOnly ? "tools.bash.error.bare-sleep-foreground" : "tools.bash.error.bare-sleep",
  );
}

function resolveTimeoutMs(timeoutSeconds: number | undefined): number | null {
  if (timeoutSeconds === undefined) return null;
  if (!Number.isFinite(timeoutSeconds) || timeoutSeconds <= 0) {
    throw new Error("Invalid timeout: must be a finite number of seconds");
  }
  return Math.round(timeoutSeconds * 1000);
}

function fullEnv(ctx: ExtensionContext, deps: BashOverrideDeps): Record<string, string> {
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value !== undefined) env[key] = value;
  }
  Object.assign(env, deps.sessionEnv(ctx));
  return env;
}

// ---------------------------------------------------------------------------
// Local fallback (manager unavailable): mimics the built-in bash tool.
// ---------------------------------------------------------------------------

async function executeLocal(
  params: BashParams,
  signal: AbortSignal | undefined,
  ctx: ExtensionContext,
  clock: Clock,
  env: Record<string, string>,
  customShellPath?: string,
): Promise<AgentToolResult<FamulusBashDetails | undefined>> {
  const timeoutMs = resolveTimeoutMs(params.timeout);
  const startedAtMs = clock.now();
  // Resolve Pi's configured shellPath (or Pi's default getShellConfig()).
  let shell: ReturnType<typeof getShellConfig>;
  try {
    const resolved = resolveSessionShell(customShellPath);
    shell = {
      shell: resolved.spec.path,
      args: resolved.spec.args,
      ...(resolved.spec.command_transport === "stdin" || resolved.spec.command_transport === "argv"
        ? { commandTransport: resolved.spec.command_transport }
        : {}),
    };
  } catch (err) {
    throw new Error(`Failed to start shell: ${(err as Error).message}`);
  }
  const viaStdin = shell.commandTransport === "stdin";

  const collector = new BoundedOutput({
    maxBytes: MAX_BYTES,
    maxLines: MAX_LINES,
    // structuredOutput() keeps up to this much tail.
    tailBytes: STRUCTURED_OUTPUT_MAX_BYTES,
  });
  const output = await new Promise<{ exitCode: number | null; signal: string | null; timedOut: boolean; aborted: boolean }>(
    (resolve, reject) => {
      const child = spawn(shell.shell, viaStdin ? shell.args : [...shell.args, params.command], {
        cwd: ctx.cwd,
        env,
        stdio: [viaStdin ? "pipe" : "ignore", "pipe", "pipe"],
        windowsHide: true,
        // Its own process group, so a timeout or abort reaches what it started.
        detached: process.platform !== "win32",
      });
      if (viaStdin) {
        // Swallow EPIPE if the shell exits before consuming stdin (pi's runner does the same).
        child.stdin?.on("error", () => {});
        child.stdin?.end(params.command);
      }
      let settled = false;
      let timedOut = false;
      let aborted = false;
      let timer: ClockTimer | null = null;
      let graceTimer: ClockTimer | null = null;
      const finish = (exitCode: number | null, killSignal: string | null) => {
        if (settled) return;
        settled = true;
        if (timer !== null) clock.clearTimeout(timer);
        if (graceTimer !== null) clock.clearTimeout(graceTimer);
        untrack();
        signal?.removeEventListener("abort", onAbort);
        resolve({ exitCode, signal: killSignal, timedOut, aborted });
      };
      const kill = () => {
        try {
          if (process.platform !== "win32" && child.pid) process.kill(-child.pid, "SIGKILL");
          else child.kill("SIGKILL");
        } catch {
          // already dead
        }
        // A descendant that left the group can hold the pipes open for good.
        graceTimer ??= clock.setTimeout(() => {
          child.stdout?.destroy();
          child.stderr?.destroy();
          finish(child.exitCode, child.signalCode);
        }, LOCAL_KILL_GRACE_MS);
      };
      const onAbort = () => {
        aborted = true;
        kill();
      };
      const untrack = trackLocal(kill);
      timer =
        timeoutMs !== null
          ? clock.setTimeout(() => {
              timedOut = true;
              kill();
            }, timeoutMs)
          : null;
      if (timer !== null) clock.unref?.(timer);
      signal?.addEventListener("abort", onAbort, { once: true });
      if (signal?.aborted) onAbort();
      collector.attach(child.stdout, child.stderr);
      child.on("error", (err) => {
        untrack();
        if (timer !== null) clock.clearTimeout(timer);
        signal?.removeEventListener("abort", onAbort);
        if (!settled) {
          settled = true;
          reject(new Error(`Failed to start shell: ${err.message}`));
        }
      });
      child.on("close", (code, killSignal) => finish(code, killSignal));
    },
  );

  const collected = await collector.finish();
  const t = truncateTail(collected.text, MAX_LINES, MAX_BYTES);
  const totalLines = collected.totalLines;
  let text = t.text || "(no output)";
  let details: FamulusBashDetails | undefined;
  if (t.truncated || collected.headDropped) {
    const fullOutputPath = collected.fullOutputPath;
    const outputLines = t.text.length === 0 ? 0 : t.text.split("\n").length;
    const startLine = totalLines - outputLines + 1;
    details = {
      truncation: {
        content: t.text,
        truncated: true,
        truncatedBy: totalLines > MAX_LINES ? "lines" : "bytes",
        totalLines,
        totalBytes: collected.totalBytes,
        outputLines,
        outputBytes: Buffer.byteLength(t.text, "utf8"),
        lastLinePartial: false,
        firstLineExceedsLimit: false,
        maxLines: MAX_LINES,
        maxBytes: MAX_BYTES,
      },
      fullOutputPath,
    };
    text += fullOutputPath
      ? `\n\n[Showing lines ${startLine}-${totalLines} of ${totalLines}. Full output: ${fullOutputPath}]`
      : `\n\n[Showing lines ${startLine}-${totalLines} of ${totalLines}. Full output unavailable]`;
  }

  if (output.aborted) throw new Error(appendStatus(text, "Command aborted"));
  if (output.timedOut && params.timeout !== undefined) {
    throw new Error(appendStatus(text, timedOutStatus(params.timeout)));
  }
  if (output.exitCode === null) throw new Error(appendStatus(text, killedBy(output.signal)));
  const { output: structuredText, truncated: structuredTruncated } = structuredOutput(collected.text);
  const structuredContent: BashToolOutput = {
    output: structuredText,
    truncated: structuredTruncated || collected.headDropped,
    ...(details?.fullOutputPath ? { full_output_path: details.fullOutputPath } : {}),
    exit_code: output.exitCode,
    wall_time_seconds: wallSeconds(startedAtMs, clock.now()),
  };
  if (output.exitCode !== 0) {
    // Mirror the built-in bash tool: non-zero exits resolve to an isError
    // result carrying structuredContent instead of rejecting.
    return {
      content: [{ type: "text", text: appendStatus(text, `Command exited with code ${output.exitCode}`) }],
      details,
      structuredContent,
      isError: true,
    };
  }
  return { content: [{ type: "text", text }], details, structuredContent };
}

// ---------------------------------------------------------------------------
// Tool definition
// ---------------------------------------------------------------------------

const PARTIAL_TAIL_BYTES = 2048;
const PARTIAL_MAX_LINES = 5;
const PARTIAL_MAX_CHARS = 400;
const CONTROL_CHARS_RE = /[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/g;

/**
 * Read a safe, bounded tail snippet for the C1 auto-background receipt (D6).
 * Never exposes `outputPath`. Distinguishes missing/empty, unreadable,
 * whitespace-only, and truncated tails; scrubs TTY/control bytes.
 */
export function readPartialOutputSnippet(outputPath: string): string {
  let size: number;
  try {
    size = statSync(outputPath).size;
  } catch (err) {
    const code = (err as NodeJS.ErrnoException).code;
    if (code === "ENOENT") return "No output captured yet.";
    return "Captured output unavailable.";
  }
  if (size === 0) return "No output captured yet.";

  let rawText: string;
  let slicedStart = false;
  let fd: number | undefined;
  try {
    fd = openSync(outputPath, "r");
    const realSize = fstatSync(fd).size;
    if (realSize === 0) return "No output captured yet.";
    const start = Math.max(0, realSize - PARTIAL_TAIL_BYTES);
    slicedStart = start > 0;
    const len = realSize - start;
    const buf = Buffer.alloc(len);
    let off = 0;
    while (off < len) {
      const n = readSync(fd, buf, off, len - off, start + off);
      if (n <= 0) break;
      off += n;
    }
    const raw = buf.subarray(0, off);
    let text = raw.toString("utf8");
    if (slicedStart) {
      text = text.replace(/^\uFFFD+/, "");
    }
    rawText = text;
  } catch {
    return "Captured output unavailable.";
  } finally {
    if (fd !== undefined) {
      try {
        closeSync(fd);
      } catch {
        // ignore
      }
    }
  }

  const cleaned = scrubTty(rawText)
    .replace(/\r\n/g, "\n")
    .replace(/\r/g, "\n")
    .replace(CONTROL_CHARS_RE, "");

  if (cleaned.trim().length === 0) {
    return "Output captured so far: (whitespace only).";
  }

  const withoutTrailingBlank = cleaned.replace(/\n+$/, "");
  const allLines = withoutTrailingBlank.split("\n");
  const keptLines = allLines.slice(-PARTIAL_MAX_LINES);
  let snippet = keptLines.join("\n");
  const charTruncated = snippet.length > PARTIAL_MAX_CHARS;
  if (charTruncated) {
    let start = snippet.length - PARTIAL_MAX_CHARS;
    // Avoid starting on a trailing UTF-16 low surrogate.
    if (start > 0 && snippet.charCodeAt(start) >= 0xdc00 && snippet.charCodeAt(start) <= 0xdfff) {
      start++;
    }
    snippet = snippet.slice(start);
  }
  const truncated = slicedStart || allLines.length > PARTIAL_MAX_LINES || charTruncated;
  const header = truncated ? "Output captured so far (truncated tail):" : "Output captured so far:";
  return `${header}\n${snippet}`;
}

export function describeBashTool(
  deps: Pick<BashOverrideDeps, "config" | "getPolicy" | "getShellPath" | "shellDialect">,
): { description: string; promptSnippet: string } {
  const policy = deps.getPolicy?.() ?? { autoBackgroundBash: true, hostCanWake: true };
  const dialect = deps.shellDialect ?? safeShellDialect(deps.getShellPath?.());
  const foregroundBudgetLabel = `${Math.round((deps.config?.foregroundBudgetMs ?? 20_000) / 1000)}s`;
  return {
    description: policy.autoBackgroundBash
      ? fill("tools.bash.description", { shell: dialect, foregroundBudget: foregroundBudgetLabel })
      : fill("tools.bash.description.foreground", { shell: dialect }),
    promptSnippet: policy.autoBackgroundBash
      ? PROMPTS["tools.bash.snippet"]
      : PROMPTS["tools.bash.snippet.foreground"],
  };
}

export function createBashOverride(
  deps: BashOverrideDeps,
): ToolDefinition<typeof bashParameters, FamulusBashDetails | undefined> {
  const policyNow = () =>
    deps.getPolicy?.() ?? { autoBackgroundBash: true, hostCanWake: true };
  const { description, promptSnippet } = describeBashTool(deps);

  return {
    name: "bash",
    label: "Bash",
    description,
    promptSnippet,
    promptGuidelines: [...PROMPTS["tools.bash.rules"]],
    parameters: bashParameters,
    outputSchema: bashOutputSchema,
    renderResult(result, { expanded }, theme, context) {
      const details = result.details as FamulusBashDetails | undefined;
      if (details?.backgrounded && details.task_id) {
        const taskId = details.task_id;
        const index = deps.getIndex?.() ?? null;
        const state = context.state as { unsubscribe?: () => void };
        const item = index?.get(taskId);
        if (index && !state.unsubscribe && (!item || isActiveStatus(item.status))) {
          // Redraw this row as the task appears or finishes; stop once it has.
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
      // Progress \r, tabs, and cursor sequences would scramble the row.
      const lines = scrubTty(text).split("\n");
      const shown = expanded ? lines : lines.slice(0, PREVIEW_LINES);
      const out = shown.map((l) => theme.fg("toolOutput", l));
      if (shown.length < lines.length) {
        out.push(theme.fg("muted", `... (${lines.length - shown.length} more lines, ctrl+o to expand)`));
      }
      return toolComponent(out) as never;
    },
    async execute(toolCallId, params, signal, onUpdate, ctx) {
      const input = params as BashParams;
      const policy = policyNow();
      const scriptLease = deps.getScriptLease?.(toolCallId);
      const isScriptCall = scriptLease !== undefined;
      if (isScriptCall) {
        // Strict check inside Codemode scripts: reject run_in_background & unknown fields.
        validateCodemodeBashArgs(params, { exposeTaskStart: policy.hostCanWake });
      }
      const timeoutMs = resolveTimeoutMs(input.timeout);
      // D1: When the caller explicitly requests a hard timeout at or before the
      // foreground budget, wait for terminal completion instead of returning a
      // false "continues in the background" receipt while the daemon kills it.
      const autoBg =
        !isScriptCall &&
        policy.autoBackgroundBash &&
        (timeoutMs === null || timeoutMs > deps.config.foregroundBudgetMs);
      const allowExplicitLegacyBg = !isScriptCall && policy.hostCanWake && input.run_in_background === true;

      const sleepError = rejectBareSleep(input.command, isScriptCall || !policy.hostCanWake);
      if (sleepError) throw new Error(sleepError);

      const shellPath = deps.getShellPath?.();
      // Validate explicit shellPath up front (never silently fall back to /bin/sh).
      const resolvedShell = resolveSessionShell(shellPath);

      const client = deps.getClient();
      const managed = client !== null && (await client.ensureAvailable());
      if (!managed || client === null) {
        // Degraded mode: run locally like the built-in bash tool.
        return executeLocal(input, signal, ctx, deps.clock ?? realClock, fullEnv(ctx, deps), shellPath);
      }

      const clock = deps.clock ?? realClock;
      const startedAtMs = clock.now();
      let start;
      try {
        start = await client.start({
          kind: "shell",
          command: input.command,
          cwd: ctx.cwd,
          env: fullEnv(ctx, deps),
          run_in_background: allowExplicitLegacyBg,
          timeout_ms: timeoutMs,
          origin: { via: allowExplicitLegacyBg ? "bash-bg" : "bash-fg" },
          shell: resolvedShell.spec,
          ...(scriptLease ? { script_lease: scriptLease } : {}),
        });
      } catch (err) {
        if (isScriptCall) {
          throw new Error(
            `Failed to start shell in manager: ${err instanceof Error ? err.message : String(err)}`,
          );
        }
        // Manager request failed mid-session; degrade to local execution.
        return executeLocal(input, signal, ctx, clock, fullEnv(ctx, deps), shellPath);
      }
      const startQueued = start.queued === true || start.pid === 0;
      deps.trackTask(start.task_id, { kind: "shell", command: input.command, cwd: ctx.cwd, queued: startQueued, nice: start.nice });
      const outputPath = taskOutputPath(deps.home, deps.sessionId(), start.task_id);

      if (allowExplicitLegacyBg) {
        deps.markNotifyOnExit(start.task_id);
        return {
          content: [
            {
              type: "text",
              text: startQueued
                ? fill("tools.task_start.result.queued", { taskId: start.task_id })
                : fill("tools.task_start.result.running", { taskId: start.task_id }),
            },
          ],
          details: { fullOutputPath: outputPath, backgrounded: true, task_id: start.task_id },
        };
      }

      if (startQueued && !isScriptCall) {
        onUpdate?.({
          content: [{ type: "text", text: `Task ${start.task_id} is queued for capacity.` }],
          details: { fullOutputPath: outputPath, task_id: start.task_id },
        });
      }

      // Foreground execution:
      // - Direct orchestrate parent: wait up to foregroundBudgetMs (queue + run), then background.
      // - Focus mode / Child / Non-continuing / Codemode script: NEVER auto-background.
      let waitResult: { done: boolean; exit_code?: number | null; queued?: boolean; queue_ms?: number };
      let queueMs = 0;
      if (autoBg) {
        try {
          waitResult = await withAbort(waitForShell(client, start.task_id, deps.config.foregroundBudgetMs), signal, () => {
            client.stop(start.task_id, "tool").catch(() => {});
          });
        } catch (err) {
          if ((err as Error).message === "aborted") {
            throw new Error("Command aborted (background task stopped)");
          }
          // Lost contact with the manager while waiting; omit outputPath while active.
          deps.markNotifyOnExit(start.task_id);
          return {
            content: [
              {
                type: "text",
                text:
                  `Lost contact with pi-famulus while waiting for task ${start.task_id}. ` +
                  "The command may still be running. Use task_list/task_output to check on it once the manager is back.",
              },
            ],
            details: { fullOutputPath: outputPath, backgrounded: true, task_id: start.task_id },
          };
        }

        if (!waitResult.done) {
          // D1: recheck status once before emitting a background receipt so an
          // exit or timeout kill landing right at the budget deadline resolves inline.
          let settledProbe: { status: string; exit_code: number | null } | null = null;
          try {
            const p = await client.output(start.task_id, 0, 1);
            if (p.status !== "running") {
              settledProbe = { status: p.status, exit_code: p.exit_code };
            }
          } catch {
            // Proceed with background receipt if the probe itself fails.
          }
          if (settledProbe) {
            waitResult = {
              done: true,
              exit_code: settledProbe.exit_code,
              queued: false,
              queue_ms: waitResult.queue_ms,
            };
          } else {
            const stillQueued = waitResult.queued === true;
            const elapsedMs = Math.max(0, clock.now() - startedAtMs);
            deps.trackTask(start.task_id, {
              kind: "shell",
              command: input.command,
              cwd: ctx.cwd,
              queued: stillQueued,
              nice: start.nice,
            });
            deps.markNotifyOnExit(start.task_id);
            const outputSoFar = stillQueued ? undefined : readPartialOutputSnippet(outputPath);
            return {
              content: [
                {
                  type: "text",
                  text: formatBackgroundNotice(start.task_id, input.command, outputPath, {
                    queued: stillQueued,
                    elapsedMs,
                    ...(outputSoFar !== undefined ? { outputSoFar } : {}),
                  }),
                },
              ],
              details: { fullOutputPath: outputPath, backgrounded: true, task_id: start.task_id },
            };
          }
        }
        queueMs = waitResult.queue_ms ?? 0;
      } else {
        // Non-auto-backgrounding wait: timeout counts strictly from execution start (leaving queue).
        let startedRunning = !startQueued;
        let runDeadline = startedRunning && timeoutMs !== null ? clock.now() + timeoutMs : null;
        for (;;) {
          const slice =
            runDeadline === null
              ? FOREGROUND_WAIT_SLICE_MS
              : Math.min(FOREGROUND_WAIT_SLICE_MS, Math.max(1, runDeadline - clock.now()));
          try {
            waitResult = await withAbort(waitForShell(client, start.task_id, slice), signal, () => {
              client.stop(start.task_id, "tool").catch(() => {});
            });
          } catch (err) {
            if ((err as Error).message === "aborted") {
              throw new Error("Command aborted (task stopped)");
            }
            throw new Error(
              `Lost contact with pi-famulus while waiting for task ${start.task_id}: ${(err as Error).message}`,
            );
          }
          if (waitResult.done) {
            queueMs = waitResult.queue_ms ?? queueMs;
            break;
          }
          if (waitResult.queue_ms !== undefined) queueMs = waitResult.queue_ms;
          if (!startedRunning && !waitResult.queued) {
            startedRunning = true;
            if (timeoutMs !== null) runDeadline = clock.now() + timeoutMs;
          }
          if (runDeadline !== null && clock.now() >= runDeadline) {
            await client.stop(start.task_id, "timeout").catch(() => {});
            const collected = await collectOutput(client, start.task_id).catch(() => null);
            const text = collected ? formatFinishedOutput(collected, outputPath).text : "";
            const queueSeconds = Math.round(queueMs / 100) / 10;
            const status = fill("tools.bash.result.timed-out", {
              timeout: input.timeout ?? 0,
              queueSeconds,
            });
            throw new Error(appendStatus(text, status));
          }
        }
      }

      const collected = await collectOutput(client, start.task_id);
      const { text, details } = formatFinishedOutput(collected, outputPath);
      const exitCode = waitResult.exit_code ?? null;
      // No exit code: killed (timeout, stop, crash), unless the manager
      // finished it as completed with its runner status unobservable.
      if (exitCode === null && collected.status !== "completed") {
        throw new Error(appendStatus(text, await killedStatus(client, start.task_id, input.timeout)));
      }
      if (exitCode === null) {
        if (isScriptCall) {
          throw new Error(appendStatus(text, "Command terminated without an observable exit code"));
        }
        return { content: [{ type: "text", text }], details };
      }
      const { output: structuredText, truncated: structuredTruncated } = structuredOutput(collected.text);
      const queuedSeconds = queueMs > 0 ? Math.round(queueMs / 100) / 10 : undefined;
      const structuredContent: BashToolOutput = {
        output: structuredText,
        truncated: structuredTruncated || collected.windowed,
        full_output_path: outputPath,
        exit_code: exitCode,
        wall_time_seconds: wallSeconds(startedAtMs, clock.now()),
        ...(queuedSeconds !== undefined ? { queued_seconds: queuedSeconds } : {}),
      };
      if (exitCode !== 0) {
        // Mirror the built-in bash tool: non-zero exits resolve to an isError
        // result carrying structuredContent instead of rejecting.
        // In Codemode, outputSchema + structuredContent means await tools.bash(...)
        // resolves normally with { exit_code: <non-zero>, ... }.
        return {
          content: [{ type: "text", text: appendStatus(text, await exitedStatus(client, start.task_id, exitCode)) }],
          details,
          structuredContent,
          isError: true,
        };
      }
      return { content: [{ type: "text", text }], details, structuredContent };
    },
  };
}
