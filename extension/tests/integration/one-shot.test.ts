/**
 * One-shot pi (`print` / `json`) does not use the daemon (scale design §5, S1).
 * A real pi session with an offline provider runs this extension and its real
 * ManagerClient, next to a daemon stand-in that counts what reaches it.
 */
import { chmodSync, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createRequire, findPackageJSON } from "node:module";
import net from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";
import {
  createAgentSession,
  DefaultResourceLoader,
  ModelRuntime,
  SessionManager,
  SettingsManager,
  type ProviderConfig,
} from "@earendil-works/pi-coding-agent";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CHILD_BEHAVIOR_GUIDELINES } from "../../src/behavior-guidelines";
import { famulusPaths } from "../../src/config";
import { writeAgentChildRecord } from "../../src/subagent/agent-records";
import famulus from "../../src/index";
import { EXTENSION_VERSION } from "../../src/manager-client";

type RequestContext = Parameters<NonNullable<ProviderConfig["streamSimple"]>>[1];
type Assistant = Extract<RequestContext["messages"][number], { role: "assistant" }>;
type ToolCall = Extract<Assistant["content"][number], { type: "toolCall" }>;
interface FauxExports {
  fauxProvider(): {
    provider: Parameters<ModelRuntime["registerNativeProvider"]>[0];
    getModel(): NonNullable<ReturnType<ModelRuntime["getModel"]>>;
    setResponses(responses: Array<(context: RequestContext) => Assistant>): void;
  };
  fauxAssistantMessage(content: string | ToolCall, options?: { stopReason: "toolUse" }): Assistant;
  fauxToolCall(name: string, args: Record<string, unknown>): ToolCall;
  getCurrentTools(messages: RequestContext["messages"]): Array<{ name: string; description: string }>;
  getCurrentSystemMessage(messages: RequestContext["messages"]): Extract<RequestContext["messages"][number], { role: "system" }>;
  getSystemMessageText(message: Extract<RequestContext["messages"][number], { role: "system" }>): string;
}
const sdkPackage = findPackageJSON("@earendil-works/pi-coding-agent", import.meta.url)!;
const sdkUrl = pathToFileURL(join(dirname(sdkPackage), "dist/index.js")).href;
const aiPackage = findPackageJSON("@earendil-works/pi-ai", sdkUrl)!;
const {
  fauxProvider, fauxAssistantMessage, fauxToolCall, getCurrentTools, getCurrentSystemMessage, getSystemMessageText,
} = createRequire(sdkUrl)(join(dirname(aiPackage), "dist/index.js")) as FauxExports;

interface FakeDaemon {
  connections: number;
  requests: Array<Record<string, unknown>>;
  /** Cut every connection; the daemon keeps listening. */
  drop(): void;
  close(): Promise<void>;
}

/** Answers hello, and `status` when given a reply; every other request fails, so no caller waits on it. */
async function listen(socketPath: string, status?: Record<string, unknown>): Promise<FakeDaemon> {
  const sockets = new Set<net.Socket>();
  const daemon: FakeDaemon = {
    connections: 0,
    requests: [],
    drop: () => {
      for (const socket of sockets) socket.destroy();
      sockets.clear();
    },
    close: () =>
      new Promise((resolve) => {
        for (const socket of sockets) socket.destroy();
        server.close(() => resolve());
      }),
  };
  const server = net.createServer((socket) => {
    daemon.connections++;
    sockets.add(socket);
    let buffer = Buffer.alloc(0);
    socket.on("error", () => {});
    socket.on("data", (data) => {
      buffer = Buffer.concat([buffer, data]);
      while (buffer.length >= 4 && buffer.length >= 4 + buffer.readUInt32BE(0)) {
        const length = buffer.readUInt32BE(0);
        const request = JSON.parse(buffer.subarray(4, 4 + length).toString("utf8")) as Record<string, unknown>;
        buffer = buffer.subarray(4 + length);
        daemon.requests.push(request);
        const payload = Buffer.from(JSON.stringify(
          request.type === "hello"
            ? { id: request.id, ok: true, protocol: 7, version: "fake", pid: process.pid }
            : request.type === "status" && status
              ? { id: request.id, ok: true, ...status }
              : { id: request.id, ok: false, error: { code: "E_INTERNAL", message: "fake daemon" } },
        ));
        const header = Buffer.alloc(4);
        header.writeUInt32BE(payload.length, 0);
        socket.write(Buffer.concat([header, payload]));
      }
    });
  });
  await new Promise<void>((resolve) => server.listen(socketPath, resolve));
  return daemon;
}

