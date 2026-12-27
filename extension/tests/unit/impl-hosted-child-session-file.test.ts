/**
 * Children created before `--session-dir` keep their Pi session in pi's own
 * session directory. They must reopen that file instead of starting empty.
 */
import { mkdirSync, mkdtempSync, readdirSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type { ManagerClient } from "../../src/manager-client";
import { createHostedSessionFn } from "../../src/subagent/hosted-session";
import { FakeHostedManager, resetHostedFakes } from "./hosted-fakes";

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

function put(dir: string, name = FILE): string {
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, name), "{}\n");
  return join(dir, name);
}

/** pi's per-cwd directory under its sessions root. */
const perCwd = () => join(agentDir, "sessions", `--${cwd.replace(/^[/\\]/, "").replace(/[/\\:]/g, "-")}--`);

async function sessionArgs(): Promise<Record<string, string | undefined>> {
  process.env.PI_FAMULUS_PI = JSON.stringify(["pi"]);
  const manager = new FakeHostedManager();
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
  const session = await createSession({
    childId: CHILD, runId: "run_legacy", name: "worker", prompt: "unused", timeoutMs: 10_000, depth: 1,
    agent: { name: "worker", description: "legacy", systemPrompt: "s", source: "builtin" },
  });
  await session.dispose();
  const argv = manager.spawns[0].argv;
  const flag = (name: string) => (argv.includes(name) ? argv[argv.indexOf(name) + 1] : undefined);
  return { session: flag("--session"), sessionDir: flag("--session-dir"), sessionId: flag("--session-id") };
}

const dedicated = () => ({ session: undefined, sessionDir: join(home, "agents", "sessions"), sessionId: CHILD });
const reopen = (path: string) => ({ session: path, sessionDir: undefined, sessionId: undefined });

describe("which pi session a hosted child opens", () => {
  it("reopens the file in pi's default directory for this cwd", async () => {
    const legacy = put(perCwd());
    expect(await sessionArgs()).toEqual(reopen(legacy));
    expect(readdirSync(perCwd())).toEqual([FILE]);
  });

  it("uses the dedicated directory when the child's file is there", async () => {
    put(perCwd());
    put(join(home, "agents", "sessions"));
    expect(await sessionArgs()).toEqual(dedicated());
  });

  it("uses the dedicated directory for a new child, ignoring other children's files", async () => {
    put(perCwd(), "2026-12-01T10-00-00-000Z_ch_other.jsonl");
    expect(await sessionArgs()).toEqual(dedicated());
  });

  it("looks where PI_CODING_AGENT_SESSION_DIR points", async () => {
    const dir = join(root, "env-sessions");
    process.env.PI_CODING_AGENT_SESSION_DIR = dir;
    const legacy = put(dir);
    expect(await sessionArgs()).toEqual(reopen(legacy));
  });

  it("looks where the sessionDir setting points", async () => {
    const dir = join(root, "settings-sessions");
    mkdirSync(agentDir, { recursive: true });
    writeFileSync(join(agentDir, "settings.json"), JSON.stringify({ sessionDir: dir }));
    const legacy = put(dir);
    expect(await sessionArgs()).toEqual(reopen(legacy));
  });
});
