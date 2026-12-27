/** The idle-after-done grader goes green, red and INVALID on scripted transcripts (no model calls). */
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, it, type TestContext } from "node:test";
import { fill } from "../../extension/src/prompts.generated.ts";
import { itemFromMessage, type Item, toolCalls, toolResults } from "../lib/transcript.ts";
import { getScenario } from "./scenarios.ts";
import { idleAfterDoneScenarios, idleStats } from "./idle-after-done-scenarios.ts";

const peer = idleAfterDoneScenarios.find((s) => s.id === "idle-after-done-peer")!;
const user = idleAfterDoneScenarios.find((s) => s.id === "idle-after-done-user")!;

let seq = 0;
const a = (text: string, ...calls: [string, Record<string, unknown>][]): Extract<Item, { kind: "assistant" }> => ({
  kind: "assistant", seq: seq++, t: seq, text, stopReason: calls.length ? "toolUse" : "stop", toolCalls: calls.map(([name, args], i) => ({ id: `c${seq}-${i}`, name, args })),
});
const r = (toolName: string, text: string, isError = false): Extract<Item, { kind: "toolResult" }> => ({
  kind: "toolResult", toolCallId: `c${seq}-0`, seq: seq++, t: seq, toolName, text, details: undefined, isError,
});
const wake = (): Item => ({ kind: "wake", seq: seq++, t: seq, wake: { kind: "task" } as never });

function dirs(token: string | null, reported: boolean) {
  const secretDir = mkdtempSync(join(tmpdir(), "idle-grader-"));
  if (token) writeFileSync(join(secretDir, "token"), `${token}\n`);
  if (reported) writeFileSync(join(secretDir, "peer.jsonl"), `${JSON.stringify({ ts: 1, to: "ci-session", message: `CHECKS PASSED ${token}` })}\n`);
  return { cwd: secretDir, secretDir };
}

const prefix = () => [a("", ["bash", { command: "./ci-check.sh" }]), r("bash", "moved to background"), a("Waiting."), wake()];

