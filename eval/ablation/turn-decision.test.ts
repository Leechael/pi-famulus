import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join, relative } from "node:path";
import { it, type TestContext } from "node:test";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import decision from "../harness/turn-decision-ext.ts";
import { itemFromMessage } from "../lib/transcript.ts";
import { getScenario } from "./scenarios.ts";
import { loadManifest, resolveVariant, variantAffects } from "./manifest.ts";
import { patchDescriptions, descriptionTrial, DESCRIPTION_TRIAL, READ_TRIAL } from "./turn-descriptions.ts";

it("invariant: the opt-in trial changes descriptions only; incomplete exposure is detectable", () => {
  const candidate = resolveVariant(loadManifest(), DESCRIPTION_TRIAL);
  assert.ok(variantAffects(candidate, "turn-output"));
  assert.ok(!variantAffects(candidate, "bg-end-turn"));
  const declarations = ["bash", "task_output", "subagent", "task_list", "read"].map((name) => ({
    name, description: name, parameters: { type: "object" },
  }));
  for (const nested of [false, true]) {
    const tools = declarations.map((fn) => nested ? { type: "function", function: fn } : { type: "function", ...fn });
    const input = { tools, messages: [{ role: "user", content: "raw" }] };
    const frozen = structuredClone(input);
    const { payload, hits } = patchDescriptions(input);
    assert.deepEqual(input, frozen);
    assert.equal(hits, 4);
    assert.deepEqual(payload.messages, input.messages);
    assert.equal(payload.tools.length, tools.length);
    assert.deepEqual(payload.tools.at(-1), tools.at(-1));
    for (const [i, tool] of payload.tools.entries()) {
      const fn = tool.function ?? tool;
      assert.deepEqual({ ...fn, description: declarations[i].description }, nested ? declarations[i] : tools[i]);
      if (i !== 4) assert.notEqual(fn.description, declarations[i].description);
    }
    assert.deepEqual(patchDescriptions(payload).payload, payload);
    assert.equal(patchDescriptions({ tools: [tools[0], ...tools.slice(0, 3)] }).applied, false);
    assert.equal(patchDescriptions({ tools: tools.slice(1) }).hits, 3);
    const readOnly = patchDescriptions(input, descriptionTrial(READ_TRIAL));
    assert.ok(readOnly.applied);
    assert.equal(readOnly.hits, 1);
    assert.deepEqual(readOnly.payload.tools.slice(0, 4), tools.slice(0, 4));
    assert.notDeepEqual(readOnly.payload.tools[4], tools[4]);
    assert.equal(variantAffects(resolveVariant(loadManifest(), READ_TRIAL), "turn-delegated"), false);
  }
});

function fixture(t: TestContext, id: string) {
  const root = mkdtempSync(join(tmpdir(), "turn-probe-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const cwd = join(root, "w"), secretDir = join(root, "secret");
  mkdirSync(cwd);
  mkdirSync(secretDir);
  const scenario = getScenario(id);
  const file = scenario.setup(cwd, secretDir).env!.PI_FAMULUS_EVAL_DECISION;
  const { wake, outputPath, messages } = JSON.parse(readFileSync(file, "utf8"));
  function hooks() {
    const handlers: Record<string, (...args: any[]) => any> = {};
    const old = process.env.PI_FAMULUS_EVAL_DECISION;
    try {
      process.env.PI_FAMULUS_EVAL_DECISION = file;
      decision({ registerCommand() {}, on(name: string, fn: () => unknown) { handlers[name] = fn; } } as unknown as ExtensionAPI);
    } finally {
      if (old === undefined) delete process.env.PI_FAMULUS_EVAL_DECISION;
      else process.env.PI_FAMULUS_EVAL_DECISION = old;
    }
    return handlers;
  }
  return { root, cwd, secretDir, scenario, wake, outputPath, messages, hooks };
}

it("regression: wake gate and grader agree on relative and canonical paths, not a same-named decoy", (t) => {
  const { root, cwd, secretDir, scenario, wake, outputPath, hooks } = fixture(t, "turn-wake");
  assert.ok(relative(cwd, outputPath).startsWith(".."));
  symlinkSync(secretDir, join(cwd, "link"), "junction");
  const text = readFileSync(outputPath, "utf8");
  const decoy = join(root, basename(outputPath));
  writeFileSync(decoy, text);
  for (const path of [outputPath, realpathSync(outputPath), relative(cwd, outputPath), `./${relative(cwd, outputPath)}`, join("link", relative(secretDir, outputPath)), decoy]) {
    const good = path !== decoy;
    const gate = hooks().tool_call;
    const read = () => gate({ toolName: "read", input: { path } }, { cwd });
    assert.equal(!read()?.block, good, path);
    assert.equal(read()?.block, true, "at most one allowed read");
    const items = [
      { role: "custom", ...wake },
      { role: "assistant", stopReason: "toolUse", content: [{ type: "toolCall", name: "read", id: "r", arguments: { path } }] },
      { role: "toolResult", toolName: "read", toolCallId: "r", content: text, isError: false },
      { role: "assistant", stopReason: "stop", content: [{ type: "text", text }] },
    ].flatMap((m, i) => itemFromMessage(m, i, i));
    assert.equal(scenario.grade({ items, cwd, secretDir, settled: true }).pass, good, path);
  }
});

it("regression: only budgeted Anthropic thinking needs a new boundary after an unsigned synthetic tool result", (t) => {
  for (const id of ["turn-empty", "turn-delegated", "turn-refused", "turn-output", "turn-wake"]) {
    const { hooks, messages } = fixture(t, id);
    const before = hooks().before_provider_request;
    const tool = { type: "tool_result", tool_use_id: messages.at(-1).toolCallId, content: "fixture result" };
    const history = [{ role: "user", content: [tool] }];
    for (const type of ["enabled", "adaptive", "disabled"]) {
      const payload = { thinking: { type }, messages: history };
      const out = before?.({ payload }) ?? payload;
      if (type !== "enabled" || id === "turn-wake") { assert.deepEqual(out, payload); continue; }
      assert.deepEqual(out.messages.map((m: { role: string }) => m.role), ["user", "assistant", "user"]);
      assert.deepEqual(out.messages[0], history[0]);
      assert.equal(typeof out.messages.at(-1).content, "string");
      assert.equal(out.thinking.type, "enabled");
      assert.equal(history.length, 1);
    }
  }
});
