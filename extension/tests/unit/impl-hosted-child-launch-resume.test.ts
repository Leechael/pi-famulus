/**
 * Child ids must not collide with anything still on disk, and a child whose
 * conversation is gone is reported, not silently started over.
 */
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { getAgentDir } from "@earendil-works/pi-coding-agent";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath, writeAgentChildRecord } from "../../src/subagent/agent-records";
import { resetHostedFakes, startHostedExtension, textOf, until } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const forcedIds: string[] = [];
vi.mock("node:crypto", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:crypto")>();
  return {
    ...actual,
    randomBytes: (size: number) => (size === 4 && forcedIds.length > 0 ? Buffer.from(forcedIds.shift()!, "hex") : actual.randomBytes(size)),
  };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-resume-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

function seed(sessionId: string, childId: string): void {
  writeAgentChildRecord(home, {
    v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name: childId, agent: "worker",
    status: "completed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000, prompt_head: "work",
  });
}

describe("child ids", () => {
  it("skips ids held by the archive, the legacy directory or a record of this session", async () => {
    const sid = "sess-ids";
    const cwd = mkdtempSync(join(home, "work-"));
    const put = (dir: string, id: string) => {
      mkdirSync(dir, { recursive: true });
      writeFileSync(join(dir, `2026-12-01T10-00-00-000Z_ch_${id}.jsonl`), "{}\n");
    };
    put(join(home, "agents", "sessions"), "aaaaaaaa");
    const { realpathSync } = await import("node:fs");
    put(join(getAgentDir(), "sessions", `--${realpathSync(cwd).replace(/^[/\\]/, "").replace(/[/\\:]/g, "-")}--`), "bbbbbbbb");
    seed(sid, "ch_cccccccc");
    const ext = await startHostedExtension({ sessionId: sid, cwd });
    try {
      forcedIds.push("00000001", "aaaaaaaa", "bbbbbbbb", "cccccccc", "dddddddd");
      expect(await ext.spawnChild("work")).toBe("ch_dddddddd");
    } finally {
      forcedIds.length = 0;
      await ext.shutdown();
    }
  });
});

describe("resuming a child whose conversation is gone", () => {
  it("fails with the reason, spawns nothing and stops offering it", async () => {
    const sid = "sess-gone";
    seed(sid, "ch_0000f001");
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      await expect(ext.run({ action: "resume", child_id: "ch_0000f001", message: "more" })).rejects.toThrow(/conversation is gone/);
      expect(ext.manager.spawns).toEqual([]);
      const status = textOf(await ext.run({ action: "status", child_id: "ch_0000f001" }));
      expect(status).toContain("not resumable");
      expect(JSON.parse(readFileSync(agentRecordPath(home, sid, "ch_0000f001"), "utf8")).conversation_gone).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("records the session file a live child reports, and resumes that one", async () => {
    const sid = "sess-file";
    const first = await startHostedExtension({ sessionId: sid, cwd: home });
    const childId = await first.spawnChild("work");
    const file = first.manager.spawns[0] && join(home, "agents", "sessions", `reported_${childId}.jsonl`);
    writeFileSync(file, "{}\n");
    first.manager.emit({ event: "agent_state", child_id: childId, residency: "warm", activity: "running", driver: "parent", session_file: file });
    first.manager.finish(childId, { content: [{ type: "text", text: "FIRST" }], stopReason: "stop" });
    const record = () => JSON.parse(readFileSync(agentRecordPath(home, sid, childId), "utf8"));
    await until(() => record().status === "completed", "the first result");
    expect(record().session_file).toBe(file);
    await first.shutdown();
    resetHostedFakes();

    const second = await startHostedExtension({ sessionId: sid, cwd: home, reason: "resume" });
    try {
      await second.run({ action: "resume", child_id: childId, message: "more" });
      await until(() => second.manager.spawns.length === 1, "the re-spawn");
      expect(second.manager.spawns[0].argv).toContain(file);
      expect(second.manager.spawns[0].argv).not.toContain("--session-id");
      expect(existsSync(file)).toBe(true);
    } finally {
      await second.shutdown();
    }
  });
});
