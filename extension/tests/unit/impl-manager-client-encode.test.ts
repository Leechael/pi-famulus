/**
 * One request is serialized once, and a request that cannot be written leaves
 * no timer or abort listener behind.
 */
import { mkdtempSync, rmSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ManualClock } from "../../src/clock";
import { famulusPaths } from "../../src/config";
import { ManagerClient } from "../../src/manager-client";

const frame = (message: Record<string, unknown>): Buffer => {
  const payload = Buffer.from(JSON.stringify(message), "utf8");
  const header = Buffer.alloc(4);
  header.writeUInt32BE(payload.length, 0);
  return Buffer.concat([header, payload]);
};

let home: string;
let server: net.Server;
let client: ManagerClient;
let clock: ManualClock;

beforeEach(async () => {
  home = mkdtempSync(join(tmpdir(), "pf-enc-"));
  server = net.createServer((socket) => {
    socket.on("error", () => {});
    socket.on("data", (data) => {
      // One small request per chunk is all these tests send.
      const msg = JSON.parse(data.subarray(4).toString("utf8")) as { id: string };
      socket.write(frame({ id: msg.id, ok: true, protocol: 6, tasks: [] }));
    });
  });
  await new Promise<void>((resolve) => server.listen(famulusPaths(home).socket, resolve));
  clock = new ManualClock();
  client = new ManagerClient({ home, sessionId: "sess-encode", managerPath: null, clock });
  expect(await client.connect()).toBe(true);
});

afterEach(async () => {
  vi.restoreAllMocks();
  await client.close();
  await new Promise((resolve) => server.close(resolve));
  rmSync(home, { recursive: true, force: true });
});

describe("request encoding", () => {
  it("serializes a request once", async () => {
    const stringify = vi.spyOn(JSON, "stringify");
    await client.watch("sh_1");
    const encodes = stringify.mock.calls.filter(([value]) => {
      const msg = value as { type?: string; task_id?: string } | undefined;
      return msg?.type === "watch" && msg.task_id === "sh_1";
    });
    // The fake server only parses, so every serialization is the client's.
    expect(encodes).toHaveLength(1);
  });

  it("leaves no timer or listener when the write throws", async () => {
    const idle = clock.pendingTimers;
    const abort = new AbortController();
    const removed = vi.spyOn(abort.signal, "removeEventListener");
    vi.spyOn(net.Socket.prototype, "write").mockImplementationOnce(() => {
      throw new Error("write failed");
    });
    await expect(client.acquireAgent("ch_1", "other", abort.signal)).rejects.toThrow("write failed");
    expect(clock.pendingTimers).toBe(idle);
    expect(removed).toHaveBeenCalledWith("abort", expect.any(Function));

    vi.spyOn(net.Socket.prototype, "write").mockImplementationOnce(() => {
      throw new Error("write failed again");
    });
    await expect(client.watch("sh_2")).rejects.toThrow("write failed again");
    expect(clock.pendingTimers).toBe(idle);
  });
});
