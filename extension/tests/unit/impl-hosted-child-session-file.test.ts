/**
 * A launch names a new session id; a resume names the child's own session file
 * (archive first, then where pi kept it before `--session-dir`) and never
 * starts an empty one.
 */
import { mkdirSync, mkdtempSync, readdirSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ManagerClient, ManagerError } from "../../src/manager-client";
import { createHostedSessionFn } from "../../src/subagent/hosted-session";
import { FakeHostedManager, hostedFakeState, resetHostedFakes } from "./hosted-fakes";

const CHILD = "ch_legacy01";
const FILE = `2026-12-01T10-00-00-000Z_${CHILD}.jsonl`;

let root: string;
let home: string;
let agentDir: string;
let cwd: string;

beforeEach(() => {
  root = realpathSync(mkdtempSync(join(tmpdir(), "pi-famulus-legacy-")));
  home = join(root, "famulus");
  agentDir = join(root, "agent");
  cwd = join(root, "work", "project");
  mkdirSync(cwd, { recursive: true });
});

afterEach(() => {
  resetHostedFakes();
  delete process.env.PI_CODING_AGENT_SESSION_DIR;
  delete process.env.PI_FAMULUS_PI;
  rmSync(root, { recursive: true, force: true });
});

/** The first line pi writes to a session file. */
const header = (sessionCwd: string) => `${JSON.stringify({ type: "session", version: 3, id: CHILD, cwd: sessionCwd })}\n`;

function put(dir: string, name = FILE, sessionCwd = cwd): string {
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, name), header(sessionCwd));
  return join(dir, name);
}

/** pi's per-cwd directory under its sessions root. */
const perCwd = () => join(agentDir, "sessions", `--${cwd.replace(/^[/\\]/, "").replace(/[/\\:]/g, "-")}--`);

async function open(manager: FakeHostedManager, resume?: { sessionFile?: string }, pi = ["pi"]) {
  process.env.PI_FAMULUS_PI = JSON.stringify(pi);
  const createSession = createHostedSessionFn({
    getModelRegistry: () => null,
    getParentModel: () => undefined,
    getParentThinkingLevel: () => "off",
    getCwd: () => cwd,
    getAgentDir: () => agentDir,
    getClient: () => manager as unknown as ManagerClient,
    getHome: () => home,
    extensionEntry: "/ext/index.ts",
  });
  return createSession({
    ...(resume ? { resume } : {}),
    childId: CHILD, runId: "run_legacy", name: "worker", prompt: "unused", timeoutMs: 10_000, depth: 1,
    agent: { name: "worker", description: "legacy", systemPrompt: "s", source: "builtin" },
  });
}

async function sessionArgs(resume?: { sessionFile?: string }, manager = new FakeHostedManager()): Promise<Record<string, string | undefined>> {
  const session = await open(manager, resume);
  await session.dispose();
  const argv = manager.spawns[0].argv;
  const flag = (name: string) => (argv.includes(name) ? argv[argv.indexOf(name) + 1] : undefined);
  return { session: flag("--session"), sessionDir: flag("--session-dir"), sessionId: flag("--session-id") };
}

const dedicated = () => ({ session: undefined, sessionDir: join(home, "agents", "sessions"), sessionId: CHILD });
const reopen = (path: string) => ({ session: path, sessionDir: undefined, sessionId: undefined });

const archive = () => join(home, "agents", "sessions");

