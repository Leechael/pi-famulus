/**
 * Trimming this session's finished agent records (scale design §7.7): what
 * goes, and each condition that keeps a record that would otherwise go.
 */
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { agentRecordPath, writeAgentChildRecord, type AgentChildRecord } from "../../src/subagent/agent-records";
import { trimAgentRecords, type TrimDeps } from "../../src/subagent/record-trim";
import { transcriptPath } from "../../src/subagent/transcript";

const HOUR = 3_600_000;
const NOW = 1_000 * HOUR;
const SESSION = "sess-trim";
let home: string;

beforeEach(() => {
  home = mkdtempSync(join(tmpdir(), "pi-famulus-trim-"));
});
afterEach(() => rmSync(home, { recursive: true, force: true }));

function record(childId: string, extra: Partial<AgentChildRecord> = {}): AgentChildRecord {
  return {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: SESSION, name: childId, agent: "worker",
    status: "completed", started_at: NOW - 49 * HOUR, ended_at: NOW - 48 * HOUR, ...extra,
  };
}

/** As the extension writes it, stamped with this process. */
function write(childId: string, extra: Partial<AgentChildRecord> = {}): void {
  writeAgentChildRecord(home, record(childId, extra));
  writeFileSync(transcriptPath(home, SESSION, childId), "{}\n");
}

/** As something else left it: exactly these fields. */
function writeRaw(childId: string, extra: Partial<AgentChildRecord> = {}): void {
  mkdirSync(join(home, "sessions", SESSION, "agents"), { recursive: true });
  writeFileSync(agentRecordPath(home, SESSION, childId), JSON.stringify(record(childId, extra)));
  writeFileSync(transcriptPath(home, SESSION, childId), "{}\n");
}

const config = (value: unknown) => writeFileSync(join(home, "config.json"), JSON.stringify({ finishedAgentRetention: value }));
const present = (childId: string) => existsSync(agentRecordPath(home, SESSION, childId));
const transcribed = (childId: string) => existsSync(transcriptPath(home, SESSION, childId));
const deadPid = () => spawnSync(process.execPath, ["-e", ""]).pid!;

function deps(overrides: Partial<TrimDeps> = {}): TrimDeps {
  return {
    home,
    sessionId: SESSION,
    now: () => NOW,
    mayTrim: () => true,
    holdsRun: () => false,
    warmChildren: async () => [],
    ...overrides,
  };
}

/** One trim over `childId` and a record nothing keeps, which shows the trim ran. */
async function trimBeside(childId: string, overrides: Partial<TrimDeps> = {}): Promise<void> {
  write("ch_control");
  await trimAgentRecords(deps(overrides));
  expect([present("ch_control"), transcribed("ch_control")]).toEqual([false, false]);
  expect([present(childId), transcribed(childId)]).toEqual([true, true]);
}

describe("what trimming removes", () => {
  it("stamps every record with the writing process", () => {
    write("ch_stamp", { writer_pid: 1 });
    expect(JSON.parse(readFileSync(agentRecordPath(home, SESSION, "ch_stamp"), "utf8")).writer_pid).toBe(process.pid);
  });

  it("removes a record past the default 24 hours with its transcript, and no younger one", async () => {
    write("ch_old", { ended_at: NOW - 24 * HOUR });
    write("ch_young", { ended_at: NOW - 24 * HOUR + 1 });
    await trimAgentRecords(deps());
    expect([present("ch_old"), transcribed("ch_old")]).toEqual([false, false]);
    expect([present("ch_young"), transcribed("ch_young")]).toEqual([true, true]);
  });

  it("reads finishedAgentRetention at each trim, and takes the default for one it cannot read", async () => {
    write("ch_hour", { ended_at: NOW - HOUR });
    config("2h");
    await trimAgentRecords(deps());
    expect(present("ch_hour")).toBe(true);
    config("soon");
    await trimAgentRecords(deps());
    expect(present("ch_hour")).toBe(true);
    config("30m");
    await trimAgentRecords(deps());
    expect(present("ch_hour")).toBe(false);
  });

  it("removes the record of a writer that is gone", async () => {
    writeRaw("ch_dead", { writer_pid: deadPid() });
    await trimAgentRecords(deps());
    expect(present("ch_dead")).toBe(false);
  });

  it("removes the oldest beyond 200 finished records, however young", async () => {
    const ids = Array.from({ length: 205 }, (_, i) => `ch_${String(i).padStart(3, "0")}`);
    ids.forEach((id, i) => write(id, { ended_at: NOW - HOUR + i }));
    await trimAgentRecords(deps());
    expect(ids.filter((id) => !present(id))).toEqual(ids.slice(0, 5));
    expect(ids.filter((id) => !transcribed(id))).toEqual(ids.slice(0, 5));
  });

  it("counts kept finished records among the 200, and unfinished ones not", async () => {
    const ids = Array.from({ length: 200 }, (_, i) => `ch_${String(i).padStart(3, "0")}`);
    ids.forEach((id, i) => write(id, { ended_at: NOW - HOUR + i }));
    write("ch_running", { status: "running", started_at: NOW, ended_at: undefined });
    await trimAgentRecords(deps());
    expect(ids.every(present)).toBe(true);
    write("ch_owed", { wake_due: true, ended_at: NOW });
    await trimAgentRecords(deps());
    expect(ids.filter((id) => !present(id))).toEqual([ids[0]]);
    expect([present("ch_owed"), present("ch_running")]).toEqual([true, true]);
  });
});

describe("what keeps a record that would otherwise go", () => {
  it.each(["pending", "running"] as const)("a child that is %s", async (status) => {
    write("ch_busy", { status, ended_at: undefined });
    await trimBeside("ch_busy");
  });

  it("a completion notice the record owes", async () => {
    write("ch_owed", { wake_due: true });
    await trimBeside("ch_owed");
  });

  it("a run still held in memory", async () => {
    write("ch_held", { run_id: "run_held" });
    await trimBeside("ch_held", { holdsRun: (runId) => runId === "run_held" });
  });

  it("an unfinished child in its run", async () => {
    write("ch_done", { run_id: "run_half" });
    write("ch_busy", { run_id: "run_half", status: "running", ended_at: undefined });
    await trimBeside("ch_done");
  });

  it("another writer that is alive", async () => {
    writeRaw("ch_other", { writer_pid: process.ppid });
    await trimBeside("ch_other");
  });

  it("no writer stamp, whose liveness is unknown", async () => {
    writeRaw("ch_unstamped");
    await trimBeside("ch_unstamped");
  });

  it("the daemon listing the child as alive", async () => {
    write("ch_warm");
    await trimBeside("ch_warm", { warmChildren: async () => ["ch_warm"] });
  });
});

describe("when nothing is trimmed", () => {
  it.each([
    ["the daemon cannot be asked", async () => { throw new Error("status failed"); }],
    ["the reply has no warm_agents", async () => undefined],
  ])("%s", async (_label, warmChildren) => {
    write("ch_old");
    await trimAgentRecords(deps({ warmChildren }));
    expect([present("ch_old"), transcribed("ch_old")]).toEqual([true, true]);
  });

  it("the session is lost while the daemon is being asked", async () => {
    write("ch_old");
    let held = true;
    await trimAgentRecords(deps({
      mayTrim: () => held,
      warmChildren: async () => {
        held = false;
        return [];
      },
    }));
    expect(present("ch_old")).toBe(true);
  });
});
