import { describe, expect, it, vi } from "vitest";
import { ManualClock } from "../../src/clock";
import type { ExtensionToolContext } from "@earendil-works/pi-coding-agent";
import type { ManagerClient } from "../../src/manager-client";
import { createChildBashTool, type ChildBashDeps } from "../../src/subagent/child-bash";

function fakeClient(overrides: Partial<Record<string, unknown>> = {}): ManagerClient {
  return {
    ensureAvailable: vi.fn(async () => true),
    start: vi.fn(async () => ({ task_id: "sh_test1234", pid: 4321 })),
    wait: vi.fn(async () => ({ done: true, exit_code: 0 })),
    output: vi.fn(async () => ({
      chunk: "hello\n",
      next_cursor: 6,
      status: "completed",
      exit_code: 0,
      total_size: 6,
    })),
    stop: vi.fn(async () => {}),
    ...overrides,
  } as unknown as ManagerClient;
}

function makeDeps(client: ManagerClient | null, clock?: ManualClock): ChildBashDeps & { client: ManagerClient | null } {
  return {
    client,
    getClient: () => client,
    home: "/tmp/pi-famulus-test",
    sessionId: () => "parent-session",
    sessionEnv: () => ({ PI_SESSION_ID: "parent-session" }),
    trackTask: vi.fn(),
    childId: "ch_test",
    runId: "run_test",
    clock,
  };
}

const ctx = { cwd: "/tmp" } as ExtensionToolContext;

describe("child bash (no-background variant)", () => {
  it("rejects bare sleep commands", async () => {
    const deps = makeDeps(fakeClient());
    const tool = createChildBashTool(deps);
    await expect(
      tool.execute("tc", { command: "sleep 30" }, undefined, undefined, ctx),
    ).rejects.toThrow(/Refusing to run a bare sleep/);
    // The schema has no run_in_background at all.
    expect(JSON.stringify(tool.parameters)).not.toContain("run_in_background");
  });

  it("runs to completion via manager start + wait and returns output", async () => {
    const client = fakeClient();
    const deps = makeDeps(client);
    const tool = createChildBashTool(deps);
    const result = await tool.execute("tc", { command: "echo hello" }, undefined, undefined, ctx);
    expect(client.start).toHaveBeenCalledWith(
      expect.objectContaining({
        kind: "shell",
        command: "echo hello",
        run_in_background: false,
        timeout_ms: null,
        origin: { via: "child-bash", child_id: "ch_test", run_id: "run_test" },
      }),
    );
    expect(deps.trackTask).toHaveBeenCalledWith("sh_test1234", {
      kind: "shell",
      command: "echo hello",
      cwd: "/tmp",
    });
    // Child-bash must not opt into parent <task-notification> wakes — it has no
    // markNotifyOnExit hook (sync wait already returns the output to the child).
    expect(deps).not.toHaveProperty("markNotifyOnExit");
    const text = result.content[0].type === "text" ? result.content[0].text : "";
    expect(text).toBe("hello\n");
    expect((result.details as { task_id?: string }).task_id).toBe("sh_test1234");
  });

  it("gives the command the child's environment without the child's identity", async () => {
    vi.stubEnv("PI_FAMULUS_CHILD_ID", "ch_test");
    vi.stubEnv("PI_FAMULUS_CHILD_TOKEN", "token");
    vi.stubEnv("PI_FAMULUS_CHILD_RUN", "run_test");
    try {
      const client = fakeClient();
      await createChildBashTool(makeDeps(client)).execute("tc", { command: "echo hello" }, undefined, undefined, ctx);
      const { env } = vi.mocked(client.start).mock.calls[0]![0];
      expect(Object.keys(env)).not.toContain("PI_FAMULUS_CHILD_ID");
      expect(Object.keys(env)).not.toContain("PI_FAMULUS_CHILD_TOKEN");
      expect(env.PI_FAMULUS_CHILD_RUN).toBe("run_test");
      expect(env.PI_SESSION_ID).toBe("parent-session");
      expect(Object.keys(env)).toContain("PATH");
    } finally {
      vi.unstubAllEnvs();
    }
  });

  it("keeps waiting on the same queued shell if admission looks like a null exit", async () => {
    const client = fakeClient();
    vi.mocked(client.start).mockResolvedValueOnce({ task_id: "sh_test1234", pid: 0 });
    vi.mocked(client.wait).mockResolvedValueOnce({ done: true, exit_code: null });
    vi.mocked(client.output).mockResolvedValueOnce({
      chunk: "", next_cursor: 0, status: "running", exit_code: null, total_size: 0,
    });
    const tool = createChildBashTool(makeDeps(client));
    const result = await tool.execute("tc", { command: "echo hello" }, undefined, undefined, ctx);
    expect(result.content[0]).toMatchObject({ text: "hello\n" });
    expect(client.wait).toHaveBeenCalledTimes(2);
    expect(client.start).toHaveBeenCalledTimes(1);
    expect(client.stop).not.toHaveBeenCalled();
  });

  it("throws on non-zero exit with the output attached", async () => {
    const client = fakeClient({
      wait: vi.fn(async () => ({ done: true, exit_code: 3 })),
      output: vi.fn(async () => ({
        chunk: "some error\n",
        next_cursor: 11,
        status: "failed",
        exit_code: 3,
        total_size: 11,
      })),
    });
    const tool = createChildBashTool(makeDeps(client));
    await expect(
      tool.execute("tc", { command: "false-ish" }, undefined, undefined, ctx),
    ).rejects.toThrow(/Command exited with code 3/);
  });

  it("fails clearly when the manager is unavailable", async () => {
    const tool = createChildBashTool(makeDeps(null));
    await expect(
      tool.execute("tc", { command: "echo hi" }, undefined, undefined, ctx),
    ).rejects.toThrow(/pi-famulus is not available/);
  });

  it("stops the task and reports an abort when the signal fires", async () => {
    const client = fakeClient({
      wait: vi.fn(() => new Promise(() => {})), // never resolves
    });
    const tool = createChildBashTool(makeDeps(client));
    const controller = new AbortController();
    const pending = tool.execute("tc", { command: "long" }, controller.signal, undefined, ctx);
    controller.abort();
    await expect(pending).rejects.toThrow(/aborted/);
    expect(client.stop).toHaveBeenCalledWith("sh_test1234", "tool");
  });

  describe("timeout (ManualClock)", () => {
    it("kills the task and returns a timeout error instead of backgrounding", async () => {
      const clock = new ManualClock();
      const client = fakeClient({
        // Each wait consumes its supplied budget in deterministic time.
        wait: vi.fn(async (_id: string, budgetMs: number) => {
          clock.advanceBy(budgetMs);
          return { done: false };
        }),
      });
      const tool = createChildBashTool(makeDeps(client, clock));
      await expect(
        tool.execute("tc", { command: "slow", timeout: 5 }, undefined, undefined, ctx),
      ).rejects.toThrow(/timed out after 5 seconds/);
      expect(client.stop).toHaveBeenCalledWith("sh_test1234", "timeout");
    });
  });
});

