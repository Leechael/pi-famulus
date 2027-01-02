import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, it } from "node:test";
import { fileURLToPath } from "node:url";
import {
  BACKGROUND_CONTEXT as context,
  type FolderPath,
  type Reference,
  type EpochMs,
  until,
  withTicks,
} from "@earendil-works/pi-roam/v1";
import { type MachineId, ThisDevice } from "@earendil-works/pi-roam/v1/environments";
import { OneThing } from "@earendil-works/pi-roam/v1/server";
import {
  builtInPlugin,
  owner,
  ROOT_CONVERSATION,
  TEST_MODEL_PROVIDER,
  type TestHarness,
  type TestServer,
  testHarness,
  testServer,
  within,
} from "@earendil-works/pi-roam/v1/testing";
import { CodingToolsKind } from "@earendil-works/pi-roam/v1/tools";
import { fauxAssistantMessage, fauxText, fauxToolCall } from "@earendil-works/pi-roam/v1/worker";
import { Mentions } from "@earendil-works/pi-roam/v1/mentions";
import { Expansion } from "@earendil-works/pi-roam/v1/worker/mentions";
import { FamulusPeerMention, type FamulusToolsId, FamulusToolsKind } from "../contract.ts";
import { FamulusPeers } from "../own.ts";

const EXTENSION_DIR = fileURLToPath(new URL("../../", import.meta.url));
const REPO_ROOT = fileURLToPath(new URL("../../../", import.meta.url));

function findRealManagerBinary(): string | null {
  const fromEnv = process.env.PI_FAMULUS_MANAGER_PATH;
  if (fromEnv && existsSync(fromEnv)) return fromEnv;
  const binName = process.platform === "win32" ? "pi-famulus.exe" : "pi-famulus";
  for (const profile of ["debug", "release"]) {
    const candidate = join(REPO_ROOT, "manager", "target", profile, binName);
    if (existsSync(candidate)) return candidate;
  }
  return null;
}

const REAL_MANAGER_BINARY = findRealManagerBinary();

function stagePluginRepo(): string {
  const dir = mkdtempSync(join(tmpdir(), "pi-famulus-roam-repo-"));
  cpSync(join(EXTENSION_DIR, "package.json"), join(dir, "package.json"));
  cpSync(join(EXTENSION_DIR, "roam"), join(dir, "roam"), { recursive: true });
  cpSync(join(EXTENSION_DIR, "src"), join(dir, "src"), { recursive: true });
  return dir;
}

async function setupHarness(
  server: TestServer,
  stagedRepo: string,
  thisDevice: MachineId,
  workDir: string,
): Promise<{ h: TestHarness; famulusTools: FamulusToolsId }> {
  const h = await testHarness(
    server,
    {
      plugins: [stagedRepo, builtInPlugin("tools"), builtInPlugin("environments"), builtInPlugin("mentions")],
      location: { machine: thisDevice, folder: workDir as FolderPath },
    },
    context,
  );
  const { thing } = await server.host.get(OneThing, { kind: FamulusToolsKind.name }, context);
  const famulusTools = (await until(thing, (id) => id !== "", within("famulus tools seeded", context))) as FamulusToolsId;
  await h.held(famulusTools, (held) => held.granted.has("use"), within("famulus tools held", context));

  const { thing: codingThing } = await server.host.get(OneThing, { kind: CodingToolsKind.name }, context);
  const codingId = await until(codingThing, (id) => id !== "", within("coding tools seeded", context));
  await h.held(codingId, (held) => held.granted.has("use"), within("coding tools held", context));
  await h.held(thisDevice, (held) => held.granted.has("work"), within("this device held", context));
  return { h, famulusTools };
}

function stopIsolatedDaemon(binary: string, famulusHome: string): void {
  try {
    spawnSync(binary, ["--home", famulusHome, "shutdown"], {
      env: { ...process.env, PI_FAMULUS_HOME: famulusHome },
      timeout: 5_000,
      stdio: "ignore",
    });
  } catch {
    // fallback below
  }
  const pidPath = join(famulusHome, "daemon.pid");
  if (existsSync(pidPath)) {
    const pid = Number(readFileSync(pidPath, "utf8").trim());
    if (Number.isInteger(pid) && pid > 0) {
      try {
        process.kill(pid, "SIGTERM");
      } catch {
        // already stopped
      }
    }
  }
}

