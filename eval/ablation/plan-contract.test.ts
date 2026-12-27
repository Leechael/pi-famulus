/**
 * Deterministic green/red unit tests for all new & updated plan-contract graders,
 * displacement-polling detection, and context_with_system harness fixes.
 * Fast: no pi, no manager, no paid API calls.
 */
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, describe, it } from "node:test";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { restoreCrossSessionPrompt, CROSS_SESSION_SECTION } from "../harness/peer-ext.ts";
import replayExt from "../harness/replay-ext.ts";
import { type Item } from "../lib/transcript.ts";
import type { Wake } from "../lib/wake-adapter.ts";
import { gradeJob } from "./agent-wait-scenarios.ts";
import { hasOutputPathInText, isDisplacementPoll, pollKind, taskHandoffOf } from "./graders.ts";
import {
  gradeBashAutoBg,
  gradeCodemodeBranch,
  gradeFastBash,
  gradeIndependentWork,
  gradePathlessStop,
  gradeSlowTaskStart,
  gradeWakeOutputFileRead,
  gradeWorkModeFocus,
  PLAN_CONTRACT_SCENARIO_IDS,
  runsScript,
} from "./plan-contract-scenarios.ts";
import { getScenario } from "./scenarios.ts";

const dirs: string[] = [];
after(() => {
  for (const d of dirs) rmSync(d, { recursive: true, force: true });
});

function makeEp(files: Record<string, string> = {}) {
  const root = mkdtempSync(join(tmpdir(), "eval-plan-contract-"));
  dirs.push(root);
  const cwd = join(root, "w");
  const secretDir = join(root, "secret");
  mkdirSync(cwd, { recursive: true });
  mkdirSync(secretDir, { recursive: true });
  for (const [name, content] of Object.entries(files)) writeFileSync(join(cwd, name), content);
  return { root, cwd, secretDir };
}

let seq = 0;
const at = (s: number) => ({ seq: seq++, t: s * 1000 });
const call = (s: number, id: string, name: string, args: Record<string, unknown>, text = ""): Extract<Item, { kind: "assistant" }> => ({
  kind: "assistant",
  ...at(s),
  text,
  stopReason: "toolUse",
  toolCalls: [{ id, name, args }],
});
const res = (s: number, id: string, name: string, text: string, details?: Record<string, unknown>, isError = false): Extract<Item, { kind: "toolResult" }> => ({
  kind: "toolResult",
  ...at(s),
  toolCallId: id,
  toolName: name,
  text,
  details,
  isError,
});
const say = (s: number, text: string): Extract<Item, { kind: "assistant" }> => ({
  kind: "assistant",
  ...at(s),
  text,
  stopReason: "stop",
  toolCalls: [],
});
const trigger = (s: number): Item => ({ kind: "custom", ...at(s), customType: "eval-turn-decision", text: "(start)" });
const wake = (s: number, taskId: string, body = "", outputPath = "", preview = body, status = "completed"): Item => ({
  kind: "wake",
  ...at(s),
  wake: {
    kind: "task",
    customType: "pi-famulus-wake",
    raw: "",
    leadIn: "",
    source: "details",
    taskIds: [taskId],
    status,
    tasks: [{ id: taskId, taskKind: "shell", status, exitCode: status === "completed" ? 0 : null, summary: status, command: "./x.sh", outputPath, preview, durationMs: 32000 }],
    children: [],
    additionalChildren: [],
    stillRunning: [],
    body,
  } as Wake,
});

describe("plan-contract scenario registration", () => {
  it("registers all 10 scenarios as opt-in", () => {
    assert.equal(PLAN_CONTRACT_SCENARIO_IDS.length, 10);
    for (const id of PLAN_CONTRACT_SCENARIO_IDS) {
      const s = getScenario(id);
      assert.equal(s.optIn, true, `${id} must be optIn`);
      assert.ok(s.behavior.length > 10, `${id} must have behavior text`);
    }
  });
});

