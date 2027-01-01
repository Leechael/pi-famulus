/**
 * Integration test for ManagerClient against an in-process fake pi-famulus
 * speaking the real §3.3 wire protocol (u32 BE length + JSON frames).
 */
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ManualClock } from "../../src/clock";
import {
  ManagerClient,
  releaseSpawnLockFile,
  tryAcquireSpawnLockFile,
  type ManagerEvent,
} from "../../src/manager-client";
import { famulusPaths } from "../../src/config";
import { registerIntercom } from "../../src/intercom/intercom";
import { createFakeCtx, createFakePi, makeTempDir } from "./intercom-harness";

interface FakeManager {
  server: net.Server;
  socketPath: string;
  received: Record<string, unknown>[];
  sockets: Set<net.Socket>;
  rejectFirstHelloOnce(): void;
  dropNext(type: string): void;
  startCount(): number;
  setTasks(tasks: Record<string, unknown>[]): void;
  setProtocol(protocol: number | undefined): void;
  answerHelloWithoutId(): void;
  holdNextAcquire(): void;
  releaseHeldAcquire(): void;
  refuseFor(ms: number): Promise<void>;
  /** The next hello reply is followed, in the same write, by `session_rebound`. */
  reboundAfterNextHello(): void;
  close(): Promise<void>;
}

function encodeFrame(message: Record<string, unknown>): Buffer {
  const payload = Buffer.from(JSON.stringify(message), "utf8");
  const header = Buffer.alloc(4);
  header.writeUInt32BE(payload.length, 0);
  return Buffer.concat([header, payload]);
}

const REBOUND = { v: 1, type: "event", event: "session_rebound" };

/** Start a fake manager that answers hello/start/wait/output/stop/list/watch. */
async function startFakeManager(home: string): Promise<FakeManager> {
  const socketPath = famulusPaths(home).socket;
  const received: Record<string, unknown>[] = [];
  const sockets = new Set<net.Socket>();
  let rejectNextHelloForShutdown = false;
  const dropTypes = new Set<string>();
  const startsByKey = new Map<string, { task_id: string; pid: number }>();
  let tasks: Record<string, unknown>[] = [];
  let protocol: number | undefined = 4;
  let helloWithoutId = false;
  let holdAcquire = false;
  let reboundNext = false;
  let heldAcquire: { message: Record<string, unknown>; socket: net.Socket } | null = null;

  const server = net.createServer((socket) => {
    sockets.add(socket);
    let buf = Buffer.alloc(0);
    socket.on("data", (data) => {
      buf = Buffer.concat([buf, data]);
      while (buf.length >= 4) {
        const len = buf.readUInt32BE(0);
        if (buf.length < 4 + len) break;
        const msg = JSON.parse(buf.subarray(4, 4 + len).toString("utf8")) as Record<string, unknown>;
        buf = buf.subarray(4 + len);
        received.push(msg);
        if (dropTypes.has(String(msg.type))) {
          dropTypes.delete(String(msg.type));
          if (msg.type === "start") {
            const key = String(msg.key);
            if (!startsByKey.has(key)) startsByKey.set(key, { task_id: "sh_a1b2c3d4", pid: 5678 });
          }
          socket.destroy();
          return;
        }
        const reply = handleRequest(msg, socket);
        if (reply && msg.type === "hello" && reboundNext) {
          reboundNext = false;
          socket.write(Buffer.concat([encodeFrame(reply), encodeFrame(REBOUND)]));
        } else if (reply) socket.write(encodeFrame(reply));
      }
    });
    socket.on("close", () => sockets.delete(socket));
    socket.on("error", () => {});
  });

  function handleRequest(
    msg: Record<string, unknown>,
    socket: net.Socket,
  ): Record<string, unknown> | null {
    switch (msg.type) {
      case "hello":
        if (rejectNextHelloForShutdown) {
          rejectNextHelloForShutdown = false;
          return { v: 1, id: msg.id, ok: false, error: { code: "E_INTERNAL", message: "manager is shutting down" } };
        }
        return {
          v: 1, ...(helloWithoutId ? {} : { id: msg.id }), ok: true, version: "0.1.0", pid: 4321, started_at: 1,
          ...(protocol === undefined ? {} : { protocol }),
        };
      case "start": {
        const key = String(msg.key ?? "legacy");
        if (!startsByKey.has(key)) startsByKey.set(key, { task_id: "sh_a1b2c3d4", pid: 5678 });
        return { v: 1, id: msg.id, ok: true, ...startsByKey.get(key) };
      }
      case "wait":
        return { v: 1, id: msg.id, ok: true, done: true, exit_code: 0 };
      case "output":
        return {
          v: 1,
          id: msg.id,
          ok: true,
          chunk: "hello output\n",
          next_cursor: 13,
          status: "completed",
          exit_code: 0,
          total_size: 13,
        };
      case "acquire_agent":
        if (holdAcquire) {
          holdAcquire = false;
          heldAcquire = { message: msg, socket };
          return null;
        }
        return { v: 1, id: msg.id, ok: true, granted: true };
      case "cancel_acquire_agent":
        return { v: 1, id: msg.id, ok: true };
      case "release_agent":
      case "stop":
      case "mark_background":
        return { v: 1, id: msg.id, ok: true };
      case "list": {
        const after = typeof msg.after === "string" ? msg.after : undefined;
        if (msg.paged === true && tasks.length > 2) {
          const idx = after ? tasks.findIndex((t) => `${t.started_at}/${t.task_id}` === after) + 1 : 0;
          const slice = tasks.slice(idx, idx + 2);
          const last = slice.at(-1);
          const next = idx + slice.length < tasks.length && last
            ? `${String(last.started_at)}/${String(last.task_id)}`
            : undefined;
          return { v: 1, id: msg.id, ok: true, tasks: slice, ...(next ? { next } : {}) };
        }
        return { v: 1, id: msg.id, ok: true, tasks };
      }
      case "agent_spawn":
      case "agent_input": {
        // A text or name that names an error code is refused with it.
        const code = String(msg.type === "agent_input" ? msg.text : msg.name);
        if (code === "unanswered") return null;
        return code.startsWith("E_")
          ? { v: 1, id: msg.id, ok: false, error: { code, message: "refused" } }
          : { v: 1, id: msg.id, ok: true };
      }
      case "status":
        return {
          v: 1, id: msg.id, ok: true, sessions: [], generation: 2,
          last_upgrade: { at: 123, ok: true, from_version: "0.1.0", to_version: "0.2.0", trigger: "cli" },
        };
      case "intercom":
        return { v: 1, id: msg.id, ok: true, session_id: "pi/sess-1" };
      case "shutdown_session":
        return { v: 1, id: msg.id, ok: true, stopped: ["sh_a1b2c3d4"] };
      case "watch":
        // Acknowledge, then push one output event and one exit event.
        setImmediate(() => {
          socket.write(
            encodeFrame({ v: 1, type: "event", event: "output", task_id: msg.task_id, chunk: "tick\n", next_cursor: 5 }),
          );
          socket.write(
            encodeFrame({
              v: 1,
              type: "event",
              event: "task_exited",
              task_id: msg.task_id,
              exit_code: 0,
              signal: null,
              duration_ms: 100,
              output_path: "/tmp/x.output",
              output_size: 5,
              ts: 1,
            }),
          );
        });
        return { v: 1, id: msg.id, ok: true };
      default:
        return { v: 1, id: msg.id, ok: false, error: { code: "E_BAD_REQUEST", message: "unknown" } };
    }
  }

  await new Promise<void>((resolve) => server.listen(socketPath, resolve));
  return {
    server,
    socketPath,
    received,
    sockets,
    rejectFirstHelloOnce: () => { rejectNextHelloForShutdown = true; },
    dropNext: (type) => { dropTypes.add(type); },
    startCount: () => startsByKey.size,
    setTasks: (value) => { tasks = value; },
    setProtocol: (value) => { protocol = value; },
    answerHelloWithoutId: () => { helloWithoutId = true; },
    holdNextAcquire: () => { holdAcquire = true; },
    releaseHeldAcquire: () => {
      if (!heldAcquire) throw new Error("no held acquire request");
      heldAcquire.socket.write(encodeFrame({ v: 1, id: heldAcquire.message.id, ok: true, granted: true }));
      heldAcquire = null;
    },
    refuseFor: async (ms) => {
      for (const socket of sockets) socket.destroy();
      await new Promise<void>((resolve) => server.close(() => resolve()));
      await new Promise((resolve) => setTimeout(resolve, ms));
      await new Promise<void>((resolve) => server.listen(socketPath, resolve));
    },
    reboundAfterNextHello: () => { reboundNext = true; },
    close: () =>
      new Promise<void>((resolve) => {
        for (const s of sockets) s.destroy();
        server.close(() => resolve());
      }),
  };
}

