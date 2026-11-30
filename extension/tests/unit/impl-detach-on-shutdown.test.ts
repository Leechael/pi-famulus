/**
 * A supervisor can ask the extension to leave background work running when
 * this pi process exits, so a later process can rebind the same session.
 */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { hostedFakeState, resetHostedFakes, startHostedExtension } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-detach-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => {
  delete process.env.PI_FAMULUS_DETACH_ON_SHUTDOWN;
  resetHostedFakes();
});

describe("detach on shutdown", () => {
  it("closes the manager socket without aborting children or stopping the session", async () => {
    process.env.PI_FAMULUS_DETACH_ON_SHUTDOWN = "1";
    const ext = await startHostedExtension({ sessionId: "sess-detach", cwd: home });
    try {
      const childId = await ext.spawnChild();
      const abortsBefore = ext.manager.inputs.filter((input) => input.op === "abort").length;
      await ext.pi.emit("session_shutdown", { reason: "quit" }, ext.ctx);
      expect(ext.manager.shutdownCalls).toBe(0);
      expect(ext.manager.closeCalls).toBe(1);
      expect(ext.manager.inputs.filter((input) => input.op === "abort").length).toBe(abortsBefore);
      expect(hostedFakeState().lookups.size).toBe(0);
      expect(childId).toMatch(/^ch_/);
    } finally {
      await ext.shutdown().catch(() => {});
    }
  });

  it("still tears the session down when detach is off", async () => {
    const ext = await startHostedExtension({ sessionId: "sess-teardown", cwd: home });
    try {
      await ext.spawnChild();
      await ext.pi.emit("session_shutdown", { reason: "quit" }, ext.ctx);
      expect(ext.manager.shutdownCalls).toBe(1);
    } finally {
      await ext.shutdown().catch(() => {});
    }
  });
});
