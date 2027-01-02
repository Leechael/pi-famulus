import { fill } from "./prompts.generated.ts";

/** Shorter sleeps settle a restart; longer ones wait for something. */
export const WAIT_SLEEP_MIN_S = 10;

export type WaitShape = { kind: "wait"; what: string } | { kind: "detach"; what: string };

/** Remove what the local shell does not execute as words: heredoc bodies, quotes, comments. */
export function shellWords(command: string): string {
  let s = command.replace(/<<-?\s*(['"]?)(\w+)\1[^\n]*\n[\s\S]*?\n\s*\2\s*(?=\n|$)/g, "<<heredoc");
  s = s.replace(/'[^']*'/g, "''").replace(/"(?:\\.|[^"\\])*"/g, '""');
  s = s.replace(/(^|\s)#[^\n]*/g, "$1");
  return s;
}

const SLEEP = /\bsleep\s+(\d+(?:\.\d+)?)/g;
// A sleep inside a loop body (between `do` and its `done`), not one after the loop.
const SLEEP_LOOP = /\b(while|until|for)\b[\s\S]*?\bdo\b(?:(?!\bdone\b)[\s\S])*\bsleep\b/;
const DETACH = /(^|[^&>|])&(?![&>])|\b(nohup|setsid|disown)\b/m;

export function waitShape(command: string): WaitShape | null {
  const words = shellWords(command);
  if (SLEEP_LOOP.test(words)) return { kind: "wait", what: "a loop that sleeps" };
  for (const m of words.matchAll(SLEEP)) {
    if (Number(m[1]) >= WAIT_SLEEP_MIN_S) return { kind: "wait", what: `sleep ${m[1]}` };
  }
  const d = DETACH.exec(words);
  if (d) return { kind: "detach", what: d[2] ?? "&" };
  return null;
}

export interface WaitGuardContext {
  hostCanWake?: boolean;
  autoBackgroundBash?: boolean;
  isScriptCall?: boolean;
}

export function formatWaitGuardReason(shape: WaitShape, ctx?: WaitGuardContext): string {
  const foregroundOnly = ctx?.isScriptCall === true || ctx?.hostCanWake === false;
  const promptId =
    shape.kind === "wait"
      ? foregroundOnly
        ? "guards.error.wait-sleep-foreground"
        : "guards.error.wait-sleep"
      : foregroundOnly
        ? "guards.error.wait-detach-foreground"
        : ctx?.autoBackgroundBash === false
          ? "guards.error.wait-detach-focus"
          : "guards.error.wait-detach";
  return fill(promptId, { what: shape.what });
}