describe("which pi session a hosted child opens", () => {
  it("launches with a new session id in the dedicated directory, whatever exists", async () => {
    put(perCwd());
    expect(await sessionArgs()).toEqual(dedicated());
  });

  it("resumes the archived file", async () => {
    put(perCwd());
    const archived = put(archive());
    expect(await sessionArgs({})).toEqual(reopen(archived));
  });

  it("resumes the file in pi's default directory for this cwd", async () => {
    const legacy = put(perCwd());
    expect(await sessionArgs({})).toEqual(reopen(legacy));
    expect(readdirSync(perCwd())).toEqual([FILE]);
  });

  it("looks where PI_CODING_AGENT_SESSION_DIR points", async () => {
    const dir = join(root, "env-sessions");
    process.env.PI_CODING_AGENT_SESSION_DIR = dir;
    const legacy = put(dir);
    expect(await sessionArgs({})).toEqual(reopen(legacy));
  });

  it("looks where the sessionDir setting points", async () => {
    const dir = join(root, "settings-sessions");
    mkdirSync(agentDir, { recursive: true });
    writeFileSync(join(agentDir, "settings.json"), JSON.stringify({ sessionDir: dir }));
    const legacy = put(dir);
    expect(await sessionArgs({})).toEqual(reopen(legacy));
  });

  it("picks the file by the name the record gives, wherever it is now", async () => {
    const archived = put(archive());
    put(archive(), `2027-01-01T00-00-00-000Z_${CHILD}.jsonl`);
    expect(await sessionArgs({ sessionFile: join(perCwd(), FILE) })).toEqual(reopen(archived));
  });

  it("prefers the name the daemon gives", async () => {
    put(archive());
    const newer = put(archive(), `2027-01-01T00-00-00-000Z_${CHILD}.jsonl`);
    hostedFakeState().lookups.set(CHILD, { residency: "parked", session_file: newer });
    expect(await sessionArgs({ sessionFile: join(archive(), FILE) })).toEqual(reopen(newer));
  });

  it("does not take another cwd's child of the same id from a shared directory", async () => {
    put(archive(), FILE, join(root, "elsewhere"));
    const manager = new FakeHostedManager();
    await expect(open(manager, {})).rejects.toThrow(/conversation is gone/);
    expect(manager.spawns).toEqual([]);
  });

  it("fails a resume with no file anywhere, without spawning", async () => {
    put(perCwd(), "2026-12-01T10-00-00-000Z_ch_other.jsonl");
    const manager = new FakeHostedManager();
    await expect(open(manager, {})).rejects.toThrow(`subagent ${CHILD} cannot be resumed: its conversation is gone`);
    expect(manager.spawns).toEqual([]);
  });

  it("surfaces a daemon refusal of a resume without retrying it as a launch", async () => {
    const archived = put(archive());
    const manager = new FakeHostedManager();
    const spawn = vi.spyOn(manager, "agentSpawn").mockRejectedValue(new Error(`${CHILD} is in use by run run_other`));
    await expect(open(manager, {})).rejects.toThrow(/was not started.*in use by run run_other/);
    expect(spawn.mock.calls.map(([call]) => call.argv.includes("--session-id"))).toEqual([false]);
    expect(spawn.mock.calls[0][0].argv).toContain(archived);
  });

  it("does not join a run that died with an evicted child", async () => {
    const manager = new FakeHostedManager();
    const session = await open(manager);
    put(archive());
    manager.state(CHILD, "running");
    const ops: string[] = [];
    vi.spyOn(manager, "agentInput").mockImplementation(async (_id, op) => {
      ops.push(op);
      if (ops.length === 1) throw new ManagerError("E_NOT_FOUND", "unknown child");
      return { disposition: "handled" };
    });
    await session.prompt("continue");
    expect(ops).toEqual(["prompt_steer", "prompt"]);
    await session.dispose();
  });
});

/** The `agent_spawn` request the real client writes for this open. */
async function spawnRequest(resume?: { sessionFile?: string }, pi?: string[]): Promise<Record<string, unknown>> {
  const manager = new FakeHostedManager();
  const sent: Record<string, unknown>[] = [];
  const wire = {
    requireHostedProtocol: () => {},
    request: async (request: Record<string, unknown>) => {
      sent.push(request);
      return { session_id: CHILD };
    },
  };
  vi.spyOn(manager, "agentSpawn").mockImplementation((input) => ManagerClient.prototype.agentSpawn.call(wire as unknown as ManagerClient, input));
  const session = await open(manager, resume, pi);
  await session.dispose();
  expect(sent).toHaveLength(1);
  return sent[0]!;
}

/** The argument pi receives after `--session`. */
const sessionFlag = (request: Record<string, unknown>) => {
  const argv = request.argv as string[];
  return argv[argv.indexOf("--session") + 1];
};

describe("the session file named to the daemon", () => {
  it.each([
    ["plain", ["pi"]],
    ["wrapped, with its own --", ["/usr/bin/env", "--", "pi"]],
  ])("is the one a resume passes to --session (%s pi command)", async (_label, pi) => {
    const archived = put(archive());
    const request = await spawnRequest({}, pi);
    expect(sessionFlag(request)).toBe(archived);
    expect(request.session_file).toBe(archived);
  });

  it("is the file in pi's own session directory for a legacy resume", async () => {
    const legacy = put(perCwd());
    const request = await spawnRequest({});
    expect(sessionFlag(request)).toBe(legacy);
    expect(request.session_file).toBe(legacy);
  });

  it("is absent from a launch", async () => {
    put(archive());
    const request = await spawnRequest(undefined, ["/usr/bin/env", "--", "pi"]);
    expect(request.argv).toContain("--session-id");
    expect(request).not.toHaveProperty("session_file");
  });
});
