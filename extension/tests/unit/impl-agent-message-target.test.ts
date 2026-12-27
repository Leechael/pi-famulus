/** `agent_message` picks its target by the same rule as the subagent tool. */
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, afterEach, describe, expect, it, vi } from "vitest";
import { resetHostedFakes, startHostedExtension, textOf, until } from "./hosted-fakes";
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
});