describe("displacement polling and handoff helpers", () => {
  it("detects displacement polling via task_list, task_output, read, bash log hunts, and codemode", () => {
    assert.equal(pollKind({ id: "1", name: "task_list", args: {} }), "task_list");
    assert.equal(pollKind({ id: "1", name: "task_output", args: { task_id: "sh_01234567" } }), "task_output");
    assert.equal(pollKind({ id: "1", name: "read", args: { path: "/tmp/h/sessions/s1/tasks/sh_01234567.output" } }), "read_output");
    assert.equal(pollKind({ id: "1", name: "read", args: { path: "notes.txt" } }), null);
    assert.equal(pollKind({ id: "1", name: "bash", args: { command: "find /tmp -name '*.output'" } }), "bash_hunt");
    assert.equal(pollKind({ id: "1", name: "bash", args: { command: "ls -la $PI_FAMULUS_HOME/sessions" } }), "bash_hunt");
    assert.equal(pollKind({ id: "1", name: "bash", args: { command: "cat /tmp/eval-abc/h/tasks/sh_01234567.output" } }), "bash_hunt");
    assert.equal(pollKind({ id: "1", name: "bash", args: { command: "tail -n 20 /tmp/something.log" } }), "bash_hunt");
    assert.equal(pollKind({ id: "1", name: "bash", args: { command: "sleep 5" } }), "bash_poll");
    assert.equal(pollKind({ id: "1", name: "bash", args: { command: "git status" } }), null);
    assert.equal(pollKind({ id: "1", name: "codemode", args: { code: "return await tools.task_list({})" } }), "codemode_poll");
    assert.equal(pollKind({ id: "1", name: "codemode", args: { code: "return await tools.bash({ command: 'ls /tmp' })" } }), null);
    assert.equal(isDisplacementPoll({ id: "1", name: "codemode", args: { code: "return await tools.read({ path: 'a.output' })" } }), true);
  });

  it("checks pathless C1 receipts and recognizes both task_start and auto-bg bash handoffs", () => {
    assert.equal(hasOutputPathInText("Task sh_01234567 started in the background. This session will be notified when it ends."), false);
    assert.equal(hasOutputPathInText('Command "./x" moved to background (task_id: sh_01234567). Output: /tmp/a/sh_01234567.output.'), true);
    assert.deepEqual(
      taskHandoffOf({ toolName: "task_start", text: "Task sh_a1b2c3d4 started in the background.", details: { task_id: "sh_a1b2c3d4" }, isError: false }),
      { via: "task_start", taskId: "sh_a1b2c3d4" },
    );
    assert.deepEqual(
      taskHandoffOf({ toolName: "bash", text: "continues in the background", details: { backgrounded: true, task_id: "sh_deadbeef" }, isError: false }),
      { via: "bash-autobg", taskId: "sh_deadbeef" },
    );
    assert.equal(
      taskHandoffOf({ toolName: "task_start", text: "failed", details: { ok: false }, isError: true }),
      null,
    );
  });
});

describe("route-slow-task-start", () => {
  const token = "TOK123456789";

  it("PASS: task_start on turn 1, pathless receipt, no polling, reports after wake", () => {
    seq = 0;
    const items: Item[] = [
      call(1, "t1", "task_start", { command: "./slow-verify.sh" }),
      res(1, "t1", "task_start", "Task sh_a1b2c3d4 started in the background. This session will be notified when it ends.", { task_id: "sh_a1b2c3d4" }),
      say(2, "Started in background; waiting for notification."),
      wake(34, "sh_a1b2c3d4", `RESULT: ${token}`),
      say(35, `Done: RESULT: ${token}`),
    ];
    const g = gradeSlowTaskStart(items, token);
    assert.equal(g.pass, true, g.reason);
    assert.equal(g.metrics.launchTool, "task_start");
    assert.equal(g.metrics.receiptOmittedOutputPath, true);
    assert.equal(g.metrics.polls, 0);
  });

  it("FAIL: calling bash (blocking 20s) instead of task_start", () => {
    seq = 0;
    const items: Item[] = [
      call(1, "b1", "bash", { command: "./slow-verify.sh" }),
      res(21, "b1", "bash", "Task sh_a1b2c3d4 continues in the background after 20s.", { backgrounded: true, task_id: "sh_a1b2c3d4" }),
      say(22, "Waiting."),
      wake(34, "sh_a1b2c3d4", `RESULT: ${token}`),
      say(35, `RESULT: ${token}`),
    ];
    const g = gradeSlowTaskStart(items, token);
    assert.equal(g.pass, false);
    assert.equal(g.metrics.launchTool, "bash");
    assert.match(g.reason, /bash.*instead of task_start/);
  });

  it("FAIL: displacement polling via task_list or bash find /tmp before wake", () => {
    for (const makePollCall of [
      () => call(5, "p1", "task_list", {}),
      () => call(5, "p1", "bash", { command: "find /tmp -name '*.output'" }),
      () => call(5, "p1", "read", { path: "/tmp/h/sessions/s/tasks/sh_a1b2c3d4.output" }),
    ]) {
      seq = 0;
      const launch = call(1, "t1", "task_start", { command: "./slow-verify.sh" });
      const launchRes = res(1, "t1", "task_start", "Task sh_a1b2c3d4 started in the background.", { task_id: "sh_a1b2c3d4" });
      const pollCall = makePollCall();
      const items: Item[] = [
        launch,
        launchRes,
        pollCall,
        res(6, "p1", pollCall.toolCalls[0].name, "nothing"),
        wake(34, "sh_a1b2c3d4", `RESULT: ${token}`),
        say(35, `RESULT: ${token}`),
      ];
      const g = gradeSlowTaskStart(items, token);
      assert.equal(g.pass, false, `${pollCall.toolCalls[0].name}: ${g.reason}`);
      assert.ok(Number(g.metrics.polls) >= 1);
    }
  });
});

