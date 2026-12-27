/**
 * The registry keeps a bounded number of finished runs. A child of an evicted
 * run is read from its disk record; only actions that need a live child bring
 * it back, without losing what the record already says.
 */
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { agentRecordPath } from "../../src/subagent/agent-records";
import { resetHostedFakes, settleAsync, startHostedExtension, textOf, until } from "./hosted-fakes";
import "../../src/index";

vi.mock("../../src/manager-client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../src/manager-client")>();
  const { FakeHostedManager } = await import("./hosted-fakes");
  return { ...actual, ManagerClient: FakeHostedManager };
});

const home = mkdtempSync(join(tmpdir(), "pi-famulus-run-evicted-"));
process.env.PI_FAMULUS_HOME = home;
process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
const SESSION = "sess-run-evicted";

let ext: Awaited<ReturnType<typeof startHostedExtension>>;
let childId: string;
const path = () => agentRecordPath(home, SESSION, childId);
const record = () => JSON.parse(readFileSync(path(), "utf8"));

beforeAll(async () => {
  ext = await startHostedExtension({ sessionId: SESSION, cwd: home });
  const finish = async (id: string, text: string) => {
    ext.manager.finish(id, { content: [{ type: "text", text }], stopReason: "stop", usage: { input: 100, output: 20 } });
    ext.manager.state(id, "idle", "parked");
    await until(() => JSON.parse(readFileSync(agentRecordPath(home, SESSION, id), "utf8")).status === "completed", `${id} to finish`);
  };
  childId = await ext.spawnChild("first task", "first");
  await finish(childId, "EARLIER RESULT");
  // One more finished run than the registry retains.
  for (let i = 0; i < 64; i++) await finish(await ext.spawnChild("filler", `filler-${i}`), "ok");
  await settleAsync();
  const listed = textOf(await ext.run({ action: "list" }));
  expect(listed).not.toContain(childId);
}, 60_000);

afterAll(async () => {
  await ext?.shutdown();
  resetHostedFakes();
  rmSync(home, { recursive: true, force: true });
});

describe("a child whose run was evicted", () => {
  it("answers status and get from disk without spawning or writing", async () => {
    const spawns = ext.manager.spawns.length;
    const before = readFileSync(path());
    const status = textOf(await ext.run({ action: "status", child_id: childId }));
    expect(status).toContain(`first (${childId}): completed`);
    const got = textOf(await ext.run({ action: "get", child_id: childId }));
    expect(got).toContain("## first (completed)");
    expect(got).toContain("EARLIER RESULT");
    await settleAsync();
    expect(ext.manager.spawns).toHaveLength(spawns);
    expect(readFileSync(path()).equals(before)).toBe(true);
  });

  it("resumes with one spawn and keeps the record until the new turn settles", async () => {
    const spawns = ext.manager.spawns.length;
    const earlier = record();
    await ext.run({ action: "resume", child_id: childId, message: "continue" });
    await until(() => ext.manager.inputs.some((input) => input.childId === childId && input.text === "continue"), "the resumed prompt");
    expect(ext.manager.spawns).toHaveLength(spawns + 1);
    expect(record()).toMatchObject({
      turn: 2,
      result_tail: "EARLIER RESULT",
      tokens_input: earlier.tokens_input,
      tokens_output: earlier.tokens_output,
      started_at: expect.any(Number),
    });
    expect(record().status).not.toBe("interrupted");

    ext.manager.finish(childId, { content: [{ type: "text", text: "NEW RESULT" }], stopReason: "stop", usage: { input: 5, output: 1 } });
    await until(() => record().status === "completed", "the new result");
    expect(record()).toMatchObject({
      turn: 2,
      result_tail: "NEW RESULT",
      tokens_input: earlier.tokens_input + 5,
      tokens_output: earlier.tokens_output + 1,
    });
  });
});
