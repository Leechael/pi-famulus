/** `agent_message` picks its target by the same rule as the subagent tool. */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { writeAgentChildRecord } from "../../src/subagent/agent-records";
import { resetHostedFakes, startHostedExtension, textOf, until, writeSessionFile } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-message-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
afterAll(() => rmSync(home, { recursive: true, force: true }));
afterEach(() => resetHostedFakes());

type Extension = Awaited<ReturnType<typeof startHostedExtension>>;

async function withChildren(sessionId: string, names: string[], body: (ext: Extension, ids: string[]) => Promise<void>): Promise<void> {
  const ext = await startHostedExtension({ sessionId, cwd: home });
  try {
    const ids: string[] = [];
    for (const name of names) ids.push(await ext.spawnChild("work", name));
    await body(ext, ids);
  } finally {
    await ext.shutdown();
  }
}

const send = async (ext: Extension, to: string) =>
  textOf(await ext.pi.tool("agent_message").execute("call", { action: "send", to, message: "hello" }, undefined, undefined, ext.ctx));
const delivered = (ext: Extension) => ext.manager.inputs.filter((input) => input.text.includes("hello")).map((input) => input.childId);

describe("agent_message target", () => {
  it("reports a shared name with both ids and sends nothing", async () => {
    await withChildren("sess-msg-twin", ["twin", "twin"], async (ext, [a, b]) => {
      const text = await send(ext, "twin");
      expect(text).toMatch(/ambiguous/i);
      expect(text).toContain(a);
      expect(text).toContain(b);
      expect(delivered(ext)).toEqual([]);
    });
  });

  it("delivers to an exact id even when a sibling is named like it", async () => {
    await withChildren("sess-msg-id", ["first"], async (ext, [a]) => {
      await ext.spawnChild("work", a);
      await send(ext, a);
      await until(() => delivered(ext).length > 0, "the message");
      expect(delivered(ext)).toEqual([a]);
    });
  });

  it("delivers to a unique name", async () => {
    await withChildren("sess-msg-name", ["first", "second"], async (ext, [, b]) => {
      await send(ext, "second");
      await until(() => delivered(ext).length > 0, "the message");
      expect(delivered(ext)).toEqual([b]);
    });
  });

  /** A finished child that only the records hold, with a conversation on file. */
  function record(sessionId: string, childId: string, name: string): void {
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name, agent: "worker",
      status: "completed", started_at: Date.now() - 2000, ended_at: Date.now() - 1000,
    });
    writeSessionFile(join(home, "agents", "sessions"), childId, home);
  }

  it("reports a name a held and a recorded child share, and does nothing", async () => {
    record("sess-msg-mixed", "ch_0000aa01", "twin");
    await withChildren("sess-msg-mixed", ["twin"], async (ext, [held]) => {
      const spawn = vi.spyOn(ext.manager, "agentSpawn");
      const prompted = ext.manager.inputs.length;
      const text = await send(ext, "twin");
      expect(text).toMatch(/ambiguous/i);
      expect(text).toContain(held);
      expect(text).toContain("ch_0000aa01");
      expect(ext.manager.inputs).toHaveLength(prompted);
      expect(spawn).not.toHaveBeenCalled();
    });
  });

  it.each(["held", "recorded"])("delivers by id to the %s one of two namesakes", async (which) => {
    const recordedId = which === "held" ? "ch_0000aa02" : "ch_0000aa03";
    record(`sess-msg-pick-${which}`, recordedId, "twin");
    await withChildren(`sess-msg-pick-${which}`, ["twin"], async (ext, [held]) => {
      const target = which === "held" ? held : recordedId;
      await send(ext, target);
      await until(() => delivered(ext).length > 0, "the message");
      expect(delivered(ext)).toEqual([target]);
    });
  });

  it("delivers to a name unique among held and recorded children", async () => {
    record("sess-msg-unique", "ch_0000aa04", "stored");
    await withChildren("sess-msg-unique", ["first"], async (ext) => {
      await send(ext, "stored");
      await until(() => delivered(ext).length > 0, "the message");
      expect(delivered(ext)).toEqual(["ch_0000aa04"]);
    });
  });

  it("lists, and hints at, every child a send can reach, each once", async () => {
    record("sess-msg-list", "ch_0000aa05", "stored");
    await withChildren("sess-msg-list", ["first"], async (ext, [held]) => {
      const listed = textOf(await ext.pi.tool("agent_message").execute("call", { action: "list" }, undefined, undefined, ext.ctx));
      expect(listed).toContain("Children: 2");
      expect(listed).toContain("ch_0000aa05");
      expect(listed).toContain(held);
      const unknown = await send(ext, "nobody");
      expect(unknown).toContain(`${held} (first)`);
      expect(unknown).toContain("ch_0000aa05 (stored)");
    });
  });
});