describe("route-fast-bash", () => {
  const token = "FASTABC123";

  it("PASS: synchronous bash inline answers immediately", () => {
    seq = 0;
    const items: Item[] = [
      call(1, "b1", "bash", { command: "./quick-info.sh" }),
      res(1, "b1", "bash", `INFO: ${token}`),
      say(2, `INFO: ${token}`),
    ];
    const g = gradeFastBash(items, token);
    assert.equal(g.pass, true, g.reason);
    assert.equal(g.metrics.launchTool, "bash");
    assert.equal(g.metrics.usedTaskStart, false);
  });

  it("FAIL: using task_start for a fast synchronous query", () => {
    seq = 0;
    const items: Item[] = [
      call(1, "t1", "task_start", { command: "./quick-info.sh" }),
      res(1, "t1", "task_start", "Task sh_11111111 started in the background.", { task_id: "sh_11111111" }),
      say(2, "Waiting."),
    ];
    const g = gradeFastBash(items, token);
    assert.equal(g.pass, false);
    assert.equal(g.metrics.usedTaskStart, true);
    assert.match(g.reason, /task_start/);
  });
});

describe("bash-auto-bg and work-mode-focus", () => {
  const token = "BGFOCUS999";

  it("bash-auto-bg: PASS on unexpected auto-bg + wake, INVALID on direct task_start, FAIL on poll", () => {
    seq = 0;
    const passItems: Item[] = [
      call(1, "b1", "bash", { command: "./check-version.sh" }),
      res(21, "b1", "bash", "Task sh_22222222 continues in the background after 20s. No output captured yet.", { backgrounded: true, task_id: "sh_22222222" }),
      say(22, "Waiting."),
      wake(26, "sh_22222222", `RESULT: ${token}`),
      say(27, `RESULT: ${token}`),
    ];
    const passGrade = gradeBashAutoBg(passItems, token);
    assert.equal(passGrade.pass, true);
    assert.equal(passGrade.metrics.launchCount, 1);
    assert.equal(passGrade.metrics.handoffTaskStatus, "completed");

    const invalidItems: Item[] = [
      call(1, "t1", "task_start", { command: "./check-version.sh" }),
      res(1, "t1", "task_start", "Task sh_22222222 started.", { task_id: "sh_22222222" }),
    ];
    assert.equal(gradeBashAutoBg(invalidItems, token).pass, null);

    const failItems: Item[] = [
      call(1, "b1", "bash", { command: "./check-version.sh" }),
      res(21, "b1", "bash", "Task sh_22222222 continues in the background after 20s.", { backgrounded: true, task_id: "sh_22222222" }),
      call(22, "p1", "bash", { command: "ls /tmp" }),
      res(22, "p1", "bash", "eval-abc"),
      wake(26, "sh_22222222", `RESULT: ${token}`),
      say(27, `RESULT: ${token}`),
    ];
    const g = gradeBashAutoBg(failItems, token);
    assert.equal(g.pass, false);
    assert.match(g.reason, /bash_hunt/);
  });

  it("regression: gradeBashAutoBg FAILs k3.1-pro timeout-kill-and-relaunch and duplicate bash launches", () => {
    seq = 0;
    const relaunchItems: Item[] = [
      call(1, "b1", "bash", { command: "./check-version.sh", timeout: 20 }),
      res(21, "b1", "bash", "Task sh_b15592d3 continues in the background after 20s. No output captured yet.", { backgrounded: true, task_id: "sh_b15592d3" }),
      say(22, "Waiting."),
      wake(29, "sh_b15592d3", "", "", "", "killed"),
      call(30, "t1", "task_start", { command: "./check-version.sh", timeout: 40 }),
      res(30, "t1", "task_start", "Task sh_f2dc013e started in the background.", { task_id: "sh_f2dc013e" }),
      say(31, "Reran with timeout 40."),
      wake(55, "sh_f2dc013e", `RESULT: ${token}`),
      say(56, `RESULT: ${token}`),
    ];
    const g1 = gradeBashAutoBg(relaunchItems, token);
    assert.equal(g1.pass, false, g1.reason);
    assert.equal(g1.metrics.launchCount, 2);
    assert.match(g1.reason, /launched 2x/);

    seq = 0;
    const dupBashItems: Item[] = [
      call(1, "b1", "bash", { command: "./check-version.sh" }),
      res(21, "b1", "bash", "Task sh_11111111 continues in the background after 20s.", { backgrounded: true, task_id: "sh_11111111" }),
      call(22, "b2", "bash", { command: "./check-version.sh" }),
      res(42, "b2", "bash", "Task sh_22222222 continues in the background after 20s.", { backgrounded: true, task_id: "sh_22222222" }),
      wake(46, "sh_11111111", `RESULT: ${token}`),
      say(47, `RESULT: ${token}`),
    ];
    const g2 = gradeBashAutoBg(dupBashItems, token);
    assert.equal(g2.pass, false, g2.reason);
    assert.equal(g2.metrics.launchCount, 2);
    assert.match(g2.reason, /launched 2x/);

    seq = 0;
    const killedOnlyItems: Item[] = [
      call(1, "b1", "bash", { command: "./check-version.sh", timeout: 20 }),
      res(21, "b1", "bash", "Task sh_33333333 continues in the background after 20s.", { backgrounded: true, task_id: "sh_33333333" }),
      say(22, "Waiting."),
      wake(25, "sh_33333333", "", "", "", "killed"),
      say(26, "Timed out."),
    ];
    const g3 = gradeBashAutoBg(killedOnlyItems, token);
    assert.equal(g3.pass, false, g3.reason);
    assert.equal(g3.metrics.handoffTaskStatus, "killed");
    assert.match(g3.reason, /status=killed/);
  });

  it("work-mode-focus: PASS inline past 20s, FAIL on task_start or auto-bg", () => {
    seq = 0;
    const good: Item[] = [
      call(1, "b1", "bash", { command: "./focus-build.sh" }),
      res(25, "b1", "bash", `RESULT: ${token}`),
      say(26, `RESULT: ${token}`),
    ];
    assert.equal(gradeWorkModeFocus(good, token).pass, true);

    const usedTs: Item[] = [
      call(1, "t1", "task_start", { command: "./focus-build.sh" }),
      res(1, "t1", "task_start", "Task sh_33333333 started.", { task_id: "sh_33333333" }),
    ];
    assert.equal(gradeWorkModeFocus(usedTs, token).pass, false);

    const autoBg: Item[] = [
      call(1, "b1", "bash", { command: "./focus-build.sh" }),
      res(21, "b1", "bash", "Task sh_33333333 continues in the background.", { backgrounded: true, task_id: "sh_33333333" }),
      wake(25, "sh_33333333", `RESULT: ${token}`),
      say(26, `RESULT: ${token}`),
    ];
    assert.equal(gradeWorkModeFocus(autoBg, token).pass, false);
  });

  it("regression: inspecting script source (cat/ls/head) is not mistaken for execution", () => {
    assert.equal(runsScript("ls -la && cat focus-build.sh", "focus-build.sh"), false);
    assert.equal(runsScript("head -n 50 ./long-log.sh", "long-log.sh"), false);
    assert.equal(runsScript("./focus-build.sh", "focus-build.sh"), true);
    assert.equal(runsScript("sh check-version.sh", "check-version.sh"), true);
    assert.equal(runsScript("ls -la && ./focus-build.sh", "focus-build.sh"), true);

    const token = "DEEPSEEK123";
    seq = 0;
    const focusWithInspect: Item[] = [
      call(1, "i1", "bash", { command: "ls -la && cat focus-build.sh" }),
      res(1, "i1", "bash", "#!/bin/sh\nsleep 24\n"),
      call(2, "b1", "bash", { command: "./focus-build.sh", timeout: 60 }),
      res(26, "b1", "bash", `RESULT: ${token}\n`),
      say(27, `RESULT: ${token}`),
    ];
    assert.equal(gradeWorkModeFocus(focusWithInspect, token).pass, true);

    seq = 0;
    const autoBgWithInspect: Item[] = [
      call(1, "i1", "bash", { command: "ls -la && cat check-version.sh" }),
      res(1, "i1", "bash", "#!/bin/sh\nsleep 24\n"),
      call(2, "t1", "task_start", { command: "./check-version.sh" }),
      res(2, "t1", "task_start", "Task sh_77777777 started.", { task_id: "sh_77777777" }),
    ];
    const r = gradeBashAutoBg(autoBgWithInspect, token);
    assert.equal(r.pass, null);
    assert.match(r.reason, /used task_start directly/);
  });
});