let stagedRepo: string;
let workDir: string;
let t: TestServer;
let h: TestHarness;
let famulusTools: FamulusToolsId;

beforeEach(async () => {
  stagedRepo = stagePluginRepo();
  workDir = mkdtempSync(join(tmpdir(), "pi-famulus-roam-work-"));
  t = await testServer({ plugins: [stagedRepo, TEST_MODEL_PROVIDER] }, context);
  const { thing: devThing } = await t.host.get(OneThing, { kind: ThisDevice.name }, context);
  const thisDevice = (await until(devThing, (id) => id !== "", within("this device seeded", context))) as MachineId;
  ({ h, famulusTools } = await setupHarness(t, stagedRepo, thisDevice, workDir));
});

afterEach(async () => {
  try {
    await h?.close(context);
  } finally {
    try {
      await t?.close(context);
    } finally {
      if (stagedRepo) rmSync(stagedRepo, { recursive: true, force: true });
      if (workDir) rmSync(workDir, { recursive: true, force: true });
    }
  }
});

it("bundles, loads, wraps bash with wait-guard, and executes commands", async () => {
  // 1. Bare sleep >= 10s in bash must be rejected by the famulus bash wrapper
  h.respond([
    fauxAssistantMessage([fauxToolCall("bash", { command: "sleep 30" })], { stopReason: "toolUse" }),
    fauxAssistantMessage([fauxText("Blocked sleep as expected.")]),
  ]);
  assert.equal((await h.ask("Wait 30 seconds in bash.", context)).status, "done");
  const sleepResult = h.results().at(-1)!;
  assert.equal(sleepResult.isError, true);
  assert.match(sleepResult.text, /sleep 30/i);

  // 2. Normal fast bash command executes cleanly (via daemon or fallback to native bash)
  h.respond([
    fauxAssistantMessage([fauxToolCall("bash", { command: "echo famulus-roam-ok" })], { stopReason: "toolUse" }),
    fauxAssistantMessage([fauxText("Done.")]),
  ]);
  assert.equal((await h.ask("Echo ok.", context)).status, "done");
  const echoResult = h.results().at(-1)!;
  assert.equal(echoResult.isError, false, `unexpected error: ${echoResult.text}`);
  assert.match(echoResult.text, /famulus-roam-ok/);
});