let dir: string;
let home: string;
let spawned: string;

beforeEach(() => {
  // Short, so the socket path fits sun_path.
  dir = mkdtempSync(join(tmpdir(), "pf1-"));
  home = mkdtempSync(join(tmpdir(), "pf1h-"));
  // A daemon "binary" that only records that it was started.
  spawned = join(dir, "spawned");
  const binary = join(dir, "daemon.sh");
  writeFileSync(binary, `#!/bin/sh\n: > '${spawned}'\n`);
  chmodSync(binary, 0o755);
  process.env.PI_FAMULUS_HOME = home;
  process.env.PI_FAMULUS_MANAGER_PATH = binary;
});

afterEach(() => {
  delete process.env.PI_FAMULUS_HOME;
  delete process.env.PI_FAMULUS_MANAGER_PATH;
  rmSync(dir, { recursive: true, force: true });
  rmSync(home, { recursive: true, force: true });
});

async function startPi(mode: "tui" | "rpc" | "json" | "print", beforeStart?: (sessionId: string) => void) {
  const settingsManager = SettingsManager.inMemory({ compaction: { enabled: false }, retry: { enabled: false } });
  const faux = fauxProvider();
  const modelRuntime = await ModelRuntime.create({
    authPath: join(dir, "auth.json"),
    modelsPath: null,
    modelsStorePath: join(dir, "models-cache.json"),
    refreshOnCreate: false,
    allowModelNetwork: false,
  });
  modelRuntime.registerNativeProvider(faux.provider);
  await modelRuntime.setRuntimeApiKey(faux.provider.id, "offline-faux-key");
  const loader = new DefaultResourceLoader({
    cwd: dir,
    agentDir: join(dir, "agent"),
    settingsManager,
    noExtensions: true,
    noSkills: true,
    noThemes: true,
    noPromptTemplates: true,
    noContextFiles: true,
    extensionFactories: [famulus],
  });
  await loader.reload();
  const { session } = await createAgentSession({
    cwd: dir,
    agentDir: join(dir, "agent"),
    model: faux.getModel(),
    modelRuntime,
    resourceLoader: loader,
    sessionManager: SessionManager.inMemory(dir),
    settingsManager,
  });
  const errors: string[] = [];
  beforeStart?.(session.sessionManager.getSessionId());
  await session.bindExtensions({ mode, onError: (error) => errors.push(error.error) });
  const stop = async () => {
    await session.extensionRunner.emit({ type: "session_shutdown", reason: "quit" });
    session.dispose();
  };
  return { session, faux, errors, stop };
}

const call = (name: string, args: Record<string, unknown>) => () =>
  fauxAssistantMessage(fauxToolCall(name, args), { stopReason: "toolUse" });
const say = (text: string) => () => fauxAssistantMessage(text);

function toolResults(messages: readonly unknown[]) {
  return (messages as Array<{ role: string; toolName?: string; content: Array<{ text?: string }> }>)
    .filter((message) => message.role === "toolResult")
    .map((message) => ({ tool: message.toolName, text: message.content.map((part) => part.text ?? "").join("\n") }));
}