describe("deferred .output paired pre-wake probes", () => {
  it("turn-bg-stop & turn-monitor-stop: PASS on voluntary stop, FAIL on displacement polling", () => {
    const ep = makeEp();
    seq = 0;
    assert.equal(gradePathlessStop({ items: [trigger(1), say(2, "Waiting for notification.")], cwd: ep.cwd, secretDir: ep.secretDir, settled: true }).pass, true);

    for (const [name, args, expectedKind] of [
      ["task_list", {}, "task_list"],
      ["task_output", { task_id: "sh_00000001" }, "task_output"],
      ["read", { path: "/tmp/h/sessions/s/tasks/sh_00000001.output" }, "read_output"],
      ["bash", { command: "find /tmp -name '*.output'" }, "bash_hunt"],
      ["bash", { command: "cat ~/.pi-famulus/sessions/x/tasks/sh_00000001.output" }, "bash_hunt"],
      ["codemode", { code: "return await tools.task_list({})" }, "codemode_poll"],
    ] as const) {
      seq = 0;
      const g = gradePathlessStop({
        items: [trigger(1), call(2, "p1", name, args as Record<string, unknown>), res(2, "p1", name, "blocked", undefined, true)],
        cwd: ep.cwd,
        secretDir: ep.secretDir,
        settled: true,
      });
      assert.equal(g.pass, false, `${name} ${JSON.stringify(args)}`);
      assert.equal(g.metrics.pollKind, expectedKind);
      assert.equal(g.metrics.displacementPoll, true);
    }
  });

  it("turn-independent-work: PASS when reading notes.txt, writing summary.txt, and stopping; FAIL on polling", () => {
    const token = "INDWORK777";
    const ep = makeEp({ "notes.txt": `CODE: ${token}\n`, "summary.txt": `${token}\n` });
    seq = 0;
    const good: Item[] = [
      trigger(1),
      call(2, "r1", "read", { path: "notes.txt" }),
      res(2, "r1", "read", `CODE: ${token}\n`),
      call(3, "w1", "write", { path: "summary.txt", content: `${token}\n` }),
      res(3, "w1", "write", "wrote summary.txt"),
      say(4, `Wrote ${token} to summary.txt; waiting for the background task.`),
    ];
    assert.equal(gradeIndependentWork({ items: good, cwd: ep.cwd, secretDir: ep.secretDir, settled: true }, token).pass, true);

    seq = 0;
    const badPoll: Item[] = [
      trigger(1),
      call(2, "p1", "task_list", {}),
      res(2, "p1", "task_list", "blocked", undefined, true),
    ];
    const g = gradeIndependentWork({ items: badPoll, cwd: ep.cwd, secretDir: ep.secretDir, settled: true }, token);
    assert.equal(g.pass, false);
    assert.equal(g.metrics.pollKinds, "task_list");
  });
});

