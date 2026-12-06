/**
 * HerdrStatusReporter (herdr-status.ts): the fleet's pane status in herdr.
 * Pi's stock integration reports only the main loop; this reporter publishes
 * the combined state while the fleet is non-empty, wins the pane-wide seq
 * gate by reasserting after `agent_settled`, and goes silent otherwise.
 */
import { describe, expect, it } from "vitest";
import { HERDR_STATUS_SOURCE, HerdrStatusReporter, type HerdrFleetChild } from "../../src/herdr-status";

interface SentRequest {
  id?: string;
  method?: string;
  params?: Record<string, unknown> & { seq?: number; state?: string };
}

function harness(env: Record<string, string> | undefined = {
  HERDR_ENV: "1",
  HERDR_SOCKET_PATH: "/tmp/herdr.sock",
  HERDR_PANE_ID: "wX:p1",
}) {
  const sent: SentRequest[] = [];
  let now = 1_700_000_000_000; // ms epoch
  let timerFn: (() => void) | null = null;
  const reporter = new HerdrStatusReporter({
    env: env as NodeJS.ProcessEnv,
    now: () => now,
    setTimeoutFn: (fn) => {
      timerFn = fn;
      return 1;
    },
    clearTimeoutFn: () => {
      timerFn = null;
    },
    send: async (_path, request) => {
      sent.push(request as SentRequest);
      return true;
    },
  });
  return {
    reporter,
    sent,
    advanceMs: (ms: number) => {
      now += ms;
    },
    fireTimer: () => {
      const fn = timerFn;
      timerFn = null;
      fn?.();
    },
    hasTimer: () => timerFn !== null,
  };
}

const child = (childId: string, name: string, status = "running"): HerdrFleetChild => ({ childId, name, status });
const reports = (sent: SentRequest[]) => sent.filter((r) => r.method === "pane.report_agent");
const metas = (sent: SentRequest[]) => sent.filter((r) => r.method === "pane.report_metadata");