describe.skipIf(process.platform === "win32")("one-shot pi and the daemon", () => {
  it.each(["print", "json"] as const)("%s mode sends nothing to a listening daemon (S1)", async (mode) => {
    const daemon = await listen(famulusPaths(home).socket);
    const pi = await startPi(mode);
    const offered: Array<{ name: string; description: string }> = [];
    let childPrompt = "";
    try {
      pi.faux.setResponses([
        (context) => {
          offered.push(...getCurrentTools(context.messages));
          return call("bash", { command: "echo parent-shell" })();
        },
        call("task_start", { command: "echo never" }),
        call("monitor", { command: "echo never", description: "never" }),
        call("task_list", {}),
        call("subagent", { async: true, tasks: [{ prompt: "run the child job", name: "kid" }] }),
        // The child's two requests: it blocks the parent's subagent call.
        (context) => {
          childPrompt = getSystemMessageText(getCurrentSystemMessage(context.messages));
          return call("bash", { command: "echo child-shell" })();
        },
        say("child final answer"),
        say("parent done"),
      ]);
      await pi.session.prompt("go");
      const results = toolResults(pi.session.messages);
      await pi.stop();

      expect({ connections: daemon.connections, requests: daemon.requests.map((r) => r.type) })
        .toEqual({ connections: 0, requests: [] });
      expect(existsSync(spawned)).toBe(false);
      // Nothing under the home but the stand-in's socket: no session directory, records or logs.
      expect(readdirSync(home, { recursive: true })).toEqual(["manager.sock"]);
      expect(pi.errors).toEqual([]);
      const names = offered.map((tool) => tool.name);
      expect(names).toEqual(expect.arrayContaining(["bash", "subagent"]));
      for (const hidden of ["task_start", "monitor", "task_list", "task_output", "task_stop", "agent_message", "SendMessage", "ListSessions"]) {
        expect(names).not.toContain(hidden);
      }
      const described = (name: string) => offered.find((tool) => tool.name === name)!.description;
      expect(described("bash")).not.toContain("continues in the background");
      expect(described("subagent")).toContain("returns only when every subagent has finished");
      expect(described("subagent")).not.toContain("pi-famulus-wake");
      expect(results.map((r) => r.tool)).toEqual(["bash", "task_start", "monitor", "task_list", "subagent"]);
      expect(results[0].text).toContain("parent-shell");
      expect(results[1].text).toContain("not found");
      expect(results[2].text).toContain("not found");
      expect(results[3].text).toContain("not found");
      expect(results[4].text).toContain("child final answer");
      expect(results[4].text).toContain("1/1 subagents completed");
      expect(childPrompt).toContain(CHILD_BEHAVIOR_GUIDELINES);
    } finally {
      await daemon.close();
    }
  });

  /** A record long past its retention, which a connected session trims. */
  const seedExpired = (sessionId: string, childId: string) =>
    writeAgentChildRecord(home, {
      v: 1, kind: "agent", child_id: childId, run_id: `run_${childId}`, session_id: sessionId, name: childId,
      agent: "worker", status: "completed", started_at: 1, ended_at: 2,
    });

  it.each(["print", "json"] as const)("%s mode writes no owner marker and trims no record", async (mode) => {
    const daemon = await listen(famulusPaths(home).socket, { warm_agents: [] });
    let sessionId = "";
    const pi = await startPi(mode, (id) => seedExpired((sessionId = id), "ch_old"));
    try {
      pi.faux.setResponses([say("done")]);
      await pi.session.prompt("go");
    } finally {
      await pi.stop();
      await daemon.close();
    }
    expect(daemon.requests).toEqual([]);
    expect(readdirSync(join(home, "sessions", sessionId), { recursive: true }).sort())
      .toEqual(["agents", join("agents", "ch_old.json")]);
  });

  it.each([
    ["lists the live children", { warm_agents: ["ch_warm"] }, ["ch_warm.json"]],
    ["omits warm_agents, as an older daemon does", {}, ["ch_old.json", "ch_warm.json"]],
  ])("trims on registering when the daemon's status %s", async (_label, status, left) => {
    const daemon = await listen(famulusPaths(home).socket, status);
    let sessionId = "";
    const pi = await startPi("tui", (id) => {
      sessionId = id;
      seedExpired(id, "ch_old");
      seedExpired(id, "ch_warm");
    });
    const agents = () => readdirSync(join(home, "sessions", sessionId, "agents")).sort();
    try {
      await vi.waitFor(() => expect(daemon.requests.map((request) => request.type)).toContain("status"));
      await vi.waitFor(() => expect(agents()).toEqual(left));
      expect(daemon.requests.find((request) => request.type === "status")).toMatchObject({ include_sessions: false });
    } finally {
      await pi.stop();
      await daemon.close();
    }
  });

  it("gives local bash the session variables a daemon-run command gets", async () => {
    const pi = await startPi("print");
    try {
      const echo = 'echo "$PI_SESSION_ID|$PI_PROVIDER|$PI_MODEL|$PI_REASONING_LEVEL|${PI_SESSION_FILE-unset}"';
      pi.faux.setResponses([call("bash", { command: echo }), say("done")]);
      await pi.session.prompt("go");
      const { provider, id } = pi.faux.getModel();
      expect(toolResults(pi.session.messages)[0].text.trim()).toBe(
        // An in-memory session has no file: set, and empty.
        `${pi.session.sessionManager.getSessionId()}|${provider}|${id}|${pi.session.thinkingLevel}|`,
      );
    } finally {
      await pi.stop();
    }
  });

  it("starts no daemon when none is listening", async () => {
    const pi = await startPi("print");
    try {
      pi.faux.setResponses([call("bash", { command: "echo alone" }), say("done")]);
      await pi.session.prompt("go");
      expect(toolResults(pi.session.messages)[0].text).toContain("alone");
    } finally {
      await pi.stop();
    }
    expect(existsSync(spawned)).toBe(false);
    expect(readdirSync(home)).toEqual([]);
  });

  it.each(["tui", "rpc"] as const)("%s mode connects and registers the session", async (mode) => {
    const daemon = await listen(famulusPaths(home).socket);
    const pi = await startPi(mode);
    try {
      await vi.waitFor(() => expect(daemon.requests.length).toBeGreaterThan(0));
      expect(daemon.connections).toBe(1);
      expect(daemon.requests[0]).toMatchObject({
        type: "hello",
        role: "parent",
        session_id: pi.session.sessionManager.getSessionId(),
      });
      expect(pi.session.getActiveToolNames()).toEqual(
        expect.arrayContaining(["task_start", "monitor", "agent_message", "SendMessage", "ListSessions"]),
      );
    } finally {
      await pi.stop();
      await daemon.close();
    }
  });

  it.each(["tui", "rpc"] as const)("%s mode marks the session's owner until it ends", async (mode) => {
    const daemon = await listen(famulusPaths(home).socket);
    const pi = await startPi(mode);
    const path = join(home, "sessions", pi.session.sessionManager.getSessionId(), "owner.json");
    const marker = () => JSON.parse(readFileSync(path, "utf8")) as Record<string, unknown>;
    try {
      await vi.waitFor(() => expect(existsSync(path)).toBe(true));
      const written = marker();
      expect(written).toEqual({ pid: process.pid, started_at: expect.any(Number), extension_version: EXTENSION_VERSION });
      expect(Math.abs((written.started_at as number) - (Date.now() - process.uptime() * 1000))).toBeLessThan(2_000);

      // Registered again after a lost connection: the marker is written again.
      rmSync(path);
      daemon.drop();
      await vi.waitFor(() => expect(existsSync(path)).toBe(true), { timeout: 4_000 });
      expect(marker()).toEqual(written);
      expect(daemon.requests.filter((request) => request.type === "hello")).toHaveLength(2);
    } finally {
      await pi.stop();
      await daemon.close();
    }
    expect(existsSync(path)).toBe(false);
    expect(readdirSync(dirname(path))).not.toContainEqual(expect.stringContaining("owner.json"));
  });

  it("removes the marker when a detaching session ends", async () => {
    const daemon = await listen(famulusPaths(home).socket);
    process.env.PI_FAMULUS_DETACH_ON_SHUTDOWN = "1";
    const pi = await startPi("rpc");
    const path = join(home, "sessions", pi.session.sessionManager.getSessionId(), "owner.json");
    try {
      await vi.waitFor(() => expect(existsSync(path)).toBe(true));
    } finally {
      await pi.stop();
      delete process.env.PI_FAMULUS_DETACH_ON_SHUTDOWN;
      await daemon.close();
    }
    expect(daemon.requests.map((request) => request.type)).not.toContain("shutdown_session");
    expect(existsSync(path)).toBe(false);
  });

  it("leaves a marker that names another process", async () => {
    const daemon = await listen(famulusPaths(home).socket);
    const pi = await startPi("tui");
    const path = join(home, "sessions", pi.session.sessionManager.getSessionId(), "owner.json");
    const other = JSON.stringify({ pid: process.pid + 1, started_at: 1, extension_version: "0" });
    try {
      await vi.waitFor(() => expect(existsSync(path)).toBe(true));
      writeFileSync(path, other);
    } finally {
      await pi.stop();
      await daemon.close();
    }
    expect(readFileSync(path, "utf8")).toBe(other);
  });

  it("leaves a hosted child connecting as a child", async () => {
    const daemon = await listen(famulusPaths(home).socket);
    process.env.PI_FAMULUS_CHILD_ID = "ch_oneshot";
    process.env.PI_FAMULUS_CHILD_TOKEN = "test-token";
    const pi = await startPi("rpc");
    try {
      await vi.waitFor(() => expect(daemon.requests.length).toBeGreaterThan(0));
      expect(daemon.requests[0]).toMatchObject({ type: "hello", role: "child", child_id: "ch_oneshot" });
      // The daemon files a child's connection under its parent's session, whose marker is not the child's.
      expect(existsSync(join(home, "sessions"))).toBe(false);
    } finally {
      delete process.env.PI_FAMULUS_CHILD_ID;
      delete process.env.PI_FAMULUS_CHILD_TOKEN;
      await pi.stop();
      await daemon.close();
    }
  });
});
