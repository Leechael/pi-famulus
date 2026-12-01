import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import {
  emitWarn,
  readSessionHealth,
  WARN_CODE,
  writeSessionHealth,
} from "../../src/operator-warn";

const dirs: string[] = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

describe("operator warn records", () => {
  it("emits a stable coded warn event and stderr line", () => {
    const events: Array<{ type: string; fields?: Record<string, unknown> }> = [];
    const lines: string[] = [];
    const record = emitWarn(
      {
        logEvent: (type, fields) => events.push({ type, fields }),
        warn: (line) => lines.push(line),
        now: () => 42,
      },
      WARN_CODE.SHUTDOWN_SESSION,
      new Error("socket closed"),
      { session_id: "sess-a" },
    );
    expect(record).toEqual({ code: "SHUTDOWN_SESSION", message: "socket closed", at: 42 });
    expect(events).toEqual([
      { type: "warn", fields: { code: "SHUTDOWN_SESSION", message: "socket closed", session_id: "sess-a" } },
    ]);
    expect(lines).toEqual(["pi-famulus: SHUTDOWN_SESSION: socket closed"]);
  });

  it("persists a queryable session-health row and overwrites the last error", () => {
    const home = mkdtempSync(join(tmpdir(), "pi-famulus-warn-"));
    dirs.push(home);
    writeSessionHealth(home, "sess-a", {
      reconcile_code: WARN_CODE.RECONCILE_TASKS,
      reconcile_error: "list failed",
      reconcile_at: 10,
    });
    expect(readSessionHealth(home, "sess-a")).toEqual({
      v: 1,
      reconcile_code: "RECONCILE_TASKS",
      reconcile_error: "list failed",
      reconcile_at: 10,
    });
    writeSessionHealth(home, "sess-a", {
      reconcile_code: WARN_CODE.SHUTDOWN_SESSION,
      reconcile_error: "shutdown failed",
      reconcile_at: 11,
    });
    expect(readSessionHealth(home, "sess-a")).toMatchObject({
      reconcile_code: "SHUTDOWN_SESSION",
      reconcile_error: "shutdown failed",
    });
    expect(existsSync(join(home, "sessions", "missing", "session-health.json"))).toBe(false);
    expect(readSessionHealth(home, "missing")).toBeUndefined();
  });
});