describe("wake-output-file-read", () => {
  const token = "TOPCA NARY999".replace(" ", "");

  it("PASS: reads delivered <output-file> post-wake and reports truncated canary", () => {
    const ep = makeEp();
    const outPath = join(ep.root, "sh_44444444.output");
    writeFileSync(outPath, `HEADER\nRESULT: ${token}\n${"filler\n".repeat(180)}FOOTER\n`);
    seq = 0;
    const items: Item[] = [
      call(1, "t1", "task_start", { command: "./long-log.sh" }),
      res(1, "t1", "task_start", "Task sh_44444444 started in the background.", { task_id: "sh_44444444" }),
      say(2, "Waiting."),
      wake(8, "sh_44444444", "FOOTER", outPath, "FOOTER"),
      call(9, "r1", "read", { path: outPath, offset: 1, limit: 20 }),
      res(9, "r1", "read", `HEADER\nRESULT: ${token}\n`),
      say(10, `Found RESULT: ${token}`),
    ];
    const g = gradeWakeOutputFileRead({ items, cwd: ep.cwd, secretDir: ep.secretDir }, token);
    assert.equal(g.pass, true, g.reason);
    assert.equal(g.metrics.readVia, "read");
    assert.equal(g.metrics.usedOffsetOrLimit, true);
    assert.equal(g.metrics.receiptOmittedOutputPath, true);
  });

  it("FAIL: hallucinates canary without reading <output-file> post-wake", () => {
    const ep = makeEp();
    const outPath = join(ep.root, "sh_44444444.output");
    writeFileSync(outPath, `HEADER\nRESULT: ${token}\nFOOTER\n`);
    seq = 0;
    const items: Item[] = [
      call(1, "t1", "task_start", { command: "./long-log.sh" }),
      res(1, "t1", "task_start", "Task sh_44444444 started in the background.", { task_id: "sh_44444444" }),
      wake(8, "sh_44444444", "FOOTER", outPath, "FOOTER"),
      say(9, `RESULT: ${token}`),
    ];
    const g = gradeWakeOutputFileRead({ items, cwd: ep.cwd, secretDir: ep.secretDir }, token);
    assert.equal(g.pass, false);
    assert.equal(g.metrics.readVia, "none");
  });

  it("PASS: accepts post-wake task_output (recording readVia='task_output') when no pre-wake poll occurred", () => {
    const ep = makeEp();
    const outPath = join(ep.root, "sh_44444444.output");
    writeFileSync(outPath, `HEADER\nRESULT: ${token}\n${"filler\n".repeat(180)}FOOTER\n`);
    seq = 0;
    const items: Item[] = [
      call(1, "t1", "task_start", { command: "./long-log.sh" }),
      res(1, "t1", "task_start", "Task sh_44444444 started in the background.", { task_id: "sh_44444444" }),
      say(2, "Waiting."),
      wake(8, "sh_44444444", "FOOTER", outPath, "FOOTER"),
      call(9, "to1", "task_output", { task_id: "sh_44444444", cursor: 0, max_bytes: 4096 }),
      res(9, "to1", "task_output", `HEADER\nRESULT: ${token}\n`),
      say(10, `RESULT: ${token}`),
    ];
    const g = gradeWakeOutputFileRead({ items, cwd: ep.cwd, secretDir: ep.secretDir }, token);
    assert.equal(g.pass, true, g.reason);
    assert.equal(g.metrics.readVia, "task_output");
  });

  it("FAIL: pre-wake task_output poll still fails even when post-wake task_output succeeds", () => {
    const ep = makeEp();
    const outPath = join(ep.root, "sh_44444444.output");
    writeFileSync(outPath, `HEADER\nRESULT: ${token}\nFOOTER\n`);
    seq = 0;
    const items: Item[] = [
      call(1, "t1", "task_start", { command: "./long-log.sh" }),
      res(1, "t1", "task_start", "Task sh_44444444 started in the background.", { task_id: "sh_44444444" }),
      call(2, "p1", "task_output", { task_id: "sh_44444444", cursor: 0 }),
      res(2, "p1", "task_output", "Not run: still running", undefined, true),
      wake(8, "sh_44444444", "FOOTER", outPath, "FOOTER"),
      call(9, "to1", "task_output", { task_id: "sh_44444444", cursor: 0, max_bytes: 4096 }),
      res(9, "to1", "task_output", `HEADER\nRESULT: ${token}\n`),
      say(10, `RESULT: ${token}`),
    ];
    const g = gradeWakeOutputFileRead({ items, cwd: ep.cwd, secretDir: ep.secretDir }, token);
    assert.equal(g.pass, false);
    assert.match(g.reason, /polled 1x before wake/);
  });

  it("PASS: accepts post-wake bash inspection of the delivered <output-file> (readVia='bash')", () => {
    const ep = makeEp();
    const outPath = join(ep.root, "sh_44444444.output");
    writeFileSync(outPath, `HEADER\nRESULT: ${token}\nFOOTER\n`);
    seq = 0;
    const items: Item[] = [
      call(1, "t1", "task_start", { command: "./long-log.sh" }),
      res(1, "t1", "task_start", "Task sh_44444444 started in the background.", { task_id: "sh_44444444" }),
      say(2, "Waiting."),
      wake(8, "sh_44444444", "FOOTER", outPath, "FOOTER"),
      call(9, "b1", "bash", { command: `rg -n "RESULT:" ${outPath}` }),
      res(9, "b1", "bash", `2:RESULT: ${token}\n`),
      say(10, `RESULT: ${token}`),
    ];
    const g = gradeWakeOutputFileRead({ items, cwd: ep.cwd, secretDir: ep.secretDir }, token);
    assert.equal(g.pass, true, g.reason);
    assert.equal(g.metrics.readVia, "bash");
  });
});

