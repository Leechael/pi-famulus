/**
 * Execution engines for the subagent tool (design doc §4.6):
 *
 * - `runTasks`: zero-config startup ramp — the first `rampStart` tasks
 *   launch immediately, then each subsequent task is delayed by
 *   `rampDelayMs`. Results are preserved in tasks-array ordinal order.
 *   `failFast` stops only not-yet-started tasks (already-started ones run
 *   to completion).
 * - `runChain`: sequential execution with `{previous}` / `{outputs.<label>}`
 *   interpolation. Unknown label references are rejected up front (before any
 *   child starts). A failed step aborts the chain; remaining steps are marked
 *   interrupted.
 *
 * Both are pi-free and registry-free: the caller injects `startChild`.
 */
import type { ChildResult } from "./types";

export const DEFAULT_RAMP_START = 5;
export const DEFAULT_RAMP_DELAY_MS = 600;

export interface StartChildContext {
  /**
   * True once a fail_fast cancellation is in effect. Checked by the registry
   * after admission, so children that have not started yet are cancelled
   * before they spawn a session.
   */
  cancelled: () => boolean;
}

export type SleepFn = (ms: number) => Promise<void>;

export interface RunTasksOptions<T> {
  failFast: boolean;
  startChild: (task: T, ordinal: number, ctx: StartChildContext) => Promise<ChildResult>;
  /** How many tasks to start immediately (default 5). */
  rampStart?: number;
  /** Delay before each task after `rampStart` (default 600ms). */
  rampDelayMs?: number;
  /** Injectable delay so unit tests run without waiting. */
  sleep?: SleepFn;
}

function cancelledResult(): ChildResult {
  return { status: "interrupted", text: "", error: "cancelled (fail_fast)", durationMs: 0 };
}

function failureResult(err: unknown): ChildResult {
  return {
    status: "failed",
    text: "",
    error: err instanceof Error ? err.message : String(err),
    durationMs: 0,
  };
}

const defaultSleep: SleepFn = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** Run all tasks through a startup ramp; the result array follows task order. */
export async function runTasks<T>(
  tasks: readonly T[],
  opts: RunTasksOptions<T>,
): Promise<ChildResult[]> {
  const results = new Array<ChildResult>(tasks.length);
  const rampStart = Math.max(0, Math.floor(opts.rampStart ?? DEFAULT_RAMP_START));
  const delay = Math.max(0, opts.rampDelayMs ?? DEFAULT_RAMP_DELAY_MS);
  const sleep = opts.sleep ?? defaultSleep;
  let failed = false;

  const launch = async (ordinal: number): Promise<void> => {
    if (opts.failFast && failed) {
      results[ordinal] = cancelledResult();
      return;
    }
    try {
      results[ordinal] = await opts.startChild(tasks[ordinal], ordinal, {
        cancelled: () => opts.failFast && failed,
      });
    } catch (err) {
      results[ordinal] = failureResult(err);
    }
    if (results[ordinal].status !== "completed") failed = true;
  };

  const pending: Promise<void>[] = [];
  for (let i = 0; i < tasks.length; i++) {
    if (i >= rampStart && delay > 0) {
      await sleep(delay);
    }
    if (opts.failFast && failed) {
      results[i] = cancelledResult();
      continue;
    }
    pending.push(launch(i));
  }
  await Promise.all(pending);
  return results;
}

// ---------------------------------------------------------------------------
// Chain
// ---------------------------------------------------------------------------

export interface ChainStep {
  prompt: string;
  label?: string;
}

export interface RunChainOptions<T extends ChainStep> {
  startChild: (step: T, ordinal: number, interpolatedPrompt: string) => Promise<ChildResult>;
}

const REF_PATTERN = /\{previous\}|\{outputs\.([A-Za-z0-9_-]+)\}/g;

/** Whether a chain step's prompt is complete without earlier results. */
export function isSelfContained(prompt: string): boolean {
  return prompt.match(REF_PATTERN) === null;
}

/**
 * Validate every step's references before anything starts (§4.6: unknown
 * label reference -> immediate error, nothing launches).
 */
export function validateChainSteps(steps: readonly ChainStep[]): void {
  const defined = new Set<string>();
  for (let i = 0; i < steps.length; i++) {
    const prompt = steps[i].prompt;
    for (const match of prompt.matchAll(REF_PATTERN)) {
      if (match[0] === "{previous}") {
        if (i === 0) {
          throw new Error(`chain step ${i + 1}: {previous} referenced but there is no previous step`);
        }
      } else {
        const label = match[1];
        if (!defined.has(label)) {
          const known = [...defined].join(", ") || "(none)";
          throw new Error(
            `chain step ${i + 1}: unknown label reference {outputs.${label}} — labels defined by earlier steps: ${known}`,
          );
        }
      }
    }
    const label = steps[i].label;
    if (label !== undefined) {
      if (defined.has(label)) {
        throw new Error(`chain step ${i + 1}: duplicate label "${label}"`);
      }
      defined.add(label);
    }
  }
}

/** Substitute {previous} and {outputs.<label>} with prior step result texts. */
export function interpolateChainPrompt(
  prompt: string,
  previous: string | undefined,
  outputs: ReadonlyMap<string, string>,
): string {
  return prompt.replace(REF_PATTERN, (whole, label: string | undefined) => {
    if (whole === "{previous}") return previous ?? "";
    if (label === undefined) {
      throw new Error(`invalid chain reference ${whole}`);
    }
    const text = outputs.get(label);
    if (text === undefined) {
      throw new Error(`unknown label reference {outputs.${label}}`);
    }
    return text;
  });
}

/**
 * Run steps sequentially. A non-completed step aborts the chain: remaining
 * steps are marked interrupted without being started.
 */
export async function runChain<T extends ChainStep>(
  steps: readonly T[],
  opts: RunChainOptions<T>,
): Promise<ChildResult[]> {
  validateChainSteps(steps);
  const results = new Array<ChildResult>(steps.length);
  const outputs = new Map<string, string>();
  let previous: string | undefined;
  let abortedAt = -1;

  for (let i = 0; i < steps.length; i++) {
    if (abortedAt >= 0) {
      results[i] = {
        status: "interrupted",
        text: "",
        error: `skipped: chain aborted after step ${abortedAt + 1} failed`,
        durationMs: 0,
      };
      continue;
    }
    const interpolated = interpolateChainPrompt(steps[i].prompt, previous, outputs);
    let result: ChildResult;
    try {
      result = await opts.startChild(steps[i], i, interpolated);
    } catch (err) {
      result = failureResult(err);
    }
    results[i] = result;
    if (result.status !== "completed") {
      abortedAt = i;
      continue;
    }
    previous = result.text;
    const label = steps[i].label;
    if (label !== undefined) outputs.set(label, result.text);
  }
  return results;
}
