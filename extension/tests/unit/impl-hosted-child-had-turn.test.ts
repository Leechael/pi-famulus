/**
 * `had_turn` is what keeps a child that has spoken from being started blank, so
 * every sign of an answer has to reach its record.
 */
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { agentRecordPath } from "../../src/subagent/agent-records";
import { resetHostedFakes, startHostedExtension } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

/** How many of the next record writes fail. */
const failing = vi.hoisted(() => ({ recordWrites: 0 }));
vi.mock("node:fs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:fs")>();
  return {
    ...actual,
    writeFileSync: ((path, data, options) => {
      if (failing.recordWrites > 0 && String(path).includes("agents") && String(path).endsWith(".tmp")) {
        failing.recordWrites--;
        throw new Error("disk full");
      }
      actual.writeFileSync(path, data, options);
    }) as typeof actual.writeFileSync,
  };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-had-turn-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => {
  failing.recordWrites = 0;
  resetHostedFakes();
});

async function runningChild(sessionId: string) {
  const ext = await startHostedExtension({ sessionId, cwd: home });
  const childId = await ext.spawnChild("work");
  ext.manager.rpc(childId, { type: "agent_start" });
  const hadTurn = (): boolean => JSON.parse(readFileSync(agentRecordPath(home, sessionId, childId), "utf8")).had_turn === true;
  return { ext, childId, hadTurn };
}

describe("had_turn on a hosted child's record", () => {
  it("is recorded from an assistant message the daemon truncated to nothing", async () => {
    const { ext, childId, hadTurn } = await runningChild("sess-truncated");
    try {
      ext.manager.rpc(childId, { type: "message_end", payload_truncated: true, message: { role: "assistant", content: [] } });
      expect(hadTurn()).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("is not recorded from a truncated message that is not the assistant's", async () => {
    const { ext, childId, hadTurn } = await runningChild("sess-truncated-user");
    try {
      ext.manager.rpc(childId, { type: "message_end", payload_truncated: true, message: { role: "user", content: [] } });
      expect(hadTurn()).toBe(false);
    } finally {
      await ext.shutdown();
    }
  });

  it("is recorded from the end of a tool call whose start was not seen", async () => {
    const { ext, childId, hadTurn } = await runningChild("sess-tool-end");
    try {
      ext.manager.rpc(childId, { type: "tool_execution_end", toolCallId: "call_1", toolName: "bash" });
      expect(hadTurn()).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("is recorded from a tool end an older daemon replaced whole", async () => {
    const { ext, childId, hadTurn } = await runningChild("sess-tool-end-old");
    try {
      ext.manager.rpc(childId, { type: "truncated", original_type: "tool_execution_end", original_bytes: 5_000_000 });
      expect(hadTurn()).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });

  it("is recorded by a later event when the first write failed", async () => {
    const { ext, childId, hadTurn } = await runningChild("sess-write-failed");
    try {
      failing.recordWrites = 1;
      ext.manager.rpc(childId, { type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "hi" }] } });
      expect(failing.recordWrites).toBe(0);
      expect(hadTurn()).toBe(false);
      // Not an answer itself: the one already seen is still owed to the record.
      ext.manager.rpc(childId, { type: "turn_end" });
      expect(hadTurn()).toBe(true);
    } finally {
      await ext.shutdown();
    }
  });
});
