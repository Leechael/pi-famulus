/**
 * A supervisor can ask the extension to leave background work running when
 * this pi process exits, so a later process can rebind the same session.
 */
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { hostedFakeState, resetHostedFakes, startHostedExtension, until } from "./hosted-fakes";
import { readSessionHealth, WARN_CODE } from "../../src/operator-warn";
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

  it("records SHUTDOWN_SESSION when shutdown_session throws", async () => {
    hostedFakeState().shutdownError = new Error("daemon gone");
    const ext = await startHostedExtension({ sessionId: "sess-shutdown-warn", cwd: home });
    await ext.pi.emit("session_shutdown", { reason: "quit" }, ext.ctx);
    const health = readSessionHealth(home, "sess-shutdown-warn");
    expect(health).toMatchObject({
      reconcile_code: WARN_CODE.SHUTDOWN_SESSION,
      reconcile_error: "daemon gone",
    });
    const events = readFileSync(join(home, "sessions", "sess-shutdown-warn", "events.jsonl"), "utf8")
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line) as { type?: string; code?: string });
    expect(events.some((row) => row.type === "warn" && row.code === "SHUTDOWN_SESSION")).toBe(true);
  });

  it("records RECONCILE_TASKS when manager list throws", async () => {
    const ext = await startHostedExtension({ sessionId: "sess-reconcile-warn", cwd: home });
    try {
      hostedFakeState().listError = new Error("list exploded");
      ext.manager.fireReconnect();
      await until(() => readSessionHealth(home, "sess-reconcile-warn")?.reconcile_code === WARN_CODE.RECONCILE_TASKS, "RECONCILE_TASKS health");
      expect(readSessionHealth(home, "sess-reconcile-warn")).toMatchObject({
        reconcile_code: WARN_CODE.RECONCILE_TASKS,
        reconcile_error: "list exploded",
      });
      expect(ext.manager.listCalls.at(-1)?.options).toMatchObject({
        excludeChildBash: true,
      });
      expect(typeof ext.manager.listCalls.at(-1)?.options?.endedSinceMs).toBe("number");
    } finally {
      hostedFakeState().listError = null;
      await ext.shutdown().catch(() => {});
    }
  });

  it("suppresses RECONCILE_TASKS when a rebound connection rejects list", async () => {
    const ext = await startHostedExtension({ sessionId: "sess-reconcile-rebound", cwd: home });
    try {
      ext.manager.reboundState = true;
      hostedFakeState().listError = new Error("E_INTERNAL: connection gone");
      ext.manager.fireReconnect();
      await new Promise((resolve) => setTimeout(resolve, 50));
      expect(readSessionHealth(home, "sess-reconcile-rebound")).toBeUndefined();
    } finally {
      hostedFakeState().listError = null;
      await ext.shutdown().catch(() => {});
    }
  });
});
