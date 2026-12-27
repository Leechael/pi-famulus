/**
 * Deterministic E2E faux-model tests for the finalized Prompt Architecture & Codemode design
 * (receipt-only `c7` + D1–D11 hardening: `task_start`, `work_mode=focus`, `codemode=on|only`,
 * `timeout <= foregroundBudgetMs`, and non-waking `pi -p` print mode).
 *
 * Every contract test runs unconditionally and fails hard if a feature is missing or regresses.
 */
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { after, describe, it } from "node:test";
import { EXTENSION_DIR, FAUX_EXT, piCommand } from "../lib/paths.ts";
import { createSandbox, type Sandbox } from "../lib/sandbox.ts";
import { followedByAssistant, toolResults, wakes } from "../lib/transcript.ts";
import { hasOutputPathInText } from "../ablation/graders.ts";
import { type FauxEpisode, readTrace, runFaux, SCRIPTS } from "./run-faux.ts";

const episodes: FauxEpisode[] = [];
const sandboxes: Sandbox[] = [];
after(() => {
  for (const e of episodes) e.sandbox.cleanup();
  for (const s of sandboxes) s.cleanup();
});

describe("plan contracts e2e (Track 2)", { concurrency: false }, () => {
  it("task_start hands off immediately with pathless C1 receipt and delivers <output-file> in C4 wake", async () => {
    const ep = await runFaux({
      script: "plan-task-start.ts",
      famulusConfig: { foregroundBudgetMs: 20_000 },
      until: (items) => wakes(items).length >= 1 && followedByAssistant(items, wakes(items)[0].seq),
      untilTimeoutMs: 30_000,
      quietMs: 1500,
    });
    episodes.push(ep);
    const startRes = toolResults(ep.items).find((r) => r.toolName === "task_start");
    assert.ok(startRes && !startRes.isError, "task_start must return an accepted result");
    assert.equal(hasOutputPathInText(startRes.text), false, `C1 receipt must omit .output path: ${startRes.text}`);
    const ws = wakes(ep.items);
    assert.equal(ws.length, 1, "expected exactly one completion wake");
    assert.ok(ws[0].wake.tasks[0]?.outputPath, "C4 wake must include <output-file>");
  });

  it("work_mode=focus disables bash 20s auto-backgrounding while keeping task_start", async () => {
    const ep = await runFaux({
      script: "plan-focus-mode.ts",
      famulusConfig: { foregroundBudgetMs: 500 },
      env: { PI_FAMULUS_WORK_MODE: "focus" },
      untilTimeoutMs: 20_000,
      quietMs: 1500,
    });
    episodes.push(ep);
    const bashRes = toolResults(ep.items).find((r) => r.toolName === "bash");
    assert.ok(bashRes && !bashRes.isError, "focus-mode bash must finish inline");
    assert.notEqual(bashRes.details?.backgrounded, true, "focus mode must NOT auto-background bash");
    assert.match(bashRes.text, /focus-inline-ok/);
    assert.equal(wakes(ep.items).filter((w) => w.wake.kind === "task").length, 0, "no shell wake for inline focus bash");
  });

  it("codemode=on structured tools.bash waits past foregroundBudgetMs, resolves non-zero exit_code, and blocks monitor/task_start", async () => {
    const ep = await runFaux({
      script: "plan-codemode-on.ts",
      famulusConfig: { foregroundBudgetMs: 400 },
      env: { PI_FAMULUS_CODEMODE: "on" },
      untilTimeoutMs: 30_000,
      quietMs: 1500,
    });
    episodes.push(ep);
    const cmRes = toolResults(ep.items).find((r) => r.toolName === "codemode");
    assert.ok(cmRes && !cmRes.isError, `codemode call failed: ${cmRes?.text}`);
    assert.match(cmRes.text, /EXIT_WAS=7/);
    assert.match(cmRes.text, /BLOCKED_MONITOR=true/);
    assert.match(cmRes.text, /BLOCKED_TASK_START=true/);
    assert.equal(wakes(ep.items).filter((w) => w.wake.kind === "task").length, 0, "tools.bash must not emit task wake");
  });

  it("codemode=only hides direct bash/task_start/monitor and executes tools.bash cleanly", async () => {
    const ep = await runFaux({
      script: "plan-codemode-only.ts",
      famulusConfig: { foregroundBudgetMs: 400 },
      env: { PI_FAMULUS_CODEMODE: "only" },
      untilTimeoutMs: 30_000,
      quietMs: 1500,
    });
    episodes.push(ep);
    const cmRes = toolResults(ep.items).find((r) => r.toolName === "codemode");
    assert.ok(cmRes && !cmRes.isError, `codemode=only call failed: ${cmRes?.text}`);
    assert.match(cmRes.text, /ONLY_OK=true/);
    assert.equal(wakes(ep.items).filter((w) => w.wake.kind === "task").length, 0);
  });

  it("codemode script timeout reaps in-flight child process groups", async () => {
    const ep = await runFaux({
      script: "plan-codemode-abort-reap.ts",
      famulusConfig: { foregroundBudgetMs: 400 },
      env: { PI_FAMULUS_CODEMODE: "on" },
      untilTimeoutMs: 20_000,
      quietMs: 1500,
    });
    episodes.push(ep);
    const pidFile = join(ep.sandbox.cwd, ".reap-pid");
    assert.ok(existsSync(pidFile), "expected in-flight child to write .reap-pid before script timeout");
    const pid = Number(readFileSync(pidFile, "utf8").trim());
    assert.ok(Number.isInteger(pid) && pid > 1, `invalid pid: ${pid}`);
    assert.throws(() => process.kill(pid, 0), { code: "ESRCH" }, `in-flight child pid ${pid} survived script timeout`);
    assert.equal(wakes(ep.items).filter((w) => w.wake.kind === "task").length, 0, "reaped script shell must not emit task wake");
  });

  it("D1: bash with timeout <= foregroundBudgetMs terminates inline instead of auto-backgrounding", async () => {
    const ep = await runFaux({
      script: "plan-timeout-budget.ts",
      famulusConfig: { foregroundBudgetMs: 1_000 },
      untilTimeoutMs: 20_000,
      quietMs: 1500,
    });
    episodes.push(ep);
    const bashRes = toolResults(ep.items).find((r) => r.toolName === "bash");
    assert.ok(bashRes, "expected a bash toolResult");
    assert.equal(bashRes.isError, true, `expected timeout error, got: ${bashRes.text}`);
    assert.match(bashRes.text, /timed out|stopped after/i, `expected timeout message, got: ${bashRes.text}`);
    assert.doesNotMatch(bashRes.text, /continues in the background/i, `must not emit auto-bg receipt: ${bashRes.text}`);
    assert.equal(wakes(ep.items).length, 0, "timed-out foreground bash must not emit any wake");
  });

  it("D2: pi -p print mode hides task_start/monitor and keeps bash foreground past foregroundBudgetMs", () => {
    const sb = createSandbox({ famulusConfig: { foregroundBudgetMs: 500 } });
    sandboxes.push(sb);
    const [bin, args] = piCommand([
      "-p",
      "--no-session",
      "-ne",
      "-ns",
      "-np",
      "-nc",
      "--offline",
      "--model",
      "faux/faux-1",
      "-e",
      EXTENSION_DIR,
      "-e",
      FAUX_EXT,
      "go",
    ]);
    const r = spawnSync(bin, args, {
      cwd: sb.cwd,
      encoding: "utf8",
      timeout: 60_000,
      env: {
        ...process.env,
        ...sb.env,
        PI_FAMULUS_FAUX_SCRIPT: join(SCRIPTS, "plan-print-mode.ts"),
        PI_FAMULUS_FAUX_TRACE: sb.tracePath,
      },
    });
    assert.equal(r.status, 0, `pi -p exited ${r.status}: ${r.stderr}\n${r.stdout}`);
    const calls = readTrace(sb.tracePath);
    assert.ok(calls.length >= 2, `expected at least 2 model calls in print mode, got ${calls.length}`);
    const activeTools = calls[0].activeTools ?? [];
    assert.ok(!activeTools.includes("task_start"), `task_start must not be active in pi -p: ${JSON.stringify(activeTools)}`);
    assert.ok(!activeTools.includes("monitor"), `monitor must not be active in pi -p: ${JSON.stringify(activeTools)}`);
    const serializedToolResult = JSON.stringify(calls[1].messages);
    assert.match(serializedToolResult, /PRINT_FG_OK/, `bash must complete synchronously in foreground: ${serializedToolResult.slice(-500)}`);
    assert.doesNotMatch(serializedToolResult, /continues in the background/i, "pi -p must not auto-background bash");
    assert.match(r.stdout, /PRINT_DONE/, `expected final print output: ${r.stdout}`);
  });
});
