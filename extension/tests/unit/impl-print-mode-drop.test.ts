/**
 * Print mode stops background work and still exits 0. stderr must say so.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { printModeDropWarning } from "../../src/work-index";
import { resetHostedFakes, settleAsync, startHostedExtension } from "./hosted-fakes";
// Load the extension at collection time, outside the first test's timeout (see startHostedExtension).
import "../../src/index";

// A one-shot child runs in this process; this one never finishes.
vi.mock("../../src/subagent/pi-runtime", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/subagent/pi-runtime")>();
  const { SessionFactory } = await import("./subagent-fakes");
  const factory = new SessionFactory();
  factory.autoComplete = null;
  return { ...actual, createPiSessionFn: () => factory.fn };
});

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-print-drop-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

describe("print mode drop warning", () => {
  it("names the work that print mode is about to stop", () => {
    expect(printModeDropWarning([])).toBeNull();
    expect(printModeDropWarning(["ch_1", "sh_2"])).toBe(
      "pi-famulus: print mode is ending; stopping 2 background item(s) (ch_1, sh_2). The process still exits 0.\n",
    );
  });

  it.each(["print", "json"])("writes the warning when %s mode ends with a child still running", async (mode) => {
    const ext = await startHostedExtension({ sessionId: `sess-${mode}`, cwd: home, mode });
    // The call blocks on the child; shutting down is what ends it here.
    const running = ext.run({ tasks: [{ prompt: "work", name: "worker" }] });
    await settleAsync();
    const writes: string[] = [];
    const orig = process.stderr.write.bind(process.stderr);
    process.stderr.write = ((chunk: unknown, ...rest: unknown[]) => {
      writes.push(String(chunk));
      return (orig as (chunk: unknown, ...rest: unknown[]) => boolean)(chunk, ...rest);
    }) as typeof process.stderr.write;
    try {
      await ext.shutdown();
    } finally {
      process.stderr.write = orig;
    }
    await running;
    expect(writes.join("")).toContain("print mode is ending");
    expect(writes.join("")).toMatch(/ch_/);
  });
});
