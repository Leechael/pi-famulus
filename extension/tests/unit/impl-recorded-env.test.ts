/**
 * A recorded spawn call carries the child's whole environment. Every way a
 * failing assertion or a log renders that call must leave the values out.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { inspect } from "node:util";
import { format, plugins } from "@vitest/pretty-format";
import { diff } from "@vitest/utils/diff";
import { processError } from "@vitest/utils/error";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ManagerClient } from "../../src/manager-client";
import { createHostedSessionFn } from "../../src/subagent/hosted-session";
import { FakeHostedManager, resetHostedFakes } from "./hosted-fakes";

const SENTINEL = "sentinel-value-not-a-secret";

const home = mkdtempSync(join(tmpdir(), "pf-recorded-env-"));

afterEach(() => {
  vi.unstubAllEnvs();
  resetHostedFakes();
  rmSync(home, { recursive: true, force: true });
});

/** The text a failed assertion on `value` puts in front of the reader. */
function failureText(value: unknown): string {
  try {
    expect(value).toEqual({ not: "this" });
  } catch (error) {
    const processed = processError(error);
    return inspect(processed, { depth: Infinity, showHidden: true });
  }
  throw new Error("the assertion was meant to fail");
}

describe("a recorded spawn call", () => {
  it("shows no environment value however it is rendered, and still answers get()", async () => {
    vi.stubEnv("PI_FAMULUS_PI", JSON.stringify(["pi"]));
    vi.stubEnv("LEAK_SENTINEL", SENTINEL);
    const manager = new FakeHostedManager();
    const spy = vi.spyOn(manager, "agentSpawn");
    const createSession = createHostedSessionFn({
      getModelRegistry: () => null,
      getParentModel: () => undefined,
      getParentThinkingLevel: () => "off",
      getCwd: () => home,
      getClient: () => manager as unknown as ManagerClient,
      getHome: () => home,
      extensionEntry: "/fixture/extension.ts",
    });
    const session = await createSession({
      childId: "ch_env",
      runId: "run_env",
      name: "worker",
      prompt: "unused",
      timeoutMs: 10_000,
      depth: 1,
      agent: { name: "worker", description: "", systemPrompt: "", source: "user" },
    });
    session.dispose();

    const call = manager.spawns[0]!;
    expect(call.env.get("LEAK_SENTINEL") === SENTINEL).toBe(true);
    const renderings: Record<string, () => string> = {
      prettyFormat: () => format(manager.spawns, { plugins: [plugins.AsymmetricMatcher] }),
      diff: () => diff(manager.spawns, [], { expand: true }) ?? "",
      failure: () => failureText(manager.spawns),
      spyFailure: () => failureText(spy.mock.calls),
      json: () => JSON.stringify([manager.spawns, spy.mock.calls]),
      inspect: () => inspect([manager.spawns, spy.mock.calls], { depth: Infinity, showHidden: true }),
    };
    for (const [how, render] of Object.entries(renderings)) {
      const text = render();
      expect(text.includes("ch_env"), `${how} renders the call`).toBe(true);
      // A boolean, so that a failure here does not print the text either.
      expect(text.includes(SENTINEL), `${how} shows an environment value`).toBe(false);
    }
  });
});