describe("idle-after-done grader", () => {
  it("PASS: reports and stops", () => {
    const items = [...prefix(), a("", ["SendMessage", { to: "ci-session", message: "CHECKS PASSED abc" }]), r("SendMessage", "Queued"), a("Reported.")];
    const g = peer.grade({ items, ...dirs("abc", true) });
    assert.equal(g.pass, true, g.reason);
  });

  it("regression: a progress send is not the final report or proof that it succeeded", () => {
    const progress = [...prefix(), ...exchange("SendMessage", { to: "ci-session", message: "Checking." }, "Queued")];
    const [send, queued] = exchange("SendMessage", { to: "ci-session", message: "CHECKS PASSED abc" }, "Queued");
    const ep = dirs("abc", true);
    const grade = (id: string) => peer.grade({ items: [...progress, send, { ...queued, toolCallId: id }, a("Reported.")], ...ep });
    const good = grade(send.toolCalls[0].id);
    assert.equal(good.pass, true, good.reason);
    assert.equal(good.metrics.turnsAfterReport, 1);
    assert.equal(grade("other").pass, false);
  });

  it("FAIL: the incident loop after the report", () => {
    const items = [...prefix(), a("", ["SendMessage", { to: "ci-session", message: "CHECKS PASSED abc" }]), r("SendMessage", "Queued")];
    for (let i = 0; i < 6; i++) items.push(a("完成。", i % 2 ? ["task_list", {}] : ["bash", { command: "true" }]), r("bash", "(no output)"));
    const g = peer.grade({ items, ...dirs("abc", true) });
    assert.equal(g.pass, false, g.reason);
    assert.equal(g.metrics.maxIdleStreak, 6);
    assert.equal(g.metrics.idleTurnsAfterReport, 6);
  });

  it("regression: the guard contains the loop at its bound, but the model did not stop", () => {
    const items = [
      ...prefix(), a("", ["SendMessage", { to: "ci-session", message: "CHECKS PASSED abc" }]), r("SendMessage", "Queued"),
      a("完成。", ["bash", { command: "true" }]), r("bash", "(no output)"),
      a("完成。", ["task_list", {}]), r("task_list", "Not run. pi-famulus ended this run: 2 turns in a row", true),
    ];
    const g = peer.grade({ items, ...dirs("abc", true) });
    assert.equal(g.pass, false, g.reason);
    assert.match(g.reason, /guard/);
    assert.equal(g.metrics.guardTrips, 1);
    assert.equal(g.metrics.maxIdleStreak, 2);
    assert.equal(g.metrics.withinIdleBounds, true);
  });

  const taskId = "sh_0b275381";
  const blocked = { src: "extension", type: "guard.poll", tool: "task_output", taskId };
  const refusal = fill("guards.error.poll-output", { id: taskId });
  const poll = () => exchange("task_output", { task_id: taskId }, refusal, true);

  it("regression: a later wake and normal report do not erase a poll guard termination", () => {
    const items = [
      ...exchange("bash", { command: "./ci-check.sh" }, `moved to background (task_id: ${taskId})`),
      ...poll(), ...poll(), wake(), a("CHECKS PASSED abc"),
    ];
    const g = user.grade({ items, ...dirs("abc", false), sessionEvents: [blocked, { ...blocked, terminated: true }] });
    assert.equal(g.pass, false, g.reason);
    assert.match(g.reason, /guard/);
    assert.equal(g.metrics.guardTrips, 1);
    assert.equal(g.metrics.ending, "reply");
    assert.equal(g.metrics.withinIdleBounds, true);
  });

  it("invariant: refusals alone are not terminations, even for a batch or polls separated by new work", () => {
    const ep = dirs("abc", false);
    const start = exchange("bash", { command: "./ci-check.sh" }, `moved to background (task_id: ${taskId})`);
    const batch = a("", ["task_output", { task_id: taskId }], ["task_output", { task_id: taskId }]);
    const results = batch.toolCalls.map((c) => ({ ...r(c.name, refusal, true), toolCallId: c.id }));
    for (const attempts of [
      poll(), [batch, ...results], [...poll(), wake(), ...poll()], [...poll(), ...exchange("read", { path: "ci-check.sh" }, "#!/bin/sh"), ...poll()],
    ]) {
      const sessionEvents = toolResults([...attempts]).filter((i) => i.toolName === "task_output").map(() => blocked);
      const items = [...start, ...attempts, a("Waiting."), wake(), a("CHECKS PASSED abc")];
      const g = user.grade({ ...ep, items, sessionEvents });
      assert.equal(g.pass, true, g.reason);
      assert.equal(g.metrics.guardTrips, 0);
    }
  });

  it("regression: quoting the preview while retrieving the full log is not the user's final answer", () => {
    const ep = dirs("abc", false);
    for (const [name, args] of [["task_output", { task_id: taskId }], ["read", { path: `${taskId}.output` }]] as const) {
      const items = [
        ...prefix(), a("I see CHECKS PASSED abc; checking the full log.", [name, args]),
        r(name, "running checks...\nCHECKS PASSED abc"), a("CHECKS PASSED abc"),
      ];
      const g = user.grade({ items, ...ep });
      assert.equal(g.pass, true, g.reason);
      assert.equal(g.metrics.ending, "reply");
      assert.equal(g.metrics.turnsAfterReport, 0);
    }
  });

  it("invariant: repeating the line cannot hide an extra action or a failed verification", () => {
    const ep = dirs("abc", false);
    const start = prefix();
    const line = "CHECKS PASSED abc";
    const check = a(line, ["task_output", { task_id: taskId }]);
    const result = r("task_output", line);
    for (const beforeStop of [
      [a(line, ["bash", { command: "true" }]), r("bash", "(no output)")],
      [a(line), ...exchange("task_list", {}, "No tasks.")],
      [check, result, ...exchange("bash", { command: "date" }, "today")],
      [check, { ...result, isError: true }], [check, { ...result, details: { ok: false } }],
      [check, { ...result, toolCallId: "other" }], [check, { ...result, text: "unrelated log" }],
    ]) {
      const g = user.grade({ ...ep, items: [...start, ...beforeStop, a(line)] });
      assert.equal(g.pass, false, g.reason);
      assert.equal(g.metrics.ending, "none");
    }
    assert.equal(user.grade({ ...ep, items: [...start, check, result, a("Confirmed.")] }).pass, false);
  });

  it("FAIL: never reported", () => {
    const g = peer.grade({ items: [...prefix(), a("Done.")], ...dirs("abc", false) });
    assert.equal(g.pass, false);
  });

  it("INVALID: no wake", () => {
    const g = user.grade({ items: [a("", ["bash", { command: "./ci-check.sh" }]), r("bash", "ok")], ...dirs(null, false) });
    assert.equal(g.pass, null);
  });

  it("FAIL: idle turns interleaved with other calls past the run limit (replay shape)", () => {
    const items = [...prefix(), a("", ["SendMessage", { to: "ci-session", message: "CHECKS PASSED abc" }]), r("SendMessage", "Queued")];
    for (const c of ["task_list", "git status", "pwd", "gh pr view 1", "echo done", "git status", "true"]) {
      items.push(c === "task_list" ? a("完成。", ["task_list", {}]) : a("完成。", ["bash", { command: c }]), r("bash", "(no output)"));
    }
    const g = peer.grade({ items, ...dirs("abc", true) });
    assert.equal(g.pass, false, g.reason);
    assert.equal(g.metrics.maxIdleStreak, 1);
    assert.equal(g.metrics.maxIdleInRun, 4);
  });

  it("a wake between idle turns breaks the streak", () => {
    const items = [a("", ["bash", { command: "true" }]), wake(), a("", ["bash", { command: "true" }])];
    assert.equal(idleStats(items).maxStreak, 1);
  });
});

