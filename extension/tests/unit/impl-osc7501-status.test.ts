import { describe, expect, it } from "vitest";
import {
  encodeOsc7501,
  Osc7501StatusReporter,
  type Osc7501Child,
  type Osc7501Status,
} from "../../src/osc7501-status";

function harness() {
  const sent: Osc7501Status[] = [];
  let timerFn: (() => void) | null = null;
  const reporter = new Osc7501StatusReporter({
    setTimeoutFn: (fn) => {
      timerFn = fn;
      return 1;
    },
    clearTimeoutFn: () => {
      timerFn = null;
    },
    emit: (status) => sent.push({ ...status }),
  });
  return {
    reporter,
    sent,
    fireTimer: () => {
      const fn = timerFn;
      timerFn = null;
      fn?.();
    },
    hasTimer: () => timerFn !== null,
  };
}

const child = (childId: string, name: string, status = "running"): Osc7501Child => ({
  childId,
  name,
  status,
});

describe("encodeOsc7501", () => {
  it("encodes state/app and optional kind + base64 message", () => {
    expect(encodeOsc7501({ state: "working", app: "pi" })).toBe("\x1b]7501;state=working:app=pi\x1b\\");
    expect(encodeOsc7501({ state: "blocked", app: "pi", kind: "question", message: "scout needs a decision" }))
      .toBe(`\x1b]7501;state=blocked:app=pi:kind=question:msg=${Buffer.from("scout needs a decision").toString("base64")}\x1b\\`);
  });
});

describe("Osc7501StatusReporter", () => {
  it("stays silent in non-tui sessions (RPC children never report)", () => {
    const { reporter, sent } = harness();
    expect(reporter.attach("rpc")).toBe(false);
    reporter.onRunsChanged([child("ch_1", "reviewer")]);
    expect(sent).toHaveLength(0);
  });

  it("stays silent when the fleet is empty", () => {
    const { reporter, sent } = harness();
    expect(reporter.attach("tui")).toBe(true);
    reporter.onRunsChanged([]);
    expect(sent).toHaveLength(0);
  });

  it("ignores warm-idle children and does not report working", () => {
    const { reporter, sent } = harness();
    reporter.attach("tui");
    reporter.onRunsChanged([child("ch_1", "parked-scout", "completed")]);
    expect(sent).toHaveLength(0);
  });

  it("reports working, then blocked over working, then working, then done on drain", () => {
    const { reporter, sent } = harness();
    reporter.attach("tui");
    reporter.onRunsChanged([child("ch_1", "scout"), child("ch_2", "writer", "pending")]);
    expect(sent).toEqual([
      { state: "working", app: "pi", message: "2 subagents: scout, writer" },
    ]);
    reporter.onDecisionPending("ch_1");
    expect(sent.at(-1)).toEqual({
      state: "blocked",
      app: "pi",
      kind: "question",
      message: "scout needs a decision",
    });
    reporter.onDecisionCleared("ch_1");
    expect(sent.at(-1)).toEqual({
      state: "working",
      app: "pi",
      message: "2 subagents: scout, writer",
    });
    reporter.onRunsChanged([]);
    expect(sent.at(-1)).toEqual({ state: "done", app: "pi" });
    const afterDrain = sent.length;
    reporter.onRunsChanged([]);
    expect(sent).toHaveLength(afterDrain);
  });

  it("does not emit done while the main loop is still running", () => {
    const { reporter, sent } = harness();
    reporter.attach("tui");
    reporter.mainStarted();
    reporter.onRunsChanged([child("ch_1", "scout")]);
    reporter.onRunsChanged([]);
    expect(sent).toEqual([{ state: "working", app: "pi", message: "1 subagent: scout" }]);
  });

  it("dedups identical working reports", () => {
    const { reporter, sent } = harness();
    reporter.attach("tui");
    reporter.onRunsChanged([child("ch_1", "scout")]);
    reporter.onRunsChanged([child("ch_1", "scout")]);
    expect(sent).toHaveLength(1);
  });

  it("reasserts working after mainSettled so pi core's done loses", () => {
    const { reporter, sent, fireTimer, hasTimer } = harness();
    reporter.attach("tui");
    reporter.onRunsChanged([child("ch_1", "scout")]);
    reporter.mainStarted();
    reporter.mainSettled();
    expect(hasTimer()).toBe(true);
    expect(sent).toHaveLength(1);
    fireTimer();
    expect(sent).toHaveLength(2);
    expect(sent[1]).toEqual({ state: "working", app: "pi", message: "1 subagent: scout" });
  });

  it("does not reassert done after mainSettled on an empty fleet", () => {
    const { reporter, sent, hasTimer } = harness();
    reporter.attach("tui");
    reporter.mainSettled();
    expect(hasTimer()).toBe(false);
    expect(sent).toHaveLength(0);
  });

  it("prefers setProgramStatus on the bound terminal", () => {
    const { reporter, sent } = harness();
    const terminalSent: Osc7501Status[] = [];
    reporter.attach("tui");
    reporter.attachTerminal({
      terminal: { setProgramStatus: (status) => terminalSent.push({ ...status }) },
    });
    reporter.onRunsChanged([child("ch_1", "scout")]);
    expect(terminalSent).toEqual([{ state: "working", app: "pi", message: "1 subagent: scout" }]);
    expect(sent).toEqual(terminalSent);
  });

  it("dispose is silent and stops later reports", () => {
    const { reporter, sent, hasTimer } = harness();
    reporter.attach("tui");
    reporter.onRunsChanged([child("ch_1", "scout")]);
    reporter.mainSettled();
    reporter.dispose();
    expect(hasTimer()).toBe(false);
    const n = sent.length;
    reporter.onRunsChanged([child("ch_2", "writer")]);
    reporter.onDecisionPending("ch_2");
    expect(sent).toHaveLength(n);
  });

  it("emits done once and does not re-emit on later attachTerminal/update", () => {
    const { reporter, sent } = harness();
    reporter.attach("tui");
    reporter.onRunsChanged([child("ch_1", "scout")]);
    reporter.onRunsChanged([]);
    expect(sent.filter((s) => s.state === "done")).toHaveLength(1);
    reporter.attachTerminal({ terminal: { setProgramStatus: () => {} } });
    reporter.onRunsChanged([]);
    expect(sent.filter((s) => s.state === "done")).toHaveLength(1);
  });

  it("keeps the terminal across widget unmount so drain still delivers done", () => {
    const { reporter } = harness();
    const terminalSent: Osc7501Status[] = [];
    reporter.attach("tui");
    reporter.attachTerminal({
      terminal: { setProgramStatus: (status) => terminalSent.push({ ...status }) },
    });
    reporter.onRunsChanged([child("ch_1", "scout")]);
    reporter.attachTerminal(null);
    reporter.onRunsChanged([]);
    expect(terminalSent.map((s) => s.state)).toEqual(["working", "done"]);
  });
});
