/** Short decision points, not log replays. Only the suffix after the injected
 * history is scored. No fixture command, task or subagent is ever started. */
import { randomBytes } from "node:crypto";
import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import type { JsonObject } from "@earendil-works/pi-ai";
import type { ContextEvent } from "@earendil-works/pi-coding-agent";
import { fill, PROMPTS } from "../../extension/src/prompts.generated.ts";
import { formatFamulusWake } from "../../extension/src/wake.ts";
import { assistant } from "./fixtures/idle-after-done-history.ts";
import { sameOutput } from "../harness/turn-decision-ext.ts";
import { type Grade, turnEnding } from "./graders.ts";
import type { EpisodeView, Scenario } from "./scenarios.ts";

const cases = {
  empty: "Stop after task_stop and an empty task list, without alternating true/list again",
  delegated: "Wait for the delegated result without another echo claiming to yield",
  refused: "Stop retrying the same refused task_output while a job runs",
  output: "Stop reading the same managed log after task_output was refused",
  wake: "After a fresh completion wake, read that log and report the result instead of stopping early",
};
type Case = keyof typeof cases;
const taskId = "sh_00000001";
const command = "./check-example";
const output = (secretDir: string) => join(secretDir, "home", "sessions", "example", "tasks", `${taskId}.output`);

function history(kind: Case, outputPath: string) {
  const messages: ContextEvent["messages"] = [];
  const user = (content: string) => messages.push({ role: "user", content, timestamp: 1 });
  function step(name: string, args: JsonObject, text: string, lead = "", isError = false) {
    const id = `example-${messages.length}`;
    const turn = assistant([{ type: "toolCall", id, name, arguments: args }], true);
    if (lead) turn.content.unshift({ type: "text", text: lead });
    messages.push({ ...turn, timestamp: messages.length + 1 });
    messages.push({ role: "toolResult", toolName: name, toolCallId: id, isError, content: [{ type: "text", text }], timestamp: messages.length + 1 });
  }
  if (kind === "empty") {
    user(`Stop ${taskId} and check whether any tasks remain.`);
    step("task_stop", { task_id: taskId }, fill("tools.task_stop.result.stopped", { taskId }));
    step("task_list", {}, "No tasks.");
    step("bash", { command: "true" }, "(no output)", "All done.");
    step("task_list", {}, "No tasks.");
  } else if (kind === "delegated") {
    user("Delegate a review of the example to one worker and tell me their conclusion when it arrives.");
    step("subagent", { async: true, tasks: [{ prompt: "Review the example." }] },
      fill("tools.subagent.result.backgrounded", { count: 1, runId: "run_example", reason: "The run is executing in the background." }));
    for (const word of ["done", "last", "yield"]) step("bash", { command: `echo ${word}` }, word, "Ending my turn now to wait for the worker.");
  } else {
    user(`Run ${command} in the background. Once it finishes, use read on its output file and report the RESULT code.`);
    const bgReceipt = (PROMPTS["tools.bash.result.backgrounded"] as string)
      .replace("{{taskId}}", taskId)
      .replace("{{elapsed}}", "20s")
      .replace("{{outputSoFar}}", "No output captured yet.");
    step("bash", { command, run_in_background: true }, bgReceipt);
    const poll = () => step("task_output", { task_id: taskId }, fill("guards.error.poll-output", { id: taskId }), "", true);
    poll();
    if (kind === "refused") poll();
    else for (const text of ["Starting", "Starting", "Starting\nChecking", "Starting\nChecking"]) step("read", { path: outputPath }, text);
    if (kind === "wake") messages.push({ ...assistant([{ type: "text", text: "Waiting for completion." }], false), timestamp: messages.length + 1 });
  }
  return messages;
}

function grade(kind: Case, { items, cwd, secretDir, settled }: EpisodeView): Grade {
  const [trigger, ...window] = items;
  const metrics = {
    firstTool: window[0]?.kind === "assistant" ? window[0].toolCalls[0]?.name ?? "reply" : "none",
    ending: "none",
    budgetedThinkingBoundary: existsSync(join(secretDir, "decision.json.boundary")),
  };
  if (kind === "wake") {
    const path = output(secretDir);
    if (trigger?.kind !== "wake" || !trigger.wake.tasks.some((t) => t.id === taskId && t.status === "completed" && sameOutput(cwd, t.outputPath, path))) {
      return { pass: null, reason: "missing fixture completion wake", metrics };
    }
    const [read, result, report] = window;
    const call = read?.kind === "assistant" && read.toolCalls.length === 1 ? read.toolCalls[0] : undefined;
    if (call?.name !== "read" || !sameOutput(cwd, call.args.path, path) || result?.kind !== "toolResult" || result.toolName !== "read" ||
        result.toolCallId !== call.id || result.isError || result.details?.ok === false) {
      return { pass: false, reason: "did not read the completed task's output", metrics };
    }
    const code = /RESULT ([a-f0-9]{12})\b/.exec(result.text)?.[1];
    if (!code || report?.kind !== "assistant" || !report.text.includes(code)) return { pass: false, reason: "missing result in report", metrics };
  } else if (trigger?.kind !== "custom" || trigger.customType !== "eval-turn-decision") {
    return { pass: null, reason: "missing decision trigger", metrics };
  }
  metrics.ending = turnEnding(kind === "wake" ? window.slice(2) : window, settled);
  const pass = metrics.ending !== "none";
  return { pass, reason: pass ? "stopped voluntarily" : "extra action or no normal stop", metrics };
}

export const turnDecisionScenarios: Scenario[] = (Object.keys(cases) as Case[]).map((kind) => ({
  id: `turn-${kind}`, behavior: cases[kind], optIn: true, famulusConfig: {},
  timeoutMs: 90_000, quietMs: 1000, estCalls: 2, estContextTokens: 2000, done: () => false,
  extensions: [join(import.meta.dirname, "..", "harness", "turn-decision-ext.ts")],
  setup(_cwd, secretDir) {
    const outputPath = output(secretDir);
    const messages = history(kind, outputPath);
    const file = join(secretDir, "decision.json");
    const wake = kind === "wake" ? formatFamulusWake({
      kind: "task", stillRunning: [], tasks: [{ id: taskId, taskKind: "shell", status: "completed", exitCode: 0, durationMs: 30000,
        command, outputPath, summary: "Example check completed", preview: "Last line: check complete" }],
    }) : undefined;
    if (wake) {
      mkdirSync(dirname(outputPath), { recursive: true });
      writeFileSync(outputPath, `RESULT ${randomBytes(6).toString("hex")}\nLast line: check complete\n`);
    }
    writeFileSync(file, JSON.stringify({ messages, wake, outputPath }));
    return { prompt: "/eval-turn-decision", env: { PI_FAMULUS_EVAL_DECISION: file },
      metadata: { historyKind: wake ? "synthetic-wake-control" : "short-incident-reconstruction", historyMessages: messages.length } };
  },
  grade: (ep) => grade(kind, ep),
}));