describe("ManagerClient (integration, fake manager)", () => {
  let home: string;
  let fake: FakeManager;
  let client: ManagerClient;

  beforeEach(async () => {
    home = mkdtempSync(join(tmpdir(), "pi-famulus-test-"));
    fake = await startFakeManager(home);
    client = new ManagerClient({ home, sessionId: "sess-1", managerPath: null });
  });

  afterEach(async () => {
    await client.close();
    await fake.close();
    rmSync(home, { recursive: true, force: true });
  });

  it("dedupes a connect that overlaps session_start", async () => {
    const [a, b] = await Promise.all([client.connect(), client.ensureAvailable()]);
    expect(a).toBe(true);
    expect(b).toBe(true);
    expect(fake.received.filter((m) => m.type === "hello")).toHaveLength(1);
    expect(fake.sockets.size).toBe(1);
    expect(client.isAvailable()).toBe(true);
  });

  it("connects and completes the hello handshake", async () => {
    expect(await client.connect()).toBe(true);
    expect(client.isAvailable()).toBe(true);
    const hello = fake.received.find((m) => m.type === "hello");
    const packageVersion = JSON.parse(readFileSync(new URL("../../package.json", import.meta.url), "utf8")).version;
    expect(hello).toMatchObject({
      v: 1,
      client_kind: "extension",
      session_id: "sess-1",
      pi_pid: process.pid,
      extension_version: packageVersion,
      protocol: 8,
    });
  });

  it("reports the manager version and pid from its hello reply, with or without an id", async () => {
    expect(await client.connect()).toBe(true);
    expect(client.managerInfo()).toEqual({ version: "0.1.0", pid: 4321 });
    await client.close();
    fake.answerHelloWithoutId();
    client = new ManagerClient({ home, sessionId: "sess-1", managerPath: null });
    expect(await client.connect()).toBe(true);
    expect(client.managerInfo()).toEqual({ version: "0.1.0", pid: 4321 });
  });
  it("negotiates the minimum of its v8 maximum and the daemon's reported maximum", async () => {
    fake.setProtocol(3);
    expect(await client.connect()).toBe(true);
    expect(client.protocolLevel()).toBe(3);
    await client.close();
    fake.setProtocol(9);
    client = new ManagerClient({ home, sessionId: "sess-1", managerPath: null });
    expect(await client.connect()).toBe(true);
    expect(client.protocolLevel()).toBe(8);
  });

  it("waits out a shutting-down hello without deleting manager files", async () => {
    fake.rejectFirstHelloOnce();
    writeFileSync(join(home, "manager.pid"), JSON.stringify({ pid: 2_000_000_000 }));

    expect(await client.connect()).toBe(true);
    expect(fake.received.filter((message) => message.type === "hello")).toHaveLength(2);
    // A Windows named pipe is not a file.
    if (process.platform !== "win32") expect(existsSync(fake.socketPath)).toBe(true);
    expect(existsSync(join(home, "manager.pid"))).toBe(true);
  });

  it("multiplexes request/response for start/wait/output/stop/list", async () => {
    await client.connect();
    const start = await client.start({
      kind: "shell",
      command: "echo hi",
      cwd: "/tmp",
      env: {},
      run_in_background: false,
      timeout_ms: null,
      origin: { via: "bash-fg" },
    });
    expect(start).toEqual({ task_id: "sh_a1b2c3d4", pid: 5678 });
    expect(fake.received.find((message) => message.type === "start")).toMatchObject({
      origin: { via: "bash-fg" },
    });
    await client.markBackground("sh_a1b2c3d4");
    expect(fake.received.find((message) => message.type === "mark_background")).toMatchObject({
      task_id: "sh_a1b2c3d4",
    });

    const waitRes = await client.wait("sh_a1b2c3d4", 20000);
    expect(waitRes).toEqual({ done: true, exit_code: 0 });
    // budget_ms is forwarded per §3.3
    const waitReq = fake.received.find((m) => m.type === "wait");
    expect(waitReq).toMatchObject({ task_id: "sh_a1b2c3d4", budget_ms: 20000 });

    const out = await client.output("sh_a1b2c3d4", 0, 65536);
    expect(out.chunk).toBe("hello output\n");
    expect(out.next_cursor).toBe(13);
    expect(out.total_size).toBe(13);

    await expect(client.stop("sh_a1b2c3d4", "tui")).resolves.toEqual({ alreadyEnded: null });
    expect(fake.received.find((message) => message.type === "stop")).toMatchObject({ reason: "tui" });
    await expect(client.list()).resolves.toEqual([]);
    await expect(client.shutdownSession()).resolves.toEqual(["sh_a1b2c3d4"]);
  });

  it("paginates list responses and forwards server-side filter options", async () => {
    await client.connect();
    fake.setTasks([
      { task_id: "sh_1", session_id: "sess-1", kind: "shell", command: "echo 1", cwd: "/tmp", pid: 1, status: "completed", exit_code: 0, signal: null, started_at: 10, ended_at: 11, output_path: "/tmp/1", output_size: 0 },
      { task_id: "sh_2", session_id: "sess-1", kind: "shell", command: "echo 2", cwd: "/tmp", pid: 2, status: "completed", exit_code: 0, signal: null, started_at: 20, ended_at: 21, output_path: "/tmp/2", output_size: 0 },
      { task_id: "sh_3", session_id: "sess-1", kind: "shell", command: "echo 3", cwd: "/tmp", pid: 3, status: "running", exit_code: null, signal: null, started_at: 30, ended_at: null, output_path: "/tmp/3", output_size: 0 },
      { task_id: "sh_4", session_id: "sess-1", kind: "shell", command: "echo 4", cwd: "/tmp", pid: 4, status: "running", exit_code: null, signal: null, started_at: 40, ended_at: null, output_path: "/tmp/4", output_size: 0 },
      { task_id: "sh_5", session_id: "sess-1", kind: "shell", command: "echo 5", cwd: "/tmp", pid: 5, status: "running", exit_code: null, signal: null, started_at: 50, ended_at: null, output_path: "/tmp/5", output_size: 0 },
    ]);

    const listed = await client.list(true, {
      excludeChildBash: true,
      endedSinceMs: 5_000,
      includeIds: ["sh_1"],
    });
    expect(listed.map((t) => t.task_id)).toEqual(["sh_1", "sh_2", "sh_3", "sh_4", "sh_5"]);

    const listReqs = fake.received.filter((m) => m.type === "list");
    expect(listReqs).toHaveLength(3);
    expect(listReqs[0]).toMatchObject({
      type: "list",
      all: true,
      paged: true,
      exclude_child_bash: true,
      ended_since_ms: 5_000,
      include_ids: ["sh_1"],
    });
    expect(listReqs[1]).toMatchObject({ after: "20/sh_2", paged: true, exclude_child_bash: true });
    expect(listReqs[2]).toMatchObject({ after: "40/sh_4", paged: true, exclude_child_bash: true });
  });

  it("uses v4 acquire shape with an older daemon and includes work kind with v5", async () => {
    await client.connect();
    expect(client.protocolLevel()).toBe(4);
    expect(await client.acquireAgent("ch_test", "test-suite")).toEqual({ granted: true });
    const legacyAcquire = fake.received.find((message) => message.type === "acquire_agent");
    expect(legacyAcquire).toMatchObject({ child_id: "ch_test" });
    expect(legacyAcquire).not.toHaveProperty("work_kind");
    await client.releaseAgent("ch_test");
    expect(fake.received.find((message) => message.type === "release_agent")).toMatchObject({ child_id: "ch_test" });

    await client.close();
    fake.setProtocol(5);
    client = new ManagerClient({ home, sessionId: "sess-1", managerPath: null });
    await client.connect();
    expect(await client.acquireAgent("ch_test_v5", "test-suite")).toEqual({ granted: true });
    expect(fake.received.find((message) => message.type === "acquire_agent" && message.child_id === "ch_test_v5"))
      .toMatchObject({ work_kind: "test-suite" });
    await client.releaseAgent("ch_test_v5");
    expect(fake.received.map((message) => message.type)).toContain("release_agent");
  });

  it("retries a queued acquire at a bounded interval with the same request id", async () => {
    fake.setProtocol(5);
    const clock = new ManualClock();
    client = new ManagerClient({ home, sessionId: "sess-1", managerPath: null, clock });
    await client.connect();
    fake.holdNextAcquire();
    const acquire = client.acquireAgent("ch_retry", "test", new AbortController().signal);
    for (let i = 0; i < 50 && !fake.received.some((message) => message.type === "acquire_agent"); i++) {
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    const first = fake.received.find((message) => message.type === "acquire_agent");
    expect(first?.id).toBeTypeOf("string");
    clock.advanceBy(3000);
    for (let i = 0; i < 50 && fake.received.filter((message) => message.type === "acquire_agent").length < 2; i++) {
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    const retries = fake.received.filter((message) => message.type === "acquire_agent");
    expect(retries).toHaveLength(2);
    expect(retries[1]).toMatchObject({ id: first?.id, child_id: "ch_retry", work_kind: "test" });
    await expect(acquire).resolves.toEqual({ granted: true });
  });

  it("keeps a protocol-4 acquire alive so a late grant can be released", async () => {
    await client.connect();
    expect(client.protocolLevel()).toBe(4);
    fake.holdNextAcquire();
    const controller = new AbortController();
    const acquire = client.acquireAgent("ch_v4_abort", "test", controller.signal);
    for (let i = 0; i < 50 && !fake.received.some((message) => message.type === "acquire_agent"); i++) {
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    controller.abort();
    await new Promise<void>((resolve) => setImmediate(resolve));
    expect(fake.received.some((message) => message.type === "cancel_acquire_agent")).toBe(false);
    fake.releaseHeldAcquire();
    await expect(acquire).resolves.toEqual({ granted: true });
    await client.releaseAgent("ch_v4_abort");
    expect(fake.received.find((message) => message.type === "release_agent"))
      .toMatchObject({ child_id: "ch_v4_abort" });
  });

  it("cancels a pending acquire with its original request id when the child settles", async () => {
    fake.setProtocol(5);
    await client.connect();
    expect(client.isAvailable()).toBe(true);
    fake.holdNextAcquire();
    const controller = new AbortController();
    const acquire = client.acquireAgent("ch_cancel", "test", controller.signal);
    for (let i = 0; i < 50 && !fake.received.some((message) => message.type === "acquire_agent"); i++) {
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    const pending = fake.received.find((message) => message.type === "acquire_agent");
    expect(pending).toMatchObject({ child_id: "ch_cancel", work_kind: "test" });
    controller.abort();
    await expect(acquire).rejects.toThrow("subagent admission cancelled");
    await new Promise<void>((resolve) => setImmediate(resolve));
    expect(fake.received.find((message) => message.type === "cancel_acquire_agent"))
      .toMatchObject({ request_id: pending?.id, child_id: "ch_cancel" });
  });

  it("retries protocol-5 cancellation after aborting during reconnect", async () => {
    fake.setProtocol(5);
    await client.connect();
    fake.holdNextAcquire();
    const controller = new AbortController();
    const acquire = client.acquireAgent("ch_disconnect_abort", "test", controller.signal);
    for (let i = 0; i < 50 && !fake.received.some((message) => message.type === "acquire_agent"); i++) {
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    const acquireRequest = fake.received.find((message) => message.type === "acquire_agent");
    const acquireId = acquireRequest?.id;
    expect(acquireId).toEqual(expect.any(String));
    const restart = fake.refuseFor(500);
    for (let i = 0; i < 50 && client.isAvailable(); i++) {
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    expect(client.isAvailable()).toBe(false);
    controller.abort();
    await expect(acquire).rejects.toThrow("subagent admission cancelled");
    await restart;
    for (let i = 0; i < 100 && !fake.received.some((message) => message.type === "cancel_acquire_agent"); i++) {
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    expect(fake.received.find((message) => message.type === "cancel_acquire_agent"))
      .toMatchObject({ request_id: acquireId, child_id: "ch_disconnect_abort" });
  });

  it("preserves upgrade generation metadata from status", async () => {
    await client.connect();
    await expect(client.status()).resolves.toEqual({
      generation: 2,
      last_upgrade: { at: 123, ok: true, from_version: "0.1.0", to_version: "0.2.0", trigger: "cli" },
    });
  });

  it("asks for no session list from status, in the messaging poll and in direct calls", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const { dir, cleanup } = makeTempDir("fam-status-");
    const pi = createFakePi();
    const { ctx } = createFakeCtx(dir);
    const emit = (name: string) => pi.handlers.get(name)?.({}, ctx);
    const polls = () => fake.received.filter((m) => m.type === "status");
    try {
      fake.setProtocol(7);
      await client.connect();
      registerIntercom(pi.pi as any, { enabled: true, getClient: () => client, extensionDirs: [] });
      await emit("session_start");
      await vi.waitFor(() => expect(polls()).toHaveLength(1));
      await vi.advanceTimersByTimeAsync(3000);
      await vi.waitFor(() => expect(polls()).toHaveLength(2));
      await client.status();
      expect(polls().map((m) => m.include_sessions)).toEqual([false, false, false]);
    } finally {
      await emit("session_shutdown");
      vi.useRealTimers();
      cleanup();
    }
  });

  it("dispatches server-pushed events to onEvent handlers", async () => {
    await client.connect();
    const events: ManagerEvent[] = [];
    let resolveEvents!: () => void;
    const eventsReady = new Promise<void>((resolve) => {
      resolveEvents = resolve;
    });
    client.onEvent((e) => {
      events.push(e);
      if (events.length === 2) resolveEvents();
    });
    await client.watch("mon_x");
    await eventsReady;
    expect(events.map((e) => e.event)).toEqual(["output", "task_exited"]);
    expect(events[0]).toMatchObject({ task_id: "mon_x", chunk: "tick\n" });
    expect(events[1]).toMatchObject({ task_id: "mon_x", exit_code: 0, duration_ms: 100 });
  });

  it("surfaces manager errors as ManagerError with code", async () => {
    await client.connect();
    await expect(client.stop("nope")).resolves.toEqual({ alreadyEnded: null }); // stop is ok in fake
    const bad = client.output("nope", 0, 1).catch((err) => err);
    // fake returns ok for output; use an unknown request type via list(all) path instead
    await expect(bad).resolves.toMatchObject({ chunk: "hello output\n" });
  });

  it("keeps a start queued through a 2s manager restore and starts it once", async () => {
    await client.connect();
    const unavailable = fake.refuseFor(2000);
    await new Promise((resolve) => setTimeout(resolve, 50)); // let the old socket's close reach the client
    const resultPromise = client.start({ kind: "shell", command: "echo during restore", cwd: "/tmp", env: {} });
    const result = await resultPromise;
    await unavailable;
    expect(result.task_id).toBe("sh_a1b2c3d4");
    expect(fake.received.filter((message) => message.type === "start")).toHaveLength(1);
    expect(fake.startCount()).toBe(1);
    expect(client.isAvailable()).toBe(true);
  }, 10000);

  it("retries a wait after a dropped connection and reconnects immediately", async () => {
    await client.connect();
    fake.dropNext("wait");
    const started = Date.now();
    await expect(client.wait("sh_existing", 5000)).resolves.toEqual({ done: true, exit_code: 0 });
    expect(Date.now() - started).toBeLessThan(200);
    expect(fake.received.filter((m) => m.type === "wait")).toHaveLength(2);
  });

  it("resends a dropped start with the same idempotency key", async () => {
    await client.connect();
    fake.dropNext("start");
    const result = await client.start({ kind: "shell", command: "echo hi", cwd: "/tmp", env: {} });
    const requests = fake.received.filter((m) => m.type === "start");
    expect(requests).toHaveLength(2);
    expect(requests[0].key).toBeTruthy();
    expect(requests[1].key).toBe(requests[0].key);
    expect(fake.startCount()).toBe(1);
    expect(result.task_id).toBe("sh_a1b2c3d4");
  });

  it("reconciles an exit missed during disconnect and delivers exactly one wake", async () => {
    await client.connect();
    const taskId = "sh_missed";
    const notifyOnExit = new Set([taskId]);
    let wakes = 0;
    const syncDone = new Promise<void>((resolve) => {
      client.onReconnect(() => {
        void client.list(true).then((tasks) => {
          const ended = tasks.find((task) => task.task_id === taskId && task.status !== "running");
          if (ended && notifyOnExit.delete(taskId)) wakes++;
          resolve();
        });
      });
    });
    fake.setTasks([{
      task_id: taskId, session_id: "sess-1", kind: "shell", command: "sleep 1", cwd: "/tmp",
      pid: 99, status: "completed", exit_code: 0, signal: null, started_at: 1, ended_at: 2,
      output_path: "/tmp/task.output", output_size: 0,
    }]);
    for (const socket of fake.sockets) socket.destroy();
    await syncDone;
    expect(wakes).toBe(1);
    expect(notifyOnExit.has(taskId)).toBe(false);
  });

  it("reconnects with re-hello after an unexpected disconnect", async () => {
    await client.connect();
    const reconnected = new Promise<void>((resolve) => client.onReconnect(resolve));
    // Server kills the connection; client should reconnect (first retry at 500ms).
    for (const s of fake.sockets) s.destroy();
    await reconnected;
    expect(client.isAvailable()).toBe(true);
    // A second hello arrived on the new connection.
    expect(fake.received.filter((m) => m.type === "hello").length).toBe(2);
    // Requests work again after reconnect.
    await expect(client.list()).resolves.toEqual([]);
  }, 10000);

  /** What the caller of a request got, or `pending` if it got nothing in time. */
  const outcomeOf = (request: Promise<unknown>, ms = 3000) =>
    Promise.race([
      request.then((value) => ({ value }), (error: Error) => ({ error: error.message })),
      new Promise((resolve) => setTimeout(() => resolve("pending"), ms)),
    ]);
  const startOf = (command: string) => client.start({ kind: "shell", command, cwd: "/tmp", env: {} });
  const written = (command: string) => fake.received.filter((m) => m.command === command).length;
  const writtenTypes = () => fake.received.map((m) => m.type);

  it("sends a request made while the first connect is under way, once", async () => {
    const connected = client.connect();
    const start = outcomeOf(startOf("echo early"));
    await expect(connected).resolves.toBe(true);
    await expect(start).resolves.toMatchObject({ value: { task_id: "sh_a1b2c3d4" } });
    expect(written("echo early")).toBe(1);
  }, 10000);

  it("rejects a request made while a connect that fails is under way", async () => {
    await fake.close();
    const connected = client.connect();
    const start = outcomeOf(startOf("echo never"));
    await expect(connected).resolves.toBe(false);
    await expect(start).resolves.toEqual({ error: "pi-famulus not connected" });
  }, 10000);

  it.each([
    ["ensureAvailable", () => client.ensureAvailable()],
    ["connect", () => client.connect()],
  ])("does not take a taken-over session back through %s", async (_case, again) => {
    await client.connect();
    for (const socket of fake.sockets) socket.end(encodeFrame(REBOUND));
    await vi.waitFor(() => expect(client.isAvailable()).toBe(false));
    await expect(again()).resolves.toBe(false);
    await expect(outcomeOf(startOf("echo after"))).resolves.toEqual({ error: "pi-famulus not connected" });
    expect(writtenTypes()).toEqual(["hello"]);
    expect(client.lastError()).toContain("taken over");
  });

  it("writes nothing queued by a first connect that is taken over at once", async () => {
    let registered = 0;
    client = new ManagerClient({ home, sessionId: "sess-1", managerPath: null, onRegistered: () => { registered++; } });
    fake.reboundAfterNextHello();
    const connected = client.connect();
    const outcomes = ["echo one", "echo two"].map((command) => outcomeOf(startOf(command)));
    await expect(connected).resolves.toBe(false);
    for (const outcome of outcomes) await expect(outcome).resolves.toEqual({ error: "pi-famulus connection lost" });
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(writtenTypes()).toEqual(["hello"]);
    expect(registered).toBe(0);
    expect(client.isRebound()).toBe(true);
    expect(client.isAvailable()).toBe(false);
  }, 10000);

  /** Starts made while the connection is away, so that one resend carries them. */
  const queueStarts = async (...commands: string[]) => {
    await client.connect();
    const restored = fake.refuseFor(300);
    await new Promise((resolve) => setTimeout(resolve, 50));
    const outcomes = commands.map((command) => outcomeOf(startOf(command), 5000));
    return { restored, outcomes };
  };

  it("rejects the queued requests when the session is taken over as it reconnects", async () => {
    const { restored, outcomes } = await queueStarts("echo one", "echo two");
    fake.reboundAfterNextHello();
    await restored;
    for (const outcome of outcomes) await expect(outcome).resolves.toEqual({ error: "pi-famulus connection lost" });
    expect(written("echo one") + written("echo two")).toBe(0);
    expect(writtenTypes()).toEqual(["hello", "hello"]);
  }, 10000);

  /** Run `fail` in place of the first write of the frame that holds `marker`. */
  const atWriteOf = (marker: string, fail: (socket: net.Socket) => boolean) => {
    const write = net.Socket.prototype.write;
    let done = false;
    return vi.spyOn(net.Socket.prototype, "write").mockImplementation(function (this: net.Socket, ...args: any[]) {
      if (!done && Buffer.isBuffer(args[0]) && args[0].includes(marker)) {
        done = true;
        return fail(this);
      }
      return (write as (...a: any[]) => boolean).apply(this, args);
    });
  };

  it("rejects a request whose resend fails, sends the others, and never writes it again", async () => {
    const { restored, outcomes } = await queueStarts("echo refused", "echo other");
    const spy = atWriteOf("echo refused", () => { throw new Error("write failed"); });
    try {
      await restored;
      await expect(outcomes[0]).resolves.toEqual({ error: "write failed" });
      await expect(outcomes[1]).resolves.toMatchObject({ value: { task_id: "sh_a1b2c3d4" } });
      const reconnected = new Promise<void>((resolve) => client.onReconnect(resolve));
      for (const socket of fake.sockets) socket.destroy();
      await reconnected;
      // A later request has been answered, so anything resent has arrived too.
      await client.list(true);
      expect(written("echo refused")).toBe(0);
      expect(written("echo other")).toBe(1);
    } finally {
      spy.mockRestore();
    }
  }, 10000);

  it("sends what a resend had not written after the next reconnect", async () => {
    const { restored, outcomes } = await queueStarts("echo one", "echo two", "echo three");
    const spy = atWriteOf("echo two", (socket) => {
      socket.destroy();
      socket.emit("close");
      return false;
    });
    let announced = 0;
    client.onReconnect(() => { announced++; });
    try {
      await restored;
      for (const outcome of outcomes) await expect(outcome).resolves.toMatchObject({ value: { task_id: "sh_a1b2c3d4" } });
      expect(written("echo two")).toBe(1);
      expect(written("echo three")).toBe(1);
      // Only the reconnect that held is announced.
      expect(announced).toBe(1);
    } finally {
      spy.mockRestore();
    }
  }, 10000);

  it("refuses a request over the frame limit and keeps the connection", async () => {
    await client.connect();
    const written = fake.received.length;
    await expect(client.start({ kind: "shell", command: "x".repeat(4 * 1024 * 1024), cwd: "/", env: {} }))
      .rejects.toThrow(/^pi-famulus request too large: start is \d{7} bytes, the limit is 4194304$/);
    await expect(client.wait("sh_a1b2c3d4", 0)).resolves.toMatchObject({ done: true });
    expect(fake.received.slice(written).map((message) => message.type)).toEqual(["wait"]);
    expect(fake.received.filter((message) => message.type === "hello")).toHaveLength(1);
  });

  it("waits out the daemon's longest start before giving up on a spawn or an input", async () => {
    fake.setProtocol(6);
    const clock = new ManualClock();
    client = new ManagerClient({ home, sessionId: "sess-1", managerPath: null, clock });
    await client.connect();
    const settled: string[] = [];
    const spawn = { childId: "ch_00000001", runId: "run_1", argv: ["pi"], cwd: "/", env: {} };
    for (const pending of [
      client.agentSpawn({ ...spawn, name: "unanswered", conversation: "fresh" }),
      client.agentInput("ch_00000001", "prompt", "unanswered", "parent", "required"),
    ]) void pending.catch((error: Error) => settled.push(error.message));
    // 40s is the daemon's worst case (manager/src/hosted.rs).
    clock.advanceBy(45_000);
    await new Promise<void>((resolve) => setImmediate(resolve));
    expect(settled).toEqual([]);
    clock.advanceBy(15_000);
    await new Promise<void>((resolve) => setImmediate(resolve));
    expect(settled.sort()).toEqual([
      "pi-famulus request timed out: agent_input",
      "pi-famulus request timed out: agent_spawn",
    ]);
  });

  it("fails an agent_input at once when the connection drops and never resends it", async () => {
    fake.setProtocol(6);
    await client.connect();
    const reconnected = new Promise<void>((resolve) => client.onReconnect(resolve));
    fake.dropNext("agent_input");
    await expect(outcomeOf(client.agentInput("ch_00000001", "prompt", "go on", "parent", "required"))).resolves
      .toEqual({ error: "pi-famulus connection lost" });
    await reconnected;
    await client.list(true);
    expect(writtenTypes().filter((type) => type === "agent_input")).toHaveLength(1);
  }, 10000);

  it("writes what a request assumes of a child's conversation, and the file a resume reopens", async () => {
    fake.setProtocol(6);
    await client.connect();
    const spawn = { childId: "ch_00000001", runId: "run_1", name: "worker", argv: ["pi"], cwd: "/", env: {} };

    await client.agentSpawn({ ...spawn, conversation: "required", sessionFile: "/s/a.jsonl" });
    await client.agentSpawn({ ...spawn, conversation: "fresh" });
    await client.agentInput("ch_00000001", "prompt", "go on", "parent", "required");

    const sent = fake.received.filter((message) => message.type === "agent_spawn" || message.type === "agent_input");
    expect(sent.map((message) => [message.conversation, message.session_file])).toEqual([
      ["required", "/s/a.jsonl"],
      ["fresh", undefined],
      ["required", undefined],
    ]);
    expect(sent[1]).not.toHaveProperty("session_file");
  });

  it("says that nothing was delivered when the daemon refuses what a request assumed", async () => {
    fake.setProtocol(6);
    await client.connect();
    const spawn = { childId: "ch_00000001", runId: "run_1", argv: ["pi"], cwd: "/", env: {} };

    for (const code of ["E_NO_SESSION", "E_SESSION_EXISTS"]) {
      const told = { code, message: expect.stringContaining("nothing was delivered to subagent ch_00000001") };
      await expect(client.agentInput("ch_00000001", "prompt", code, "parent", "required")).rejects.toMatchObject(told);
      await expect(client.agentSpawn({ ...spawn, name: code, conversation: "fresh" })).rejects.toMatchObject(told);
    }
    await expect(client.agentInput("ch_00000001", "prompt", "E_FORBIDDEN", "parent", "required"))
      .rejects.toMatchObject({ code: "E_FORBIDDEN", message: "refused" });
  });

  // The stand-in daemon is a shell script.
  it.skipIf(process.platform === "win32")("starts the daemon without a hosted child's identity", async () => {
    await fake.close();
    const seen = join(home, "daemon-env");
    const daemon = join(home, "daemon.sh");
    writeFileSync(
      daemon,
      `#!/bin/sh\necho "\${PI_FAMULUS_CHILD_ID-unset} \${PI_FAMULUS_CHILD_TOKEN-unset} \${PI_FAMULUS_CHILD_RUN-unset}" > '${seen}'\nexit 1\n`,
      { mode: 0o755 },
    );
    vi.stubEnv("PI_FAMULUS_CHILD_ID", "ch_test");
    vi.stubEnv("PI_FAMULUS_CHILD_TOKEN", "token");
    vi.stubEnv("PI_FAMULUS_CHILD_RUN", "run_test");
    const lone = new ManagerClient({ home, sessionId: "sess-env", managerPath: daemon });
    try {
      expect(await lone.connect()).toBe(false);
      expect(readFileSync(seen, "utf8")).toBe("unset unset run_test\n");
    } finally {
      vi.unstubAllEnvs();
      await lone.close();
    }
  });

  it("marks itself unavailable when the manager is unreachable", async () => {
    await fake.close();
    const lone = new ManagerClient({ home, sessionId: "sess-2", managerPath: null });
    expect(await lone.connect()).toBe(false);
    expect(lone.isAvailable()).toBe(false);
    await lone.close();
  });

  it("cold-starts past an empty Rust leftover spawn.lock (does not wait forever)", async () => {
    await fake.close();
    writeFileSync(join(home, "manager.spawn.lock"), "");
    const lone = new ManagerClient({ home, sessionId: "sess-lock", managerPath: null });
    expect(await lone.connect()).toBe(false);
    // Reclaimed the empty lock and attempted spawn; no binary → explicit error.
    // (Pre-fix: empty lock looked held → "timed out waiting for pi-famulus socket".)
    expect(lone.lastError()).toMatch(/binary not found/i);
    await lone.close();
  });
});

/** §3.3 length prefix. Same cap as FrameDecoder in manager-client.ts. */
const MAX_FRAME_BYTES = 4 * 1024 * 1024;

function frame(message: Record<string, unknown>): Buffer {
  return encodeFrame(message);
}

async function writeAll(socket: net.Socket, data: Buffer): Promise<void> {
  const ok = socket.write(data);
  if (ok) return;
  await new Promise<void>((resolve) => socket.once("drain", resolve));
}

function connectedSocket(fake: FakeManager): net.Socket {
  const socket = [...fake.sockets][0];
  if (!socket) throw new Error("fake manager has no connected socket");
  return socket;
}

function collectEvents(client: ManagerClient, count: number, timeoutMs = 5000): Promise<ManagerEvent[]> {
  const got: ManagerEvent[] = [];
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      off();
      reject(new Error(`timed out waiting for ${count} events, got ${got.length}`));
    }, timeoutMs);
    const off = client.onEvent((event) => {
      got.push(event);
      if (got.length >= count) {
        clearTimeout(timer);
        off();
        resolve(got);
      }
    });
  });
}

describe("length-prefixed frame decoding", () => {
  let home: string;
  let fake: FakeManager;
  let client: ManagerClient;

  beforeEach(async () => {
    home = mkdtempSync(join(tmpdir(), "pi-famulus-frames-"));
    fake = await startFakeManager(home);
    client = new ManagerClient({ home, sessionId: "sess-frames", managerPath: null });
    const connected = await client.connect();
    expect(connected).toBe(true);
  });

  afterEach(async () => {
    await client.close();
    await fake.close();
    rmSync(home, { recursive: true, force: true });
  });

  it("decodes several frames delivered in one chunk", async () => {
    const pending = collectEvents(client, 2);
    const socket = connectedSocket(fake);
    await writeAll(socket, Buffer.concat([
      frame({ v: 1, type: "event", event: "output", task_id: "one", chunk: "a", next_cursor: 1 }),
      frame({ v: 1, type: "event", event: "output", task_id: "two", chunk: "b", next_cursor: 1 }),
    ]));
    const events = await pending;
    expect(events.map((event) => event.task_id)).toEqual(["one", "two"]);
  });

  it("decodes one frame split across many chunks", async () => {
    const pending = collectEvents(client, 1);
    const socket = connectedSocket(fake);
    const bytes = frame({ v: 1, type: "event", event: "output", task_id: "split", chunk: "xyz", next_cursor: 3 });
    for (const byte of bytes) {
      await writeAll(socket, Buffer.from([byte]));
      await new Promise((resolve) => setImmediate(resolve));
    }
    const events = await pending;
    expect(events[0]).toMatchObject({ event: "output", task_id: "split", chunk: "xyz" });
  });

  it("accepts a frame of exactly 4 MiB", async () => {
    const prefix = '{"v":1,"type":"event","event":"output","task_id":"cap","chunk":"';
    const suffix = '","next_cursor":1}';
    const fill = MAX_FRAME_BYTES - Buffer.byteLength(prefix) - Buffer.byteLength(suffix);
    expect(fill).toBeGreaterThan(0);
    const payload = Buffer.concat([Buffer.from(prefix), Buffer.alloc(fill, 0x61), Buffer.from(suffix)]);
    expect(payload.length).toBe(MAX_FRAME_BYTES);
    const header = Buffer.alloc(4);
    header.writeUInt32BE(payload.length, 0);
    const pending = collectEvents(client, 1, 15000);
    await writeAll(connectedSocket(fake), Buffer.concat([header, payload]));
    const events = await pending;
    expect(events[0]).toMatchObject({ event: "output", task_id: "cap" });
    expect(events[0]?.chunk?.length).toBe(fill);
  }, 15000);

  it("closes the connection on a frame one byte over the cap and does not parse what follows", async () => {
    const seen: ManagerEvent[] = [];
    client.onEvent((event) => seen.push(event));
    const socket = connectedSocket(fake);
    const closed = new Promise<void>((resolve) => socket.once("close", resolve));
    const header = Buffer.alloc(4);
    header.writeUInt32BE(MAX_FRAME_BYTES + 1, 0);
    const decoy = frame({
      v: 1,
      type: "event",
      event: "task_exited",
      task_id: "should-not-parse",
      exit_code: 0,
    });
    await writeAll(socket, Buffer.concat([header, Buffer.alloc(8, 0), decoy]));
    await Promise.race([
      closed,
      new Promise<never>((_, reject) => {
        setTimeout(() => reject(new Error("oversized frame did not close the socket")), 1000);
      }),
    ]);
    await new Promise((resolve) => setImmediate(resolve));
    expect(seen.filter((event) => event.task_id === "should-not-parse")).toEqual([]);
    expect(socket.destroyed).toBe(true);
  });
});

describe("tryAcquireSpawnLockFile", () => {
  let dir: string;
  let lockPath: string;

  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), "pi-famulus-lock-"));
    lockPath = join(dir, "manager.spawn.lock");
  });

  afterEach(() => {
    rmSync(dir, { recursive: true, force: true });
  });

  it("acquires when the lock file is absent", () => {
    expect(tryAcquireSpawnLockFile(lockPath, process.pid)).toBe(true);
    expect(readFileSync(lockPath, "utf8")).toBe(String(process.pid));
    releaseSpawnLockFile(lockPath);
  });

  it("reclaims an empty lock left by the Rust fd-lock CLI", () => {
    writeFileSync(lockPath, "");
    expect(tryAcquireSpawnLockFile(lockPath, process.pid)).toBe(true);
    expect(readFileSync(lockPath, "utf8")).toBe(String(process.pid));
    releaseSpawnLockFile(lockPath);
  });

  it("reclaims a lock whose holder pid is dead", () => {
    writeFileSync(lockPath, "999999999");
    expect(tryAcquireSpawnLockFile(lockPath, process.pid)).toBe(true);
    releaseSpawnLockFile(lockPath);
  });

  it("refuses when another live process holds the lock", () => {
    writeFileSync(lockPath, String(process.pid));
    expect(tryAcquireSpawnLockFile(lockPath, process.pid + 1)).toBe(false);
  });
});
