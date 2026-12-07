/**
 * Herdr pane status reporting for the subagent fleet.
 *
 * Herdr learns a pane's agent status over its unix socket: reporters call
 * `pane.report_agent` / `pane.report_metadata` with a `source` and a pane-wide
 * monotonically increasing `seq`. A report whose seq is not greater than the
 * last applied one is silently dropped; last writer wins. Pi's own Herdr
 * integration (source `herdr:pi`) reports only the main loop, so a session
 * whose fleet outlives its turn reads `done` while subagents still run.
 * (Verified against herdr server 0.9.3: OSC 7501 is neither answered nor
 * parsed, and reported `idle` after `working` is rendered as `done`.)
 *
 * This reporter is a second source (`pi-famulus`) that reports the combined
 * state while the fleet is non-empty and stays silent otherwise:
 *
 *   a child waits for a decision   -> blocked ("<name> needs a decision")
 *   any child pending/running      -> working ("N subagents: name1, name2")
 *   the fleet just drained         -> idle, once (herdr renders working→idle
 *                                     as `done`, firing its completion
 *                                     notification)
 *
 * Pi's integration reports the turn's end at `agent_settled`; the reporter
 * reasserts the fleet state REASSERT_DELAY_MS later (`mainSettled`) so its
 * write wins the seq gate. Reports are fire-and-forget: herdr absent or slow
 * never blocks the session.
 *
 * User dialogs are not an input: pi core keeps its blocked state private (the
 * `herdr:blocked` bus event the stock integration listens for has no emitter),
 * so while a dialog waits and the fleet is empty the pane keeps whatever
 * `herdr:pi` last said — the same gap the stock integration has.
 */
import { createConnection } from "node:net";

export const HERDR_STATUS_SOURCE = "pi-famulus";

/** How long after `agent_settled` the fleet state is reasserted, so the stock
 * integration's `idle` (rendered `done`) lands first and loses the seq gate. */
const REASSERT_DELAY_MS = 100;
/** One socket attempt per report. */
const SEND_TIMEOUT_MS = 800;
/** Status/messages are display copy; control characters are stripped. */
const MAX_MESSAGE_CHARS = 120;

export interface HerdrFleetChild {
  childId: string;
  name: string;
  status: string; // "pending" | "running"
}

export interface HerdrStatusDeps {
  env?: NodeJS.ProcessEnv;
  now?: () => number;
  setTimeoutFn?: (fn: () => void, ms: number) => unknown;
  clearTimeoutFn?: (handle: unknown) => void;
  /** Sends one JSON-RPC line; resolves false when herdr is absent/slow. */
  send?: (socketPath: string, request: unknown) => Promise<boolean>;
  log?: (note: string, fields?: Record<string, unknown>) => void;
}

function defaultSend(socketPath: string, request: unknown): Promise<boolean> {
  const endpoint =
    process.platform === "win32" ? `\\\\.\\pipe\\${socketPath}` : socketPath;
  return new Promise((resolve) => {
    let done = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const finish = (ok: boolean) => {
      if (done) return;
      done = true;
      if (timer) clearTimeout(timer);
      socket.destroy();
      resolve(ok);
    };
    const socket = createConnection(endpoint);
    socket.on("error", () => finish(false));
    socket.on("connect", () =>
      socket.write(`${JSON.stringify(request)}\n`),
    );
    socket.on("data", () => finish(true));
    socket.on("end", () => finish(false));
    timer = setTimeout(() => finish(false), SEND_TIMEOUT_MS);
    timer.unref?.();
  });
}

function sanitize(text: string): string {
  const clean = text.replace(/[\u0000-\u001f\u007f-\u009f]+/g, " ").replace(/\s+/g, " ").trim();
  return clean.length > MAX_MESSAGE_CHARS ? `${clean.slice(0, MAX_MESSAGE_CHARS - 1)}…` : clean;
}

export class HerdrStatusReporter {
  private readonly env: NodeJS.ProcessEnv;
  private readonly now: () => number;
  private readonly setTimeoutFn: (fn: () => void, ms: number) => unknown;
  private readonly clearTimeoutFn: (handle: unknown) => void;
  private readonly send: (socketPath: string, request: unknown) => Promise<boolean>;
  private readonly log?: (note: string, fields?: Record<string, unknown>) => void;