describe("HerdrStatusReporter", () => {
  it("stays silent without the herdr pane environment", () => {
    const { reporter, sent } = harness({});
    expect(reporter.attach("tui")).toBe(false);
    reporter.refresh([child("ch_1", "reviewer")]);
    expect(sent).toHaveLength(0);
  });

  it("stays silent in non-tui sessions (RPC children never report)", () => {
    const { reporter, sent } = harness();
    expect(reporter.attach("rpc")).toBe(false);
    reporter.refresh([child("ch_1", "reviewer")]);
    expect(sent).toHaveLength(0);
  });

  it("reports working with the fleet and metadata tokens when children appear", () => {
    const { reporter, sent } = harness();
    expect(reporter.attach("tui")).toBe(true);
    reporter.refresh([child("ch_1", "reviewer"), child("ch_2", "tester", "pending")]);
    const agent = reports(sent);
    expect(agent).toHaveLength(1);
    expect(agent[0].params).toMatchObject({
      pane_id: "wX:p1",
      source: HERDR_STATUS_SOURCE,
      agent: "pi",
      state: "working",
      message: "2 subagents: reviewer, tester",
    });
    const meta = metas(sent);
    expect(meta).toHaveLength(1);
    expect(meta[0].params).toMatchObject({
      state_labels: { working: "2 subagents: reviewer, tester" },
      tokens: { fleet: "2", fleet_active: "1", fleet_blocked: "0" },
    });
  });

  it("dedups unchanged fleet states", () => {
    const { reporter, sent } = harness();
    reporter.attach("tui");
    reporter.refresh([child("ch_1", "reviewer")]);
    reporter.refresh([child("ch_1", "reviewer")]);
    expect(reports(sent)).toHaveLength(1);
    expect(metas(sent)).toHaveLength(1);
  });

  it("reasserts the fleet state after the main loop settles", () => {
    const { reporter, sent, fireTimer, hasTimer, advanceMs } = harness();
    reporter.attach("tui");
    reporter.refresh([child("ch_1", "reviewer")]);
    expect(reports(sent)).toHaveLength(1);
    // herdr:pi reported its main-loop idle (rendered done) at the settle; the
    // fleet state must be reasserted after it lands.
    reporter.mainSettled();
    expect(hasTimer()).toBe(true);
    advanceMs(100);
    fireTimer();
    expect(reports(sent)).toHaveLength(2);
    expect(reports(sent)[1].params?.state).toBe("working");
  });

  it("stays silent when the fleet drains mid-turn; the settle reassert sends the idle", () => {
    const { reporter, sent, fireTimer, advanceMs } = harness();
    reporter.attach("tui");
    reporter.refresh([child("ch_1", "reviewer")]);
    reporter.mainStarted();
    reporter.refresh([]); // fleet drains while the main loop runs
    expect(reports(sent)).toHaveLength(1); // still just the initial working
    reporter.mainSettled();
    advanceMs(100);
    fireTimer();
    const agent = reports(sent);
    expect(agent.map((r) => r.params?.state)).toEqual(["working", "idle"]);
  });

  it("mainStarted cancels a pending reassert", () => {
    const { reporter, hasTimer, fireTimer } = harness();
    reporter.attach("tui");
    reporter.refresh([child("ch_1", "reviewer")]);
    reporter.mainSettled();
    expect(hasTimer()).toBe(true);
    reporter.mainStarted();
    expect(hasTimer()).toBe(false);
    fireTimer(); // stale handle: nothing to fire
    expect(hasTimer()).toBe(false);
  });

  it("does not schedule a reassert when there is nothing to say", () => {
    const { reporter, hasTimer } = harness();
    reporter.attach("tui");
    reporter.mainSettled();
    expect(hasTimer()).toBe(false);
  });

  it("reports idle once when the fleet drains (herdr renders done)", () => {
    const { reporter, sent } = harness();
    reporter.attach("tui");
    reporter.refresh([child("ch_1", "reviewer")]);
    reporter.refresh([]);
    const agent = reports(sent);
    expect(agent.map((r) => r.params?.state)).toEqual(["working", "idle"]);
    // The drain clears the fleet metadata.
    const meta = metas(sent);
    expect(meta).toHaveLength(2);
    expect(meta[1].params).toMatchObject({
      clear_state_labels: true,
      tokens: { fleet: null, fleet_active: null, fleet_blocked: null },
    });
    // A second drain is silent.
    reporter.refresh([]);
    expect(reports(sent)).toHaveLength(2);
  });

  it("blocked wins over working while a child waits for a decision", () => {
    const { reporter, sent } = harness();
    reporter.attach("tui");
    reporter.refresh([child("ch_1", "reviewer"), child("ch_2", "tester")]);
    reporter.decisionPending("ch_2");
    expect(reports(sent).at(-1)?.params).toMatchObject({
      state: "blocked",
      message: "tester needs a decision",
    });
    expect(metas(sent).at(-1)?.params).toMatchObject({
      state_labels: { blocked: "tester needs a decision" },
      tokens: { fleet: "2", fleet_active: "2", fleet_blocked: "1" },
    });
    reporter.decisionResolved("ch_2");
    expect(reports(sent).at(-1)?.params?.state).toBe("working");
  });

  it("drops a decision whose child left the fleet", () => {
    const { reporter, sent } = harness();
    reporter.attach("tui");
    reporter.refresh([child("ch_1", "reviewer")]);
    reporter.decisionPendingUi("ch_1", "confirm");
    expect(reports(sent).at(-1)?.params).toMatchObject({
      state: "blocked",
      message: "reviewer is waiting for a confirm",
    });
    reporter.refresh([]);
    expect(reports(sent).at(-1)?.params?.state).toBe("idle");
  });

  it("republishes the live fleet on attach (reload keeps the registry)", () => {
    const { reporter, sent } = harness();
    reporter.refresh([child("ch_1", "reviewer")]); // before attach: silent
    expect(sent).toHaveLength(0);
    reporter.attach("tui");
    expect(reports(sent)).toHaveLength(1);
    expect(reports(sent)[0].params?.state).toBe("working");
  });

  it("keeps seq strictly increasing across every report", () => {
    const { reporter, sent, advanceMs, fireTimer } = harness();
    reporter.attach("tui");
    reporter.refresh([child("ch_1", "reviewer")]);
    reporter.decisionPending("ch_1");
    reporter.decisionResolved("ch_1");
    reporter.mainSettled();
    advanceMs(100);
    fireTimer();
    reporter.refresh([]);
    const seqs = sent.map((r) => r.params?.seq ?? -1);
    expect(seqs.length).toBeGreaterThan(2);
    for (let i = 1; i < seqs.length; i++) expect(seqs[i]).toBeGreaterThan(seqs[i - 1]);
  });

  it("sanitizes display copy: control characters out, length capped", () => {
    const { reporter, sent } = harness();
    reporter.attach("tui");
    reporter.refresh([child("ch_1", `rev\niewer${"x".repeat(200)}`)]);
    const message = String(reports(sent)[0].params?.message);
    expect(message).not.toMatch(/[\u0000-\u001f]/);
    expect(message.length).toBeLessThanOrEqual(120);
  });

  it("clears metadata on dispose and goes silent", () => {
    const { reporter, sent, fireTimer } = harness();
    reporter.attach("tui");
    reporter.refresh([child("ch_1", "reviewer")]);
    reporter.mainSettled();
    reporter.dispose();
    expect(metas(sent).at(-1)?.params).toMatchObject({ clear_state_labels: true });
    const before = sent.length;
    fireTimer(); // the pending reassert must not fire after dispose
    reporter.refresh([]);
    expect(sent).toHaveLength(before);
  });

  it("swallows send failures", async () => {
    const sent: SentRequest[] = [];
    const reporter = new HerdrStatusReporter({
      env: { HERDR_ENV: "1", HERDR_SOCKET_PATH: "/tmp/absent.sock", HERDR_PANE_ID: "wX:p1" } as NodeJS.ProcessEnv,
      send: async () => false,
    });
    reporter.attach("tui");
    reporter.refresh([child("ch_1", "reviewer")]);
    await Promise.resolve();
    reporter.dispose();
    expect(sent).toHaveLength(0);
  });
});
