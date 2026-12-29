import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { createMonitorTool, MonitorRegistry } from "../../src/monitor";
import { WorkIndex } from "../../src/work-index";

const repoRoot = join(import.meta.dirname, "..", "..", "..");

function emptyRegistry() {
  return new MonitorRegistry({
    getClient: () => null,
    sessionEnv: () => ({}),
    getNotifyCenter: () => null,
    trackTask: () => {},
  });
}

describe("monitor tool result rendering", () => {
  it("renders failed tool results as failures and avoids key-hint glyphs", () => {
    const registry = new MonitorRegistry({
      getClient: () => null,
      sessionEnv: () => ({}),
      getNotifyCenter: () => null,
      trackTask: () => {},
    });
    const tool = createMonitorTool(registry);
    const theme = {
      fg: (_color: string, text: string) => text,
      bg: (_color: string, text: string) => text,
    };
    const result = (tool.renderResult as Function)(
      { isError: true, content: [{ type: "text", text: "pi-famulus is not available" }] },
      { expanded: false, isPartial: false },
      theme,
      { isError: true },
    ) as { render(width: number): string[] };
    const text = result.render(120).join("\n");
    expect(text).toContain("✗");
    expect(text).not.toContain("✓");
    expect(text).toContain("· /tasks");
    expect(text).not.toContain("↓");
  });
});

// Eval batch 1: gpt-6-luna armed a plain `grep` on the log, which exited at
// once, then stacked three monitors and filled the wait with reads.
describe("monitor tool description", () => {
  it("guides readiness/change watching and points exit-only work to task_start", () => {
    const registry = new MonitorRegistry({
      getClient: () => null,
      sessionEnv: () => ({}),
      getNotifyCenter: () => null,
      trackTask: () => {},
    });
    const d = createMonitorTool(registry).description;
    expect(d).toMatch(/readiness or changes/i);
    expect(d).toMatch(/Silence is not success/);
    expect(d).toMatch(/wake_on/);
    expect(d).toMatch(/task_start/);
    expect(createMonitorTool(registry).promptGuidelines).toContainEqual(expect.stringContaining("Use monitor"));
  });
});

describe("monitor start result", () => {
  it("reports started status concisely without claiming readiness", async () => {
    const registry = {
      start: async () => ({ taskId: "mon_1", timeoutMs: 60_000 }),
    } as unknown as MonitorRegistry;
    const res = await createMonitorTool(registry).execute(
      "t",
      { command: "tail -F log | grep -m1 READY", description: "ready" },
      undefined as never,
      undefined as never,
      {} as never,
    );
    const text = (res.content[0] as { text: string }).text;
    expect(text).toMatch(/^Monitor mon_1 started \(timeout 60s\)/);
    expect(text).toMatch(/Matching lines, errors, and process exit are delivered automatically in a wake after your turn ends/);
    expect(text).toMatch(/readiness has not occurred yet/);
  });

  it("gives positive wake-delivery and turn-ending instructions", async () => {
    const registry = {
      start: async () => ({ taskId: "mon_1", timeoutMs: 60_000 }),
    } as unknown as MonitorRegistry;
    const res = await createMonitorTool(registry).execute(
      "t",
      { command: "tail -F log | grep -m1 READY", description: "ready" },
      undefined as never,
      undefined as never,
      {} as never,
    );
    const text = (res.content[0] as { text: string }).text;
    expect(text).toMatch(/Matching lines, errors, and process exit are delivered automatically in a wake after your turn ends/);
    expect(text).toMatch(/readiness has not occurred yet/);
    expect(text).toMatch(/end your turn right now with one brief plain-text status sentence \(zero tool calls\) so the wake can deliver the event/);
  });

  it("keeps the transcript row to the first line", () => {
    const registry = new MonitorRegistry({ getClient: () => null, sessionEnv: () => ({}), getNotifyCenter: () => null, trackTask: () => {} });
    const theme = { fg: (_c: string, t: string) => t, bg: (_c: string, t: string) => t };
    const row = (createMonitorTool(registry).renderResult as Function)(
      { content: [{ type: "text", text: "Monitor started · task mon_1 · timeout 60s\nEvents arrive as …" }] },
      { expanded: false, isPartial: false },
      theme,
      { isError: false },
    ) as { render(width: number): string[] };
    expect(row.render(200).join("\n")).not.toContain("Events arrive");
  });
});

describe("monitor transcript row status", () => {
  const registry = () => new MonitorRegistry({ getClient: () => null, sessionEnv: () => ({}), getNotifyCenter: () => null, trackTask: () => {} });
  const theme = { fg: (_c: string, t: string) => t, bg: (_c: string, t: string) => t };
  const render = (getIndex: () => WorkIndex | null) =>
    ((createMonitorTool(registry(), getIndex).renderResult as Function)(
      { content: [{ type: "text", text: "Monitor started · task mon_1 · timeout 60s" }], details: { task_id: "mon_1", timeout_ms: 60_000 } },
      { expanded: false, isPartial: false },
      theme,
      { isError: false, state: {} },
    ) as { render(width: number): string[] }).render(200).join("\n");

  it("shows a monitor the index no longer holds as finished, not running", () => {
    expect(render(() => new WorkIndex())).toContain("✓");
    expect(render(() => new WorkIndex())).not.toContain("●");
  });

  it("shows an indexed live monitor as running", () => {
    const index = new WorkIndex();
    index.upsert({ id: "mon_1", kind: "monitor", status: "running", title: "ready", startedAt: 0, countsAsWorker: false });
    expect(render(() => index)).toContain("●");
  });
});

