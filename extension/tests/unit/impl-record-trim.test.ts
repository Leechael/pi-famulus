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
import { ManagerClient } from "../../src/manager-client";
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
    holdsWarm: () => false,
    warmChildren: async () => [],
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
    await trimAgentRecords(deps({ isPidAlive: () => false, warmChildren: async () => ["ch_held"] }));
    for (const id of ["ch_done", "ch_still", "ch_held"]) expect(present(id), id).toBe(true);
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

  it("counts the cap over the records the daemon lets go, not over its warm children", async () => {
    const ids = Array.from({ length: 205 }, (_, i) => `ch_${String(i).padStart(3, "0")}`);
    ids.forEach((id, i) => write(id, { ended_at: NOW - HOUR + i }));
    const warm = ids.slice(-3);
    let asked = 0;
    await trimAgentRecords(deps({ retentionMs: () => 24 * HOUR, warmChildren: async () => (asked++, warm) }));
    expect(asked, "one status call for the whole pass").toBe(1);
    expect(ids.filter((id) => !present(id))).toEqual(ids.slice(0, 2));
  });

  it("removes nothing of 201 records when the newest is warm and 200 are left", async () => {
    const ids = Array.from({ length: 201 }, (_, i) => `ch_${String(i).padStart(3, "0")}`);
    ids.forEach((id, i) => write(id, { ended_at: NOW - HOUR + i }));
    await trimAgentRecords(deps({ retentionMs: () => 24 * HOUR, warmChildren: async () => [ids[200]!] }));
    expect(ids.filter((id) => !present(id))).toEqual([]);
  });

  /** The list as the real client reads it from a status reply. */
  const warmIn = (reply: Record<string, unknown>) => async () => {
    const wire = { request: async () => reply } as unknown as ManagerClient;
    return (await ManagerClient.prototype.status.call(wire, { includeSessions: false })).warm_agents;
  };

  it.each([
    ["has no warm_agents", {}],
    ["has a warm_agents that is not a list", { warm_agents: "ch_old" }],
    ["has a warm_agents that lists something else", { warm_agents: [1] }],
  ])("trims nothing when the status reply %s", async (_label, reply) => {
    write("ch_old");
    await trimAgentRecords(deps({ warmChildren: warmIn(reply) }));
    expect(present("ch_old")).toBe(true);
    expect(existsSync(transcriptOf("ch_old"))).toBe(true);
  });

  it("trims when the status reply lists no warm child, and keeps one it lists", async () => {
    write("ch_old");
    write("ch_attached");
    await trimAgentRecords(deps({ warmChildren: warmIn({ warm_agents: ["ch_attached"] }) }));
    expect([present("ch_old"), present("ch_attached")]).toEqual([false, true]);
    await trimAgentRecords(deps({ warmChildren: warmIn({ warm_agents: [] }) }));
    expect(present("ch_attached")).toBe(false);
  });

  it("trims nothing when the status call fails", async () => {
    write("ch_old");
    await trimAgentRecords(deps({ warmChildren: async () => { throw new Error("status failed"); } }));
    expect(present("ch_old")).toBe(true);
  });

  it("stops when the fence closes during a daemon lookup", async () => {
    writeUnstamped("ch_first", { writer_pid: 999_999 });
    let open = true;
    await trimAgentRecords(deps({
      isPidAlive: () => false,
      fenced: () => open,
      warmChildren: async () => {
        open = false;
        return [];
      },
    }));
    expect(present("ch_first")).toBe(true);
  });
});

describe("records this process stamped", () => {
  /** A registry and the deps reading it, with a daemon holding `warm`. */
  function withRegistry(warm: string[], registry: SubagentRegistry) {
    return deps({
      inRegistry: (runId) => registry.get(runId) !== undefined,
      warmChildren: async () => warm,
    });
  }

  /** A delivered run of one child that a later run has pushed out of a registry holding one. */
  function evictedRun(registry: SubagentRegistry) {
    const [first] = ["one", "two"].map((name) => {
      const { runId } = registry.createRun("tasks");
      const childId = registry.addChild(runId, { name, agent: "worker" });
      registry.finalizeRun(runId, "never submitted");
      registry.markDelivered(runId);
      return { runId, childId };
    });
    expect(registry.get(first!.runId)).toBeUndefined();
    return first!;
  }

  it("under an earlier registry: keeps a child the daemon still holds, then removes it once it does not", async () => {
    write("ch_held");
    await trimAgentRecords(withRegistry(["ch_held"], new SubagentRegistry()));
    expect(present("ch_held")).toBe(true);
    await trimAgentRecords(withRegistry([], new SubagentRegistry()));
    expect(present("ch_held")).toBe(false);
  });

  it("keeps it while another child of its run is unfinished", async () => {
    write("ch_done", { run_id: "run_shared" });
    write("ch_busy", { run_id: "run_shared", status: "running", ended_at: undefined });
    await trimAgentRecords(withRegistry([], new SubagentRegistry()));
    expect(present("ch_done")).toBe(true);
  });

  it("asks the daemon about a child of a run this registry evicted", async () => {
    const registry = new SubagentRegistry({ maxCompletedRuns: 1 });
    const { runId, childId } = evictedRun(registry);
    write(childId, { run_id: runId });
    await trimAgentRecords(withRegistry([childId], registry));
    expect(present(childId)).toBe(true);
    await trimAgentRecords(withRegistry([], registry));
    expect(present(childId)).toBe(false);
  });

  it("is remembered by no registry collection once its run is gone", async () => {
    const registry = new SubagentRegistry({ maxCompletedRuns: 1 });
    const { runId, childId } = evictedRun(registry);
    const kept = Object.values(registry).filter((value) => value instanceof Map || value instanceof Set || Array.isArray(value))
      .flatMap((value) => [...(value as Iterable<unknown>)].flat());
    expect(kept).not.toContain(runId);
    expect(kept).not.toContain(childId);
  });
});