// Same gap as the parent bash (eval batch 4): the manager enforces the
// timeout too, and a kill it wins reached the child as a success.
describe("child bash, command killed", () => {
  function killed(record: Record<string, unknown>) {
    return fakeClient({
      wait: vi.fn(async () => ({ done: true, exit_code: null })),
      output: vi.fn(async () => ({ chunk: "working\n", next_cursor: 8, status: "killed", exit_code: null, total_size: 8 })),
      list: vi.fn(async () => [{ task_id: "sh_test1234", status: "killed", exit_code: null, ...record }]),
    });
  }

  it("reports the manager's timeout kill as a timeout", async () => {
    const tool = createChildBashTool(makeDeps(killed({ end_reason: "timeout", signal: "SIGTERM" })));
    await expect(tool.execute("tc", { command: "./slow.sh", timeout: 1 }, undefined, undefined, ctx)).rejects.toThrow(
      /working[\s\S]*timed out after 1 seconds/,
    );
  });

  it("reports any other kill as killed", async () => {
    const tool = createChildBashTool(makeDeps(killed({ signal: "SIGKILL" })));
    await expect(tool.execute("tc", { command: "./slow.sh" }, undefined, undefined, ctx)).rejects.toThrow(/killed \(SIGKILL\)/);
  });

  it("does not charge load-queue time against the execution timeout", async () => {
    let now = 0;
    const clock = {
      now: () => now,
      sleep: async () => {},
      setTimeout: globalThis.setTimeout.bind(globalThis),
      clearTimeout: globalThis.clearTimeout.bind(globalThis),
      setInterval: globalThis.setInterval.bind(globalThis),
      clearInterval: globalThis.clearInterval.bind(globalThis),
    };
    let waits = 0;
    const client = fakeClient({
      start: vi.fn(async () => ({ task_id: "sh_queued1", pid: 0 })),
      wait: vi.fn(async () => {
        waits++;
        if (waits <= 2) {
          // 10s spent queued exceeds the 5s execution timeout, but must NOT time out.
          now += 5_000;
          return { done: false, queued: true };
        }
        if (waits === 3) {
          // Admitted and running now: timeout clock starts here.
          now += 1_000;
          return { done: false, queued: false };
        }
        now += 2_000;
        return { done: true, exit_code: 0 };
      }),
      output: vi.fn(async () => ({
        chunk: "done\n",
        next_cursor: 5,
        status: "completed",
        exit_code: 0,
        total_size: 5,
      })),
    });
    const tool = createChildBashTool({ ...makeDeps(client), clock });
    const res = await tool.execute("tc", { command: "echo done", timeout: 5 }, undefined, undefined, ctx);
    expect(res.content[0]).toMatchObject({ text: "done\n" });
    expect(client.stop).not.toHaveBeenCalled();
  });
});
