/**
 * The extension is the only deleter of individual subagent records, and only
 * its own session's: what may go, what is pinned, and who owns a record.
 */
import { spawnSync } from "node:child_process";
import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { agentRecordPath, writeAgentChildRecord, type AgentChildRecord } from "../../src/subagent/agent-records";
import { trimAgentRecords, type TrimDeps } from "../../src/subagent/record-trim";
import { SubagentRegistry } from "../../src/subagent/registry";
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
    status: "completed", started_at: NOW - 2 * HOUR, ended_at: NOW - HOUR, ...extra,
  };
}

const transcriptOf = (childId: string) => transcriptPath(home, SESSION, childId);

function write(childId: string, extra: Partial<AgentChildRecord> = {}): void {
  writeAgentChildRecord(home, record(childId, extra), { owned: true });
  appendFileSync(transcriptOf(childId), "{}\n");
}

/** As an older extension left it: no writer stamp. */
function writeUnstamped(childId: string, extra: Partial<AgentChildRecord> = {}): void {
  mkdirSync(join(home, "sessions", SESSION, "agents"), { recursive: true });
  writeFileSync(agentRecordPath(home, SESSION, childId), JSON.stringify(record(childId, extra)));
  appendFileSync(transcriptOf(childId), "{}\n");
}

const present = (childId: string) => existsSync(agentRecordPath(home, SESSION, childId));

function deps(overrides: Partial<TrimDeps> = {}): TrimDeps {
  return {
    home,
    sessionId: SESSION,
    pid: process.pid,
    now: () => NOW,
    retentionMs: () => 0,
    fenced: () => true,
    inRegistry: () => false,
    everHeld: () => true,
    holdsWarm: () => false,
    daemonHolds: async () => false,
    forget: () => {},
    ...overrides,
  };
}

describe("trimming this session's finished records", () => {
  it("stamps a record its writer owns with the writing process", () => {
    write("ch_stamp", { writer_pid: 1 });
    expect(JSON.parse(readFileSync(agentRecordPath(home, SESSION, "ch_stamp"), "utf8")).writer_pid).toBe(process.pid);
  });

  it("removes an expired record with its transcript and drops the writer counters", async () => {
    write("ch_old");
    write("ch_young", { ended_at: NOW - 10 });
    const forgotten: string[] = [];
    await trimAgentRecords(deps({ retentionMs: () => HOUR, forget: (id) => forgotten.push(id) }));
    expect(present("ch_old")).toBe(false);
    expect(existsSync(transcriptOf("ch_old"))).toBe(false);
    expect(present("ch_young")).toBe(true);
    expect(forgotten).toEqual(["ch_old"]);
  });

  it("never removes unfinished, wake-due, warm or registry-held records", async () => {
    write("ch_running", { status: "running" });
    write("ch_pending", { status: "pending" });
    write("ch_wake", { wake_due: true });
    write("ch_warm");
    write("ch_early", { run_id: "run_live" });
    await trimAgentRecords(deps({ inRegistry: (runId) => runId === "run_live", holdsWarm: (id) => id === "ch_warm" }));
    for (const id of ["ch_running", "ch_pending", "ch_wake", "ch_warm", "ch_early"]) {
      expect(present(id), id).toBe(true);
      expect(existsSync(transcriptOf(id)), id).toBe(true);
    }
  });

  it("leaves a live process's records alone, and takes them once it is dead", async () => {
    // A is this test process (a live pid); B has another identity.
    write("ch_a1", { run_id: "run_a" });
    write("ch_a2", { run_id: "run_a" });
    const b = { pid: process.pid + 1 };
    await trimAgentRecords(deps(b));
    expect([present("ch_a1"), present("ch_a2")]).toEqual([true, true]);
    write("ch_a1", { run_id: "run_a", result_tail: "written later" });
    appendFileSync(transcriptOf("ch_a1"), "{\"later\":true}\n");
    await trimAgentRecords(deps({ ...b, retentionMs: () => 2 * HOUR }));
    expect(JSON.parse(readFileSync(agentRecordPath(home, SESSION, "ch_a1"), "utf8")).result_tail).toBe("written later");
    expect(readFileSync(transcriptOf("ch_a1"), "utf8")).toContain("later");

    await trimAgentRecords(deps({ ...b, isPidAlive: () => false }));
    expect([present("ch_a1"), present("ch_a2")]).toEqual([false, false]);
  });

  it("checks a real dead pid as dead", async () => {
    const dead = spawnSync(process.execPath, ["-e", ""]).pid;
    writeUnstamped("ch_dead", { writer_pid: dead });
    writeUnstamped("ch_odd", { writer_pid: -1 });
    await trimAgentRecords(deps());
    expect(present("ch_dead")).toBe(false);
    expect(present("ch_odd"), "a pid that cannot be checked counts as alive").toBe(true);
  });

  it("keeps a dead writer's record while its run is unfinished or the daemon holds the child", async () => {
    const dead = { writer_pid: 999_999 };
    writeUnstamped("ch_done", { ...dead, run_id: "run_half" });
    writeUnstamped("ch_still", { ...dead, run_id: "run_half", status: "running" });
    writeUnstamped("ch_held", dead);
    writeUnstamped("ch_unsure", dead);
    await trimAgentRecords(deps({
      isPidAlive: () => false,
      daemonHolds: async (id) => {
        if (id === "ch_unsure") throw new Error("lookup failed");
        return id === "ch_held";
      },
    }));
    for (const id of ["ch_done", "ch_still", "ch_held", "ch_unsure"]) expect(present(id), id).toBe(true);
  });

  it("takes an unstamped record only when it ended at least 24 hours ago", async () => {
    writeUnstamped("ch_recent", { ended_at: NOW - HOUR });
    writeUnstamped("ch_ancient", { ended_at: NOW - 25 * HOUR });
    await trimAgentRecords(deps());
    expect(present("ch_recent")).toBe(true);
    expect(present("ch_ancient")).toBe(false);
  });

  it("keeps the newest 200 trimmable records, not counting pinned ones", async () => {
    for (let i = 0; i < 205; i++) write(`ch_${String(i).padStart(3, "0")}`, { ended_at: NOW - HOUR + i });
    for (let i = 0; i < 3; i++) write(`ch_pin${i}`, { wake_due: true, ended_at: NOW - 3 * HOUR });
    await trimAgentRecords(deps({ retentionMs: () => 24 * HOUR }));
    const left = Array.from({ length: 205 }, (_, i) => i).filter((i) => present(`ch_${String(i).padStart(3, "0")}`));
    expect(left).toHaveLength(200);
    expect(left[0]).toBe(5);
    expect([0, 1, 2].every((i) => present(`ch_pin${i}`))).toBe(true);
  });

  it("stops when the fence closes during a daemon lookup", async () => {
    writeUnstamped("ch_first", { writer_pid: 999_999 });
    let open = true;
    await trimAgentRecords(deps({
      isPidAlive: () => false,
      fenced: () => open,
      daemonHolds: async () => {
        open = false;
        return false;
      },
    }));
    expect(present("ch_first")).toBe(true);
  });
});