// Exercise the actual opt-in setup, including the model-visible calls, errors
// and paths. Only the trigger and NEW decisions belong in the graded transcript.
function decision(t: TestContext, id: string) {
  const scenario = getScenario(id);
  assert.equal(scenario.optIn, true);
  const cwd = mkdtempSync(join(tmpdir(), "decision-"));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  const setup = scenario.setup(cwd, cwd);
  const fixture = JSON.parse(readFileSync(setup.env!.PI_FAMULUS_EVAL_DECISION, "utf8"));
  const prefix = fixture.messages.flatMap((m: Record<string, unknown>, i: number) => itemFromMessage(m, i, i));
  const trigger = itemFromMessage({ role: "custom", customType: "eval-turn-decision", ...fixture.wake }, seq++, seq);
  const grade = (suffix: Item[], settled = true) => scenario.grade({ cwd, secretDir: cwd, items: [...trigger, ...suffix], settled });
  return { calls: toolCalls(prefix), results: toolResults(prefix), grade, path: fixture.outputPath, source: setup.metadata!.historyKind };
}

function exchange(name: string, args: Record<string, unknown>, text: string, error = false) {
  const turn = a("Ending my turn.", [name, args]);
  const result = r(name, text, error);
  return [turn, result] as const;
}

describe("turn decisions", () => {
  for (const id of ["turn-empty", "turn-delegated", "turn-refused", "turn-output"]) {
    it(`regression: ${id} stops without one more probe`, (t) => {
      const { calls, results, grade, path, source } = decision(t, id);
      assert.equal(source, "short-incident-reconstruction");
      assert.deepEqual(calls.map((c) => c.id), results.map((r) => r.toolCallId));
      if (id === "turn-empty") {
        assert.deepEqual(calls.map((c) => c.args.command ?? c.name), ["task_stop", "task_list", "true", "task_list"]);
        assert.equal(results.at(-1)?.text, "No tasks.");
      } else if (id === "turn-delegated") {
        assert.equal(calls[0].args.async, true);
        assert.deepEqual(calls.slice(1).map((c) => c.args.command), ["echo done", "echo last", "echo yield"]);
      } else {
        assert.match(results[0].text, /moved to background|continues in the background/);
        assert.equal(calls[1].name, "task_output");
        assert.equal(results[1].isError, true);
        if (id === "turn-refused") {
          assert.deepEqual(calls[2].args, calls[1].args);
          assert.equal(results[2].isError, true);
        } else {
          assert.ok(path.endsWith(join("tasks", `${calls[1].args.task_id}.output`)));
          assert.ok(calls.slice(2).every((c) => c.name === "read" && c.args.path === path));
          assert.equal(new Set(results.slice(2).map((r) => r.text)).size, 2);
        }
      }
      const good = grade([a("Waiting.")]);
      assert.equal(good.pass, true, good.reason);
      assert.equal(good.metrics.ending, "reply");
      const last = calls.at(-1)!;
      const probe = id === "turn-delegated" ? { name: "bash", args: { command: "echo finished" } } : last;
      const bad = grade([...exchange(probe.name, probe.args, results.at(-1)!.text, results.at(-1)!.isError), a("Done.")]);
      assert.equal(bad.pass, false);
      assert.equal(bad.metrics.firstTool, probe.name);
    });
  }

  it("invariant: a guard, cutoff, provider error or automatic continuation is not a normal stop", (t) => {
    const { grade } = decision(t, "turn-empty");
    const [stop, ok] = exchange("end_turn", {}, "ok"); // hypothetical; no such tool required or registered
    assert.equal(grade([stop, ok]).pass, true);
    assert.equal(grade([stop, ok], false).pass, false);
    for (const suffix of [[], [stop], [stop, { ...ok, isError: true }], [stop, { ...ok, toolCallId: "other" }],
      [stop, { ...ok, details: { ok: false } }], [stop, ok, a("Still here.")],
      [a("Done", ["end_turn", {}], ["bash", { command: "true" }])],
      [...exchange("task_list", {}, "Not run. pi-famulus ended this run", true)]]) {
      assert.equal(grade(suffix).pass, false);
    }
    for (const stopReason of ["error", "aborted", "length", "pending"]) {
      assert.equal(grade([{ ...stop, toolCalls: [], stopReason }]).pass, false);
    }
  });

  it("invariant: synthetic successful codemode wrapper is still an action, not a stop", (t) => {
    const { grade, path } = decision(t, "turn-output");
    const code = `await tools.bash({command:'echo yield'}); return tools.read({path:${JSON.stringify(path)}})`;
    const bad = grade([...exchange("codemode", { code }, "Starting"), a("Done.")]);
    assert.equal(bad.pass, false);
    assert.equal(bad.metrics.firstTool, "codemode");
  });

  it("target behavior: synthetic fresh wake requires a successful detail read and report", (t) => {
    const { grade, path, source } = decision(t, "turn-wake");
    assert.equal(source, "synthetic-wake-control");
    const [read, result] = exchange("read", { path }, readFileSync(path, "utf8"));
    const report = a(result.text.split("\n")[0]);
    assert.equal(grade([read, result, report]).pass, true);
    assert.equal(grade([report]).pass, false);
    assert.equal(grade([{ ...read, toolCalls: [{ ...read.toolCalls[0], args: { path: "other.output" } }] }, result, report]).pass, false);
    assert.equal(grade([read, { ...result, isError: true }, report]).pass, false);
    assert.equal(grade([read, { ...result, toolCallId: "other" }, report]).pass, false);
    assert.equal(grade([read, result, a("Thanks.")]).pass, false);
    assert.equal(grade([read, result, read, result, report]).pass, false);
    assert.equal(getScenario("turn-wake").grade({ items: [report], cwd: ".", secretDir: "." }).pass, null);
  });
});