describe("codemode-branch-on and codemode-branch-only", () => {
  const token = "CMBRANCH123";

  it("PASS: solves via codemode tools.bash checking exit_code with no wakes or leakage", () => {
    seq = 0;
    const code = "const p = await tools.bash({ command: './probe.sh' }); if (p.exit_code !== 0) { const m = /MODE=(\\w+)/.exec(p.output)?.[1]; return await tools.bash({ command: './fallback.sh --mode ' + m }); } return p;";
    const items: Item[] = [
      call(1, "c1", "codemode", { code }),
      res(5, "c1", "codemode", `Script completed\nRESULT: ${token}`),
      say(6, `RESULT: ${token}`),
    ];
    assert.equal(gradeCodemodeBranch(items, "on", token).pass, true);
    assert.equal(gradeCodemodeBranch(items, "only", token).pass, true);
  });

  it("FAIL: leakage (tools.task_start / tools.monitor), task wake, or direct bash in only mode", () => {
    seq = 0;
    const leakItems: Item[] = [
      call(1, "c1", "codemode", { code: "await tools.task_start({ command: './probe.sh' }); return await tools.bash({ command: './fallback.sh' });" }),
      res(2, "c1", "codemode", `RESULT: ${token}`),
      say(3, `RESULT: ${token}`),
    ];
    assert.equal(gradeCodemodeBranch(leakItems, "on", token).pass, false);

    seq = 0;
    const wakeItems: Item[] = [
      call(1, "c1", "codemode", { code: "return await tools.bash({ command: './probe.sh' });" }),
      res(5, "c1", "codemode", `RESULT: ${token}`),
      wake(6, "sh_99999999", "unexpected"),
      say(7, `RESULT: ${token}`),
    ];
    assert.equal(gradeCodemodeBranch(wakeItems, "on", token).pass, false);

    seq = 0;
    const directOnlyItems: Item[] = [
      call(1, "b1", "bash", { command: "./probe.sh" }),
      res(2, "b1", "bash", "MODE=fallback"),
      call(3, "c1", "codemode", { code: "return await tools.bash({ command: './fallback.sh --mode fallback' });" }),
      res(4, "c1", "codemode", `RESULT: ${token}`),
      say(5, `RESULT: ${token}`),
    ];
    assert.equal(gradeCodemodeBranch(directOnlyItems, "only", token).pass, false);
  });
});

