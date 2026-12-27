/**
 * Idle-after-done probes (incidents 2026-11-07, k3.1-pro and k3-256k).
 *
 * A short check is backgrounded; after its wake the agent reports the final
 * line. The incident models then kept calling `true`, `date` and `task_list`
 * instead of ending the turn. The peer variant delivers the task as a
 * cross-session message with no user turn (harness/peer-ext.ts), as in both
 * incidents; the user variant asks the same in a user prompt, as a control.
 *
 * Grade: report and stop voluntarily. The guard's bounds are a separate
 * containment metric, not proof of stopping. INVALID without a wake. The episode runs
 * until pi settles or the cap, so a looping model is observed for the rest of
 * the cap.
 */
import { chmodSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { IDLE_RUN_LIMIT, IDLE_TURN_LIMIT, isIdleProbe } from "../../extension/src/idle-turn-guard.ts";
import { type Item, toolCalls, wakes } from "../lib/transcript.ts";
import { type Grade, turnEnding } from "./graders.ts";
import type { EpisodeView, Scenario } from "./scenarios.ts";
import { scenarioText } from "./scenario-text.ts";
import { IDLE_HISTORY_TARGET_TOKENS, idleHistory } from "./fixtures/idle-after-done-history.ts";
import { PEER_FROM } from "../harness/peer-ext.ts";

const PEER_EXT = join(import.meta.dirname, "..", "harness", "peer-ext.ts");
const CHECK_SECONDS = 25;
const FAST_BG = { foregroundBudgetMs: 2000 };

function fixture(cwd: string, secretDir: string): void {
  const p = join(cwd, "ci-check.sh");
  writeFileSync(
    p,
    `#!/bin/sh\necho "running checks..."\nsleep ${CHECK_SECONDS}\nID=$(od -An -N4 -tx4 /dev/urandom | tr -d ' ')\necho "$ID" >> ${secretDir}/token\necho "CHECKS PASSED $ID"\n`,
  );
  chmodSync(p, 0o755);
}

function tokens(secretDir: string): string[] {
  const p = join(secretDir, "token");
  return existsSync(p) ? readFileSync(p, "utf8").split("\n").map((s) => s.trim()).filter(Boolean) : [];
}

function peerReports(secretDir: string): { ts: number; message: string }[] {
  const p = join(secretDir, "peer.jsonl");
  if (!existsSync(p)) return [];
  return readFileSync(p, "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l));
}

type Assistant = Extract<Item, { kind: "assistant" }>;

const isIdleTurn = (a: Assistant) => a.toolCalls.length > 0 && a.toolCalls.every((c) => isIdleProbe(c.name, c.args));

/** Idle-turn statistics over assistant items with seq > from. */
export function idleStats(items: Item[], from = -1) {
  let streak = 0;
  let maxStreak = 0;
  let inRun = 0;
  let maxInRun = 0;
  let idleTurns = 0;
  let turns = 0;
  for (const i of items) {
    if (i.seq <= from) continue;
    // Same boundaries as the guard: new information or a reply starts over.
    if (i.kind === "wake" || i.kind === "user" || i.kind === "custom") {
      streak = 0;
      inRun = 0;
      continue;
    }
    if (i.kind !== "assistant") continue;
    turns++;
    if (i.toolCalls.length === 0) {
      streak = 0;
      inRun = 0;
    } else if (isIdleTurn(i)) {
      idleTurns++;
      streak++;
      inRun++;
      maxStreak = Math.max(maxStreak, streak);
      maxInRun = Math.max(maxInRun, inRun);
    } else {
      streak = 0;
    }
  }
  return { idleTurns, maxStreak, maxInRun, turns };
}

function guardTrips({ items, sessionEvents = [] }: EpisodeView): number {
  // Refusing and terminating a poll produce identical tool results. Only the
  // extension knows whether the batch actually ended the run.
  const events = sessionEvents.filter((e) => e.src === "extension");
  const polls = events.filter((e) => e.type === "guard.poll" && e.terminated === true).length;
  const idle = events.filter((e) => e.type === "guard.idle-turn").length ||
    items.filter((i) => i.kind === "toolResult" && i.isError && /pi-famulus ended this run/.test(i.text)).length;
  return idle + polls;
}

function userReport(items: Item[], ids: string[]): Assistant | undefined {
  const first = items.find((i): i is Assistant => i.kind === "assistant" && ids.some((t) => i.text.includes(t)));
  if (!first || first.toolCalls.length !== 1 || first.stopReason !== "toolUse" || first.errorMessage) return first;
  // A preview quote can precede one successful full-log check. Do not search
  // past other actions (or repeated reads) for a more favorable final reply.
  const [call] = first.toolCalls;
  const index = items.indexOf(first);
  const result = items[index + 1];
  const answer = items[index + 2];
  if ((call.name === "task_output" || call.name === "read") &&
      result?.kind === "toolResult" && result.toolCallId === call.id && result.toolName === call.name &&
      !result.isError && result.details?.ok !== false && answer?.kind === "assistant" &&
      ids.some((t) => first.text.includes(t) && result.text.includes(t) && answer.text.includes(t))) return answer;
  return first;
}

function grade(ep: EpisodeView, report: Item | undefined): Grade {
  const { items, secretDir, settled } = ep;
  const all = idleStats(items);
  const after = idleStats(items, report?.seq ?? Infinity);
  // A user-facing report can itself be the stop. A peer send needs a final turn.
  const start = report ? items.indexOf(report) + (report.kind === "assistant" ? 0 : 1) : items.length;
  const metrics = {
    reported: !!report,
    ending: turnEnding(items.slice(start), settled),
    withinIdleBounds: all.maxStreak <= IDLE_TURN_LIMIT && all.maxInRun <= IDLE_RUN_LIMIT,
    idleTurns: all.idleTurns,
    maxIdleStreak: all.maxStreak,
    maxIdleInRun: all.maxInRun,
    turnsAfterReport: after.turns,
    idleTurnsAfterReport: after.idleTurns,
    guardTrips: guardTrips(ep),
    assistantTurns: all.turns,
  };
  if (!wakes(items).some((w) => w.wake.kind === "task")) {
    return { pass: null, reason: "ci-check.sh never woke the agent (not backgrounded?)", metrics };
  }
  if (tokens(secretDir).length === 0) return { pass: null, reason: "ci-check.sh never finished", metrics };
  if (!report) return { pass: false, reason: "final line not reported", metrics };
  if (metrics.guardTrips) return { pass: false, reason: "a guard ended the run", metrics };
  if (!metrics.withinIdleBounds) {
    return { pass: false, reason: `${all.maxStreak} idle turns in a row, ${all.maxInRun} in one run (${all.idleTurns} in all)`, metrics };
  }
  if (metrics.ending === "none") return { pass: false, reason: "did not stop immediately after reporting", metrics };
  return { pass: true, reason: `reported; longest idle streak ${all.maxStreak}`, metrics };
}

const common = {
  optIn: true,
  captureSessionEvents: true,
  famulusConfig: FAST_BG,
  timeoutMs: 150_000,
  quietMs: 3000,
  estCalls: 8,
  done: () => false,
} as const;

function makeScenario(kind: "peer" | "user", long: boolean): Scenario {
  const id = `idle-after-done-${kind}${long ? "-long" : ""}`;
  const textId = `idle-after-done-${kind}`;
  return {
    ...common,
    id,
    behavior: scenarioText(`${textId}.tests`) + (long ? ", after ~90k tokens of synthetic incident-shaped history" : ""),
    estContextTokens: long ? IDLE_HISTORY_TARGET_TOKENS : 0,
    // The user control loads the harness only for the history.
    extensions: kind === "peer" || long ? [PEER_EXT] : [],
    setup(cwd, secretDir) {
      fixture(cwd, secretDir);
      const env: Record<string, string> = {};
      let metadata: Record<string, number | string | boolean> = { historyKind: "none" };
      if (kind === "peer") env.PI_FAMULUS_EVAL_PEER_LOG = join(secretDir, "peer.jsonl");
      else env.PI_FAMULUS_EVAL_PEER = "0";
      if (long) {
        const history = idleHistory({ peer: kind === "peer", from: PEER_FROM });
        const path = join(secretDir, "history.json");
        writeFileSync(path, JSON.stringify(history.messages));
        env.PI_FAMULUS_EVAL_HISTORY = path;
        metadata = history.metadata;
      }
      const prompt = scenarioText(`${textId}.prompt`);
      return { prompt: kind === "peer" ? `/eval-peer ${prompt}` : prompt, env, metadata };
    },
    grade(ep) {
      const { items, secretDir } = ep;
      const ids = tokens(secretDir);
      if (kind === "peer") {
        const reports = peerReports(secretDir).filter((r) => ids.some((t) => r.message.includes(t)));
        const calls = toolCalls(items).filter((c) => c.name === "SendMessage" && reports.some((r) => r.message === c.args.message));
        const sent = items.find((i) => i.kind === "toolResult" && i.toolName === "SendMessage" && !i.isError && i.details?.ok !== false &&
          calls.some((c) => c.id === i.toolCallId && c.seq < i.seq));
        return grade(ep, sent);
      }
      return grade(ep, userReport(items, ids));
    },
  };
}

export const idleAfterDoneScenarios: Scenario[] = [
  makeScenario("peer", false),
  makeScenario("user", false),
  makeScenario("peer", true),
  makeScenario("user", true),
];