describe("records this process stamped under an earlier registry", () => {
  /** As `/new` then `/resume` leaves them: same pid, and a registry that never held the run. */
  function switched(daemonHolds: boolean, registry = new SubagentRegistry()) {
    const asked: string[] = [];
    return {
      asked,
      deps: deps({
        inRegistry: (runId) => registry.get(runId) !== undefined,
        everHeld: (runId) => registry.everHeld(runId),
        daemonHolds: async (childId) => (asked.push(childId), daemonHolds),
      }),
    };
  }

  it("asks the daemon and keeps a child it still holds, then removes it once it does not", async () => {
    write("ch_held");
    const held = switched(true);
    await trimAgentRecords(held.deps);
    expect(held.asked).toEqual(["ch_held"]);
    expect(present("ch_held")).toBe(true);

    await trimAgentRecords(switched(false).deps);
    expect(present("ch_held")).toBe(false);
  });

  it("keeps it while another child of its run is unfinished", async () => {
    write("ch_done", { run_id: "run_shared" });
    write("ch_busy", { run_id: "run_shared", status: "running", ended_at: undefined });
    await trimAgentRecords(switched(false).deps);
    expect(present("ch_done")).toBe(true);
  });

  it("removes without a lookup a record of a run this registry held and delivered", async () => {
    const registry = new SubagentRegistry();
    const { runId } = registry.createRun("tasks");
    const childId = registry.addChild(runId, { name: "one", agent: "worker" });
    registry.finalizeRun(runId, "never submitted");
    registry.markDelivered(runId);
    await registry.disposeRun(runId);
    write(childId, { run_id: runId });

    const { asked, deps: trim } = switched(true, registry);
    await trimAgentRecords(trim);

    expect(asked).toEqual([]);
    expect(present(childId)).toBe(false);
  });
});