describe("monitor lifecycle guidance", () => {
  const expiry =
    /expiry stops the monitor and the notice can arrive late while you are busy/;
  const sampling =
    /Sampling windows must not overlap and must not leave gaps \(window = interval\), or keep a cursor\/last-seen state in the script and report only new items/;
  const stagger = /If you use timeouts for several monitors, stagger them/;

  it("description carries concise §1.3 guidance", () => {
    const description = createMonitorTool(emptyRegistry()).description;
    expect(description).toMatch(/Watch for readiness or changes before exit/);
    expect(description).toMatch(/Silence is not success/);
    expect(description).toMatch(/Only lines matching wake_on wake you/);
    expect(description).toMatch(/For an exit result alone, use task_start/);
  });

  it("rules keep cross-tool guidance concise without duplicating description", () => {
    const guidelines = createMonitorTool(emptyRegistry()).promptGuidelines ?? [];
    expect(guidelines).toHaveLength(1);
    expect(guidelines[0]).toMatch(/Use monitor to watch for readiness or condition changes/);
  });

  it("params carry timeout bounds and persistent exclusivity", () => {
    const params = JSON.parse(JSON.stringify(createMonitorTool(emptyRegistry()).parameters)) as {
      properties: { timeout_ms: { description: string }; persistent: { description: string } };
    };
    expect(params.properties.timeout_ms.description).toMatch(/user-requested time limit/);
    expect(params.properties.timeout_ms.description).toMatch(/min 1000, max 3600000/);
    expect(params.properties.timeout_ms.description).toMatch(/persistent:false applies 300000ms/);
    expect(params.properties.timeout_ms.description).toMatch(/Exclusive with persistent:true/);
    expect(params.properties.persistent.description).toMatch(/Exclusive with timeout_ms/);
  });

  it("params describe wake_on and stall_after_ms", () => {
    const params = JSON.parse(JSON.stringify(createMonitorTool(emptyRegistry()).parameters)) as {
      properties: { wake_on: { description: string }; stall_after_ms: { description: string } };
    };
    expect(params.properties.wake_on.description).toMatch(/Only matching lines trigger events/);
    expect(params.properties.wake_on.description).toMatch(/Other lines remain in the log/);
    expect(params.properties.stall_after_ms.description).toMatch(/min 10000, max 86400000/);
  });

  it("docs\/tools.md carries full monitor lifecycle guidance and README points to it", () => {
    const tools = readFileSync(join(repoRoot, "docs", "tools.md"), "utf8");
    const readme = readFileSync(join(repoRoot, "README.md"), "utf8");
    expect(tools).toMatch(/Exit and timeout produce notifications/);
    expect(tools).toMatch(/1 hour/);
    expect(tools).toMatch(/task_stop/);
    expect(tools).toMatch(/neither `timeout_ms` nor `persistent`|no time limit|until its command exits/);
    expect(tools).toMatch(expiry);
    expect(tools).toMatch(/persistent:false/);
    expect(tools).not.toMatch(/default 5 minutes|defaults to 300000/);
    expect(tools).toMatch(stagger);
    expect(tools).toMatch(/journalctl -f/);
    expect(tools).toMatch(/edge-triggered/);
    expect(tools).toMatch(sampling);
    expect(tools).toMatch(/set `wake_on` to the problem pattern: only matching lines wake the agent, and `task_output` keeps every line/);
    expect(tools).toMatch(/`stall_after_ms` instead of heartbeats/);
    expect(tools).toMatch(/[Ww]ithout `wake_on`, (write|commands should be) edge-triggered/);
    expect(tools).not.toMatch(/expiry is a silent event/);
    expect(tools).not.toMatch(/liveness belongs/);
    expect(tools).not.toMatch(/same instant/);

    const monitorSectionMatch = readme.match(/## Monitor & Tools\r?\n([\s\S]*?)(?:\r?\n## |\s*$)/);
    expect(monitorSectionMatch).not.toBeNull();
    const monitorSection = monitorSectionMatch![1];
    expect(monitorSection).toMatch(/`monitor`/);
    expect(monitorSection).toMatch(/`wake_on`/);
    expect(monitorSection).toMatch(/`stall_after_ms`/);
    expect(monitorSection).toMatch(/`task_stop`/);
    expect(monitorSection).toMatch(/https:\/\/github\.com\/Leechael\/pi-famulus\/blob\/main\/docs\/tools\.md/);
    expect(readme).not.toMatch(/default 5 minutes|defaults to 300000/);
    expect(readme).not.toMatch(/expiry is a silent event/);
    expect(readme).not.toMatch(/liveness belongs/);
    expect(readme).not.toMatch(/same instant/);
  });
});