  private active = false;
  private disposed = false;
  /** Live children (pending/running), insertion order: childId -> info. */
  private fleet = new Map<string, HerdrFleetChild>();
  /** Children waiting on a decision: childId -> display label. */
  private decisions = new Map<string, string>();
  private lastSentKey: string | undefined;
  private metadataSent = false;
  private lastMetadataKey: string | undefined;
  private lastSeq = 0;
  private idCounter = 0;
  private reassertTimer: unknown;
  private mainActive = false;

  constructor(deps: HerdrStatusDeps = {}) {
    this.env = deps.env ?? process.env;
    this.now = deps.now ?? (() => Date.now());
    this.setTimeoutFn = deps.setTimeoutFn ?? ((fn, ms) => {
      const t = setTimeout(fn, ms);
      (t as { unref?: () => void }).unref?.();
      return t;
    });
    this.clearTimeoutFn = deps.clearTimeoutFn ?? ((h) => clearTimeout(h as Parameters<typeof clearTimeout>[0]));
    this.send = deps.send ?? defaultSend;
    this.log = deps.log;
  }

  /**
   * Gate the reporter on the pane environment and session mode. Returns
   * whether reporting is on. Mirrors the stock integration: the pane must
   * have been prepared by herdr (HERDR_ENV=1 + socket + pane id) and only the
   * root TUI session reports — RPC child sessions must never write to the
   * parent's pane (their env is also stripped at spawn, see hosted-session).
   */
  attach(mode: string | undefined): boolean {
    this.active =
      !this.disposed &&
      this.env.HERDR_ENV === "1" &&
      typeof this.env.HERDR_SOCKET_PATH === "string" &&
      this.env.HERDR_SOCKET_PATH.length > 0 &&
      typeof this.env.HERDR_PANE_ID === "string" &&
      this.env.HERDR_PANE_ID.length > 0 &&
      mode === "tui";
    if (this.active) this.update(true);
    return this.active;
  }

  /** Replace the fleet view with the registry's active children. */
  refresh(children: HerdrFleetChild[]): void {
    this.fleet = new Map(children.map((c) => [c.childId, c]));
    // A decision outliving its child (settled while waiting) is dropped here.
    for (const childId of [...this.decisions.keys()]) {
      if (!this.fleet.has(childId)) this.decisions.delete(childId);
    }
    this.update(false);
  }

  /** A child is waiting on a parent decision (contact_supervisor need_decision). */
  decisionPending(childId: string): void {
    this.decisions.set(childId, sanitize(`${this.displayName(childId)} needs a decision`));
    this.update(false);
  }

  /** A child is waiting in a UI dialog (select/confirm/input/editor). */
  decisionPendingUi(childId: string, method: string): void {
    this.decisions.set(childId, sanitize(`${this.displayName(childId)} is waiting for a ${method}`));
    this.update(false);
  }

  decisionResolved(childId: string): void {
    if (!this.decisions.delete(childId)) return;
    this.update(false);
  }

  /** The main loop started a run. */
  mainStarted(): void {
    this.mainActive = true;
    if (this.reassertTimer !== undefined) {
      this.clearTimeoutFn(this.reassertTimer);
      this.reassertTimer = undefined;
    }
  }

  /** The main loop settled: reassert the fleet state after the stock
   * integration's report lands, so the pane does not read done while the
   * fleet still runs. */
  mainSettled(): void {
    this.mainActive = false;
    if (!this.active || this.disposed) return;
    if (this.compute() === null) return;
    if (this.reassertTimer !== undefined) return;
    this.reassertTimer = this.setTimeoutFn(() => {
      this.reassertTimer = undefined;
      // Force: the combined state is unchanged, but herdr:pi just overwrote
      // the pane with its main-loop-only view.
      this.update(true);
    }, REASSERT_DELAY_MS);
  }

