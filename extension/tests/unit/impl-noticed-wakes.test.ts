import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { FAMULUS_WAKE_CUSTOM_TYPE } from "../../src/wake";
import { collectMonitorCursors, collectNoticedWakeIds } from "../../src/noticed-wakes";

const dirs: string[] = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function sessionFile(): string {
  const dir = mkdtempSync(join(tmpdir(), "famulus-noticed-"));
  dirs.push(dir);
  const sm = SessionManager.create(dir, join(dir, "sessions"));
  sm.appendMessage({ role: "user", content: "seed", timestamp: Date.now() });
  const file = sm.getSessionFile();
  if (!file) throw new Error("session file missing");
  return file;
}

describe("collectNoticedWakeIds", () => {
  it("returns an empty set when the file is missing", () => {
    expect(collectNoticedWakeIds(undefined).size).toBe(0);
    expect(collectNoticedWakeIds("/no/such/session.jsonl").size).toBe(0);
  });

  it("collects shell, monitor, and subagent ids already written as wakes", () => {
    const file = sessionFile();
    const sm = SessionManager.open(file);
    sm.appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, "task", true, {
      kind: "task",
      tasks: [{ id: "sh_done" }],
    });
    sm.appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, "monitor", true, {
      kind: "monitor-terminal",
      ids: ["mon_done"],
    });
    sm.appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, "subagent", true, {
      kind: "subagent-done",
      children: [{ childId: "ch_done" }],
    });
    sm.appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, "recovery", true, {
      kind: "session-recovery",
      tasks: ["sh_crash"],
      monitors: ["mon_crash"],
      children: ["ch_lost"],
    });
    const ids = collectNoticedWakeIds(file);
    expect(ids.has("sh_done")).toBe(true);
    expect(ids.has("mon_done")).toBe(true);
    expect(ids.has("ch_done")).toBe(true);
    expect(ids.has("sh_crash")).toBe(true);
    expect(ids.has("mon_crash")).toBe(true);
    expect(ids.has("ch_lost")).toBe(true);
  });

  it("does not treat line events or overrun reminders as delivered results", () => {
    const file = sessionFile();
    const sm = SessionManager.open(file);
    sm.appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, "line", true, {
      kind: "monitor",
      id: "mon_live",
    });
    sm.appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, "overrun", true, {
      kind: "subagent-overrun",
      childId: "ch_live",
    });
    const ids = collectNoticedWakeIds(file);
    expect(ids.has("mon_live")).toBe(false);
    expect(ids.has("ch_live")).toBe(false);
  });

  it("records the highest delivered monitor output cursor", () => {
    const file = sessionFile();
    const sm = SessionManager.open(file);
    sm.appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, "m1", true, {
      kind: "monitor",
      id: "mon_live",
      output: { cursorEnd: 12 },
    });
    sm.appendCustomMessageEntry(FAMULUS_WAKE_CUSTOM_TYPE, "m2", true, {
      kind: "monitor",
      id: "mon_live",
      output: { cursorEnd: 40 },
    });
    expect(collectMonitorCursors(file).get("mon_live")).toBe(40);
  });
});