it("runs S1 Durable subagent tasks, chains, child comms, foreground-only child bash, and respects switches", async () => {
  // 1. Synchronous parallel subagent task calling contact_supervisor(progress_update) + foreground-only bash check
  h.respond([
    fauxAssistantMessage(
      [
        fauxToolCall("subagent", {
          tasks: [{ agent: "worker", name: "alpha", prompt: "Report progress and run bash." }],
        }),
      ],
      { stopReason: "toolUse" },
    ),
    // Child step 1: progress_update to supervisor
    fauxAssistantMessage(
      [fauxToolCall("contact_supervisor", { reason: "progress_update", message: "checkpoint-1" })],
      { stopReason: "toolUse" },
    ),
    // Child step 2: try background bash (must be rejected inside subagent)
    fauxAssistantMessage(
      [fauxToolCall("bash", { command: "echo child-bg", run_in_background: true })],
      { stopReason: "toolUse" },
    ),
    // Child step 3: foreground bash succeeds
    fauxAssistantMessage(
      [fauxToolCall("bash", { command: "echo child-fg-ok" })],
      { stopReason: "toolUse" },
    ),
    // Child final answer
    fauxAssistantMessage([fauxText("child-alpha-answer")]),
    // Parent final answer
    fauxAssistantMessage([fauxText("Parent received alpha.")]),
  ]);
  assert.equal((await h.ask("Delegate to worker.", context)).status, "done");
  const subResult = h.results().at(-1)!;
  assert.equal(subResult.isError, false, `subagent failed: ${subResult.text}`);
  assert.match(subResult.text, /child-alpha-answer/);

  // 2. Inspect subagent(action: "list") and agent_message(action: "list")
  h.respond([
    fauxAssistantMessage([fauxToolCall("subagent", { action: "list" })], { stopReason: "toolUse" }),
    fauxAssistantMessage([fauxToolCall("agent_message", { action: "list" })], { stopReason: "toolUse" }),
    fauxAssistantMessage([fauxText("Inspected.")]),
  ]);
  assert.equal((await h.ask("List runs and children.", context)).status, "done");
  const [listRunsResult, listChildrenResult] = h.results().slice(-2);
  assert.equal(listRunsResult.isError, false);
  assert.match(listRunsResult.text, /alpha/);
  assert.equal(listChildrenResult.isError, false);
  assert.match(listChildrenResult.text, /alpha/);

  // 3. Sequential chain with {previous} interpolation
  h.respond([
    fauxAssistantMessage(
      [
        fauxToolCall("subagent", {
          chain: [
            { agent: "explorer", label: "first", prompt: "Produce token" },
            { agent: "explorer", label: "second", prompt: "Echo: {previous}" },
          ],
        }),
      ],
      { stopReason: "toolUse" },
    ),
    fauxAssistantMessage([fauxText("STEP1_OK")]),
    fauxAssistantMessage([fauxText("STEP2_SAW_STEP1")]),
    fauxAssistantMessage([fauxText("Chain done.")]),
  ]);
  assert.equal((await h.ask("Run chain.", context)).status, "done");
  const chainResult = h.results().at(-1)!;
  assert.equal(chainResult.isError, false);
  assert.match(chainResult.text, /STEP1_OK/);
  assert.match(chainResult.text, /STEP2_SAW_STEP1/);

  // 4. Switching off `messaging` removes SendMessage / ListSessions while keeping the rest
  const principal = await owner(t, context);
  await t.host.root(
    async (ctx) => {
      const set = await ctx.get(FamulusToolsKind.contract, { workspace: h.workspace, thing: famulusTools });
      await set.switchTool!({ tool: "messaging", on: false }, ctx);
    },
    context,
    { principal },
  );
  const off = (ref: object) => (ref as Reference<typeof FamulusToolsKind.contract>).disabled?.value;
  await h.held(famulusTools, (held) => off(held.ref)?.includes("messaging") === true, within("messaging off", context));

  h.respond([
    fauxAssistantMessage(
      [fauxToolCall("codemode", { code: "return Object.keys(tools).sort();" })],
      { stopReason: "toolUse" },
    ),
    fauxAssistantMessage([fauxText("Listed.")]),
  ]);
  assert.equal((await h.ask("List tools.", context)).status, "done");
  const listed = h.results().at(-1)!.text;
  assert.match(listed, /"bash"/);
  assert.match(listed, /"monitor"/);
  assert.match(listed, /"subagent"/);
  assert.doesNotMatch(listed, /"SendMessage"/);
});