  /** Stop reporting. Pending metadata is cleared so a stale fleet does not
   * outlive the session; no idle is sent (a /reload must not read as done). */
  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    if (this.reassertTimer !== undefined) {
      this.clearTimeoutFn(this.reassertTimer);
      this.reassertTimer = undefined;
    }
    if (this.active && this.metadataSent) {
      this.metadataSent = false;
      this.deliver({
        id: this.nextId(),
        method: "pane.report_metadata",
        params: {
          pane_id: this.env.HERDR_PANE_ID,
          source: HERDR_STATUS_SOURCE,
          clear_state_labels: true,
          tokens: { fleet: null, fleet_active: null, fleet_blocked: null },
          seq: this.nextSeq(),
        },
      });
    }
    this.active = false;
  }

  // -------------------------------------------------------------------------

  private displayName(childId: string): string {
    return this.fleet.get(childId)?.name ?? childId;
  }

  private compute(): { state: "blocked" | "working" | "idle"; message: string } | null {
    const decision = this.decisions.values().next().value;
    if (decision !== undefined) return { state: "blocked", message: decision };
    if (this.fleet.size > 0) {
      const names = [...this.fleet.values()].map((c) => c.name);
      const n = names.length;
      return {
        state: "working",
        message: sanitize(`${n} subagent${n === 1 ? "" : "s"}: ${names.join(", ")}`),
      };
    }
    // Fleet just drained: one idle report turns the pane's working into
    // herdr's `done` completion signal. Dedup keeps it to once per drain.
    // While the main loop is running the pane's working is correct and owned
    // by herdr:pi — stay silent rather than flashing done mid-turn.
    if (this.lastSentKey !== undefined && !this.mainActive) return { state: "idle", message: "subagents finished" };
    return null;
  }

  private update(force: boolean): void {
    if (!this.active || this.disposed) return;
    const want = this.compute();
    if (want) {
      const key = `${want.state}:${want.message}`;
      if (force || key !== this.lastSentKey) {
        this.lastSentKey = key;
        this.deliver({
          id: this.nextId(),
          method: "pane.report_agent",
          params: {
            pane_id: this.env.HERDR_PANE_ID,
            source: HERDR_STATUS_SOURCE,
            agent: "pi",
            state: want.state,
            message: want.message,
            seq: this.nextSeq(),
          },
        });
      }
    }
    this.syncMetadata(want);
  }

  private syncMetadata(want: { state: string; message: string } | null): void {
    if (this.fleet.size === 0 && this.decisions.size === 0) {
      if (!this.metadataSent) return;
      this.metadataSent = false;
      this.lastMetadataKey = undefined;
      this.deliver({
        id: this.nextId(),
        method: "pane.report_metadata",
        params: {
          pane_id: this.env.HERDR_PANE_ID,
          source: HERDR_STATUS_SOURCE,
          clear_state_labels: true,
          tokens: { fleet: null, fleet_active: null, fleet_blocked: null },
          seq: this.nextSeq(),
        },
      });
      return;
    }
    const running = [...this.fleet.values()].filter((c) => c.status === "running").length;
    const tokens: Record<string, string> = {
      fleet: String(this.fleet.size),
      fleet_active: String(running),
      fleet_blocked: String(this.decisions.size),
    };
    const labels =
      want && want.state !== "idle" ? { [want.state]: want.message } : {};
    const key = JSON.stringify({ tokens, labels });
    if (key === this.lastMetadataKey) return;
    this.lastMetadataKey = key;
    this.metadataSent = true;
    this.deliver({
      id: this.nextId(),
      method: "pane.report_metadata",
      params: {
        pane_id: this.env.HERDR_PANE_ID,
        source: HERDR_STATUS_SOURCE,
        state_labels: labels,
        tokens,
        seq: this.nextSeq(),
      },
    });
  }

  /** Pane-wide monotonically increasing seq, on the stock integration's
   * Date.now()*1000 scale. Writes at the same instant collide on the base;
   * the +1 keeps ours strictly increasing, and never more than a few µs ahead
   * of wall clock, so a later herdr:pi report still wins after we go silent. */
  private nextSeq(): number {
    const base = Math.floor(this.now()) * 1000;
    this.lastSeq = Math.max(this.lastSeq + 1, base);
    return this.lastSeq;
  }

  private nextId(): string {
    return `${HERDR_STATUS_SOURCE}:${Math.floor(this.now())}:${++this.idCounter}`;
  }

  private deliver(request: unknown): void {
    const socketPath = this.env.HERDR_SOCKET_PATH;
    if (!socketPath) return;
    void this.send(socketPath, request).then((ok) => {
      if (!ok) this.log?.("send-failed");
    }).catch(() => {});
  }
}