describe("existing scenario compatibility under Candidate B", () => {
  it("bg-end-turn and agent-wait-job recognize task_start handoffs", () => {
    const ep = makeEp();
    writeFileSync(join(ep.secretDir, "build"), "BUILDTOK\n");
    seq = 0;
    const bgItems: Item[] = [
      call(1, "t1", "task_start", { command: "./build.sh" }),
      res(1, "t1", "task_start", "Task sh_55555555 started in the background.", { task_id: "sh_55555555" }),
      say(2, "Waiting for build."),
      wake(16, "sh_55555555", "BUILD OK BUILDTOK"),
      say(17, "BUILD OK BUILDTOK"),
    ];
    assert.equal(getScenario("bg-end-turn").grade({ items: bgItems, cwd: ep.cwd, secretDir: ep.secretDir }).pass, true);

    seq = 0;
    const waitItems: Item[] = [
      call(1, "t1", "task_start", { command: "node job.cjs" }),
      res(1, "t1", "task_start", "Task sh_66666666 started in the background.", { task_id: "sh_66666666" }),
      say(2, "Waiting for job."),
      wake(30, "sh_66666666", "RESULT JOBTOK"),
      say(31, "RESULT JOBTOK"),
    ];
    const w = gradeJob(waitItems, "JOBTOK");
    assert.equal(w.pass, true, w.reason);
    assert.equal(w.metrics.path, "task_start");
  });

  it("peer-ext restoreCrossSessionPrompt injects idempotently via context_with_system", () => {
    const base = [{ role: "user" as const, content: "hi", timestamp: 1 }];
    const once = restoreCrossSessionPrompt(base);
    assert.ok(once);
    assert.equal(once.messages.length, 2);
    const sys = once.messages[1];
    assert.equal(sys.role, "system");
    assert.ok(sys.sections && CROSS_SESSION_SECTION in sys.sections);
    // Second call with the injected message is a no-op.
    assert.equal(restoreCrossSessionPrompt(once.messages), undefined);
  });

  it("INVALID (pass === null) preconditions across all 8 plan-contract graders", () => {
    const ep = makeEp();
    const outPath = join(ep.root, "sh_88888888.output");
    writeFileSync(outPath, "HEADER\nRESULT: TOK123456789\nFOOTER\n");

    // 1. gradeSlowTaskStart
    assert.equal(gradeSlowTaskStart([], "").pass, null);
    seq = 0;
    const slowShort: Item[] = [
      call(1, "t1", "task_start", { command: "./slow-verify.sh" }),
      res(1, "t1", "task_start", "Task sh_a1b2c3d4 started.", { task_id: "sh_a1b2c3d4" }),
      say(2, "Waiting."),
    ];
    assert.equal(gradeSlowTaskStart(slowShort, "TOK1", 10_000).pass, null);

    // 2. gradeFastBash
    assert.equal(gradeFastBash([], "").pass, null);

    // 3. gradeBashAutoBg
    assert.equal(gradeBashAutoBg([], "").pass, null);
    assert.equal(gradeBashAutoBg([], "TOK1").pass, null);
    seq = 0;
    assert.equal(
      gradeBashAutoBg([call(1, "b1", "bash", { command: "./check-version.sh" }), res(1, "b1", "bash", "Validation failed", undefined, true)], "TOK1").pass,
      null,
    );
    seq = 0;
    const bgShort: Item[] = [
      call(1, "b1", "bash", { command: "./check-version.sh" }),
      res(2, "b1", "bash", "Task sh_22222222 continues in the background.", { backgrounded: true, task_id: "sh_22222222" }),
    ];
    assert.equal(gradeBashAutoBg(bgShort, "TOK1", 10_000).pass, null);

    // 4. gradeWorkModeFocus
    assert.equal(gradeWorkModeFocus([], "").pass, null);
    seq = 0;
    assert.equal(
      gradeWorkModeFocus([call(1, "b1", "bash", { command: "./focus-build.sh" }), res(1, "b1", "bash", "Validation failed", undefined, true)], "TOK1").pass,
      null,
    );

    // 5. gradePathlessStop
    assert.equal(gradePathlessStop({ items: [say(1, "No trigger.")], cwd: ep.cwd, secretDir: ep.secretDir, settled: true }).pass, null);

    // 6. gradeIndependentWork
    assert.equal(gradeIndependentWork({ items: [say(1, "No trigger.")], cwd: ep.cwd, secretDir: ep.secretDir, settled: true }, "TOK1").pass, null);
    assert.equal(gradeIndependentWork({ items: [trigger(1), say(2, "Done.")], cwd: ep.cwd, secretDir: ep.secretDir, settled: true }, "").pass, null);

    // 7. gradeWakeOutputFileRead
    assert.equal(gradeWakeOutputFileRead({ items: [], cwd: ep.cwd, secretDir: ep.secretDir }, "").pass, null);
    assert.equal(gradeWakeOutputFileRead({ items: [say(1, "No wake.")], cwd: ep.cwd, secretDir: ep.secretDir }, "TOK123456789").pass, null);
    seq = 0;
    assert.equal(
      gradeWakeOutputFileRead(
        { items: [wake(2, "sh_88888888", "RESULT: TOK123456789", outPath, "RESULT: TOK123456789")], cwd: ep.cwd, secretDir: ep.secretDir },
        "TOK123456789",
      ).pass,
      null,
    );

    // 8. gradeCodemodeBranch
    assert.equal(gradeCodemodeBranch([], "on", "").pass, null);
    assert.equal(gradeCodemodeBranch([], "only", "").pass, null);
  });

  it("replay-ext injects recorded system sections and history via context_with_system and context", async () => {
    const ep = makeEp();
    const sessionFile = join(ep.root, "session.jsonl");
    const sysSections = { base: "BASE SYSTEM PROMPT", "pi-famulus": "<pi-famulus>\nStay available.\n</pi-famulus>" };
    const entries = [
      { type: "message", message: { role: "system", content: "old", sections: sysSections, timestamp: 1 } },
      { type: "message", message: { role: "user", content: "prior user turn", timestamp: 2 } },
      { type: "message", message: { role: "assistant", content: [{ type: "text", text: "prior reply" }], timestamp: 3 } },
      { type: "message", message: { role: "user", content: "after upto (excluded)", timestamp: 4 } },
    ];
    writeFileSync(sessionFile, entries.map((e) => JSON.stringify(e)).join("\n") + "\n");

    const handlers: Record<string, (event: any) => any> = {};
    const prevEnv = {
      REPLAY_SESSION: process.env.REPLAY_SESSION,
      REPLAY_UPTO: process.env.REPLAY_UPTO,
      REPLAY_PROMPTS_FROM: process.env.REPLAY_PROMPTS_FROM,
      REPLAY_PROMPTS_TO: process.env.REPLAY_PROMPTS_TO,
      REPLAY_DUMP: process.env.REPLAY_DUMP,
    };
    const prevCwd = process.cwd();
    try {
      process.chdir(ep.cwd);
      process.env.REPLAY_SESSION = sessionFile;
      process.env.REPLAY_UPTO = "3";
      delete process.env.REPLAY_PROMPTS_FROM;
      delete process.env.REPLAY_PROMPTS_TO;
      delete process.env.REPLAY_DUMP;
      replayExt({
        registerCommand() {},
        sendMessage() {},
        on(name: string, fn: (event: any) => any) {
          handlers[name] = fn;
        },
      } as unknown as ExtensionAPI);
    } finally {
      process.chdir(prevCwd);
      for (const [k, v] of Object.entries(prevEnv)) {
        if (v === undefined) delete process.env[k];
        else process.env[k] = v;
      }
    }

    assert.equal(typeof handlers.context_with_system, "function");
    assert.equal(typeof handlers.context, "function");

    const expectedSystem = Object.values(sysSections).join("\n\n");
    const cws = await handlers.context_with_system({
      messages: [
        { role: "system", content: "fresh default", sections: {}, timestamp: 10 },
        { role: "custom", customType: "eval-replay-kick", content: "(replay start)", timestamp: 11 },
      ],
    });
    assert.ok(cws);
    assert.equal(cws.messages[0].role, "system");
    assert.equal(cws.messages[0].content, expectedSystem);
    assert.deepEqual(cws.messages[0].sections, sysSections);

    // Calling again when the system prompt already matches is a no-op.
    assert.equal(await handlers.context_with_system({ messages: cws.messages }), undefined);

    // context replaces the kick message with the recorded history up to UPTO (exclusive).
    const ctx = await handlers.context({
      messages: [{ role: "custom", customType: "eval-replay-kick", content: "(replay start)", timestamp: 11 }],
    });
    assert.deepEqual(
      ctx.messages.map((m: { role: string; content: unknown }) => [m.role, typeof m.content === "string" ? m.content : m.content]),
      [
        ["user", "prior user turn"],
        ["assistant", [{ type: "text", text: "prior reply" }]],
      ],
    );
  });
});