it(
  "runs real daemon end-to-end: background bash, task_list/output/stop, monitor, and cross-session ListSessions/SendMessage",
  { skip: !REAL_MANAGER_BINARY },
  async () => {
    const famulusRoot = mkdtempSync(join(tmpdir(), "pi-famulus-roam-home-"));
    const famulusHome = join(famulusRoot, "manager");
    mkdirSync(join(famulusRoot, "bridge"), { recursive: true, mode: 0o700 });
    mkdirSync(join(famulusRoot, "state"), { recursive: true, mode: 0o700 });
    mkdirSync(famulusHome, { recursive: true, mode: 0o700 });
    writeFileSync(
      join(famulusHome, "config.json"),
      JSON.stringify({
        messaging: {
          localOnly: true,
          name: "roam-test-host",
          sock: join(famulusRoot, "bridge", "client.sock"),
          stateDir: join(famulusRoot, "state"),
          mcpListen: "",
        },
      }),
    );
    const workDir2 = mkdtempSync(join(tmpdir(), "pi-famulus-roam-work2-"));
    const repo2 = stagePluginRepo();
    const prevHome = process.env.PI_FAMULUS_HOME;
    const prevPath = process.env.PI_FAMULUS_MANAGER_PATH;
    process.env.PI_FAMULUS_HOME = famulusHome;
    process.env.PI_FAMULUS_MANAGER_PATH = REAL_MANAGER_BINARY!;

    let daemonServer: TestServer | undefined;
    let h1: TestHarness | undefined;
    let h2: TestHarness | undefined;
    try {
      daemonServer = await testServer({ plugins: [repo2, TEST_MODEL_PROVIDER] }, context);
      const { thing: devThing } = await daemonServer.host.get(OneThing, { kind: ThisDevice.name }, context);
      const thisDevice = (await until(devThing, (id) => id !== "", within("this device seeded", context))) as MachineId;

      ({ h: h1 } = await setupHarness(daemonServer, repo2, thisDevice, workDir2));
      ({ h: h2 } = await setupHarness(daemonServer, repo2, thisDevice, workDir2));

      // 1. Background bash via real Rust daemon
      h1.respond([
        fauxAssistantMessage(
          [fauxToolCall("bash", { command: `${JSON.stringify(process.execPath)} -e "console.log('bg-from-daemon'); setInterval(() => {}, 1000)"`, run_in_background: true })],
          { stopReason: "toolUse" },
        ),
        fauxAssistantMessage([fauxText("Started background task.")]),
      ]);
      assert.equal((await h1.ask("Start bg shell.", context)).status, "done");
      const bgStart = h1.results().at(-1)!;
      assert.equal(bgStart.isError, false, `bg bash failed: ${bgStart.text}`);
      const idMatch = bgStart.text.match(/\b(sh_[a-zA-Z0-9_-]+)\b/);
      assert.ok(idMatch, `expected sh_* task id in: ${bgStart.text}`);
      const taskId = idMatch[1];
      const outFile = join(famulusHome, "sessions", h1.session, "tasks", `${taskId}.output`);
      const deadline = Date.now() + 5_000;
      while (Date.now() < deadline) {
        if (existsSync(outFile) && readFileSync(outFile, "utf8").includes("bg-from-daemon")) break;
        await new Promise((r) => setTimeout(r, 25));
      }

      // 2. task_list -> task_stop -> task_output (after stopping, task_output is allowed and returns captured stdout)
      h1.respond([
        fauxAssistantMessage([fauxToolCall("task_list", {})], { stopReason: "toolUse" }),
        fauxAssistantMessage([fauxToolCall("task_stop", { task_id: taskId })], { stopReason: "toolUse" }),
        fauxAssistantMessage([fauxToolCall("task_output", { task_id: taskId })], { stopReason: "toolUse" }),
        fauxAssistantMessage([fauxText("Managed background task.")]),
      ]);
      assert.equal((await h1.ask("Inspect and stop bg task.", context)).status, "done");
      const [listRes, stopRes, outRes] = h1.results().slice(-3);
      assert.equal(listRes.isError, false, `task_list failed: ${listRes.text}`);
      assert.match(listRes.text, new RegExp(taskId));
      assert.equal(stopRes.isError, false, `task_stop failed: ${stopRes.text}`);
      assert.equal(outRes.isError, false, `task_output failed: ${outRes.text}`);
      assert.match(outRes.text, /bg-from-daemon/);

      // 3. monitor on real daemon
      h1.respond([
        fauxAssistantMessage(
          [fauxToolCall("monitor", { command: "printf MON_EVENT_42\n", description: "emit test line" })],
          { stopReason: "toolUse" },
        ),
        fauxAssistantMessage([fauxText("Monitor started.")]),
      ]);
      assert.equal((await h1.ask("Start monitor.", context)).status, "done");
      const monRes = h1.results().at(-1)!;
      assert.equal(monRes.isError, false, `monitor failed: ${monRes.text}`);
      assert.match(monRes.text, /\bmon_[a-zA-Z0-9_-]+\b/);

      // 4. Cross-session intercom: register h2 via ListSessions, then h1 lists & SendMessage to h2
      h2.respond([
        fauxAssistantMessage([fauxToolCall("ListSessions", {})], { stopReason: "toolUse" }),
        fauxAssistantMessage([fauxText("h2 listed sessions.")]),
      ]);
      assert.equal((await h2.ask("List sessions on h2.", context)).status, "done");
      const h2List = h2.results().at(-1)!;
      assert.equal(h2List.isError, false, `h2 ListSessions failed: ${h2List.text}`);
      assert.match(h2List.text, new RegExp(`pi/${h2.session}`));

      // Prepare h2 to handle the incoming cross-session wake cleanly
      h2.respond([fauxAssistantMessage([fauxText("h2 got message.")])]);

      h1.respond([
        fauxAssistantMessage([fauxToolCall("ListSessions", {})], { stopReason: "toolUse" }),
        fauxAssistantMessage(
          [fauxToolCall("SendMessage", { to: `pi/${h2.session}`, message: "hello-from-h1" })],
          { stopReason: "toolUse" },
        ),
        fauxAssistantMessage([fauxText("Sent cross-session message.")]),
      ]);
      assert.equal((await h1.ask("List sessions and message h2.", context)).status, "done");
      const [h1List, sendRes] = h1.results().slice(-2);
      assert.equal(h1List.isError, false, `h1 ListSessions failed: ${h1List.text}`);
      assert.match(h1List.text, new RegExp(`pi/${h1.session}`));
      assert.match(h1List.text, new RegExp(`pi/${h2.session}`));
      assert.equal(sendRes.isError, false, `SendMessage failed: ${sendRes.text}`);
      assert.match(sendRes.text, /Sent message to/i);

      // 5. @mention web directory remote (FamulusPeers.list) returns h2 for workspace owner and excludes h1
      const me = await owner(daemonServer, context);
      const dirRes = await daemonServer.host.root(
        async (ctx) => {
          const peers = await ctx.get(FamulusPeers, { workspace: h1!.workspace });
          return peers.list({ excludeSession: h1!.session }, ctx);
        },
        context,
        { principal: me },
      );
      const h2Peer = dirRes.peers.find((p) => p.id === `pi/${h2!.session}`);
      assert.ok(h2Peer, `expected pi/${h2.session} in FamulusPeers.list: ${JSON.stringify(dirRes.peers)}`);
      assert.equal(
        dirRes.peers.some((p) => p.id === `pi/${h1!.session}`),
        false,
        "excludeSession must omit self",
      );

      // 6. pi.mentions check + worker expansion for FamulusPeerMention chip
      const availability = await h1.host.root(
        async (ctx) =>
          withTicks(
            await ctx.get(Mentions, { session: h1!.session, conversation: ROOT_CONVERSATION }),
            "send",
          )!.check(
            {
              mentions: [
                {
                  type: FamulusPeerMention.name,
                  subject: { id: h2Peer.id, name: h2Peer.name, harness: h2Peer.harness },
                },
              ],
            },
            ctx,
          ),
        context,
        { principal: me },
      );
      assert.deepEqual(availability, ["readable"]);

      const expanded = await h1.host.root(
        async (ctx) => {
          const exp = await ctx.get(Expansion, {});
          return exp.expand(
            {
              conversation: ROOT_CONVERSATION,
              text: `Ask @${h2Peer.address} to verify.`,
              mentions: [
                {
                  at: 4,
                  end: 4 + 1 + h2Peer.address.length,
                  type: FamulusPeerMention.name,
                  subject: { id: h2Peer.id, name: h2Peer.name, harness: h2Peer.harness },
                  label: h2Peer.address,
                },
              ],
              deadline: (Date.now() + 10_000) as EpochMs,
            },
            ctx,
          );
        },
        context,
        { principal: me },
      );
      assert.equal(expanded.mentions[0]?.mention.outcome, "expanded");
      const expandedText = (expanded.mentions[0]?.content ?? []).map((b) => (b.type === "text" ? b.text : "")).join("\n");
      assert.match(expandedText, new RegExp(h2Peer.id));
      assert.match(expandedText, /SendMessage/);

      // 7. Headless typed @mention resolution in GenerationTask.beforeRequest
      let seenModelText = "";
      h1.respond([
        (reqCtx) => {
          const lastUser = [...reqCtx.messages].reverse().find((m) => m.role === "user");
          seenModelText =
            typeof lastUser?.content === "string"
              ? lastUser.content
              : Array.isArray(lastUser?.content)
                ? lastUser.content.map((c) => (c.type === "text" ? c.text : "")).join("\n")
                : "";
          return fauxAssistantMessage([fauxText("Saw resolved mention.")]);
        },
      ]);
      assert.equal(
        (await h1.ask(`Please coordinate with @${h2Peer.address} on this.`, context)).status,
        "done",
      );
      assert.match(seenModelText, /\[pi-famulus session mentions\]/);
      assert.match(seenModelText, new RegExp(h2Peer.id));
    } finally {
      await h1?.close(context).catch(() => {});
      await h2?.close(context).catch(() => {});
      await daemonServer?.close(context).catch(() => {});
      stopIsolatedDaemon(REAL_MANAGER_BINARY!, famulusHome);
      if (prevHome === undefined) delete process.env.PI_FAMULUS_HOME;
      else process.env.PI_FAMULUS_HOME = prevHome;
      if (prevPath === undefined) delete process.env.PI_FAMULUS_MANAGER_PATH;
      else process.env.PI_FAMULUS_MANAGER_PATH = prevPath;
      rmSync(famulusRoot, { recursive: true, force: true });
      rmSync(workDir2, { recursive: true, force: true });
      rmSync(repo2, { recursive: true, force: true });
    }
  },
);
