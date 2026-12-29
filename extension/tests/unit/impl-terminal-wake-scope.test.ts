/** A finished child is looked up in this session's records only. */
import { mkdtempSync, readFileSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath, agentRecordsDir, writeAgentChildRecord } from "../../src/subagent/agent-records";
import { resetHostedFakes, startHostedExtension, until } from "./hosted-fakes";
import "../../src/index";

vi.mock("node:fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:fs")>();
  return { ...actual, readFileSync: vi.fn(actual.readFileSync), readdirSync: vi.fn(actual.readdirSync) };
});
vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-wake-scope-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

const record = (sessionId: string, childId: string) =>
  JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8") as string) as { wake_due?: boolean };

describe("terminal wake records", () => {
  it("marks this session's record and reads no other session's", async () => {
    const sid = "sess-wake";
    // Listed ahead of this session's directory.
    const other = "a-other";
    const ext = await startHostedExtension({ sessionId: sid, cwd: home });
    try {
      const childId = await ext.spawnChild();
      writeAgentChildRecord(home, {
        v: 1, kind: "agent", child_id: childId, run_id: "run_other", session_id: other, name: "kid", agent: "worker",
        status: "completed", started_at: 1, ended_at: 2,
      });
      vi.mocked(readFileSync).mockClear();
      vi.mocked(readdirSync).mockClear();
      ext.manager.finish(childId, { content: [{ type: "text", text: "done" }], stopReason: "stop" });
      await until(() => ext.pi.sent.some((entry) => String(entry.message.content).includes("subagent-done")), "the wake");
      const read = [...vi.mocked(readFileSync).mock.calls, ...vi.mocked(readdirSync).mock.calls].map(([path]) => String(path));
      expect(read.filter((path) => path.startsWith(agentRecordsDir(home, other)))).toEqual([]);
      expect(record(sid, childId).wake_due).toBe(true);
      expect(record(other, childId).wake_due).toBeUndefined();
    } finally {
      await ext.shutdown();
    }
  });
});
