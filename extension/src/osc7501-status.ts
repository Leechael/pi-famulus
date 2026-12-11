/**
 * OSC 7501 Program Status for the subagent fleet.
 *
 * Pi core already reports the main loop via `tui.terminal.setProgramStatus`
 * (gated on the terminal's OSC 7501 capability query). This reporter is a
 * second writer for the same channel: while the fleet is non-empty it
 * publishes blocked/working, reasserts after `agent_settled` so pi core's
 * turn-end `done` does not stick, and stays silent otherwise so pi core owns
 * the sequence when no subagent is live.
 *
 * Warm idle hosted children are not "working". `need_decision` is blocked
 * with `kind: "question"`. The one-shot `done` is only emitted when the
 * fleet drains while the main loop is idle.
 */
export const OSC7501_APP = "pi";
export const OSC7501_REASSERT_MS = 100;

export type Osc7501State = "blocked" | "working" | "done";

export interface Osc7501Status {
  state: Osc7501State;
  app: typeof OSC7501_APP;
  kind?: "question";
  message?: string;
}

export interface Osc7501Child {
  childId: string;
  name: string;
  status: string;
}

export interface Osc7501Terminal {
  setProgramStatus?: (status: Osc7501Status) => void;
}

export interface Osc7501Tui {
  terminal?: Osc7501Terminal;
}

export interface Osc7501StatusDeps {
  setTimeoutFn?: (fn: () => void, ms: number) => unknown;
  clearTimeoutFn?: (handle: unknown) => void;
  /** Test seam: every published status (not called when silent). */
  emit?: (status: Osc7501Status) => void;
}

function isLive(status: string): boolean {
  return status === "pending" || status === "running";
}

function sanitize(text: string): string {
  return text.replace(/[\u0000-\u001f\u007f-\u009f]+/g, " ").replace(/\s+/g, " ").trim();
}

/** `\x1b]7501;state=...:app=pi[:kind=question][:msg=<base64>]\x1b\\` */
export function encodeOsc7501(status: Osc7501Status): string {
  const parts = [`state=${status.state}`, `app=${status.app}`];
  if (status.kind) parts.push(`kind=${status.kind}`);
  if (status.message) parts.push(`msg=${Buffer.from(status.message, "utf8").toString("base64")}`);
  return `\x1b]7501;${parts.join(":")}\x1b\\`;
}

export class Osc7501StatusReporter {
  private readonly setTimeoutFn: (fn: () => void, ms: number) => unknown;
  private readonly clearTimeoutFn: (handle: unknown) => void;
  private readonly emitHook?: (status: Osc7501Status) => void;

  private active = false;
  private disposed = false;
  private fleet = new Map<string, Osc7501Child>();
  private decisions = new Map<string, string>();
  private lastSentKey: string | undefined;
  private reportedActive = false;
  private reassertTimer: unknown;
  private mainActive = false;
  private terminal: Osc7501Terminal | null = null;

  constructor(deps: Osc7501StatusDeps = {}) {
    this.setTimeoutFn = deps.setTimeoutFn ?? ((fn, ms) => {
      const t = setTimeout(fn, ms);
      (t as { unref?: () => void }).unref?.();
      return t;
    });
    this.clearTimeoutFn = deps.clearTimeoutFn ?? ((h) => clearTimeout(h as Parameters<typeof clearTimeout>[0]));
    this.emitHook = deps.emit;
  }

  /**
   * Only the root TUI session reports. RPC/hosted children and print mode
   * must never write OSC 7501 (their stdio is not a capable terminal).
   */
  attach(mode: string | undefined): boolean {
    this.active = !this.disposed && mode === "tui";
    if (this.active) this.update(true);
    return this.active;
  }

  /** Prefer pi-tui's capability-gated writer when the fleet widget mounts. */
  attachTerminal(tui: Osc7501Tui | null): void {
    // The process terminal outlives the fleet widget; ignore unmount/null so
    // a trailing `done` can still reach setProgramStatus.
    if (!tui?.terminal) return;
    this.terminal = tui.terminal;
    if (this.active && this.terminal.setProgramStatus) this.update(true);
  }

  onRunsChanged(children: Osc7501Child[]): void {
    this.fleet = new Map(
      children.filter((c) => isLive(c.status)).map((c) => [c.childId, { ...c, name: sanitize(c.name) || c.childId }]),
    );
    for (const childId of [...this.decisions.keys()]) {
      if (!this.fleet.has(childId)) this.decisions.delete(childId);
    }
    if (this.fleet.size === 0 && this.decisions.size === 0 && this.mainActive) {
      this.reportedActive = false;
    }
    this.update(false);
  }

  onDecisionPending(childId: string, name?: string): void {
    const label = sanitize(name ?? this.fleet.get(childId)?.name ?? childId) || childId;
    this.decisions.set(childId, `${label} needs a decision`);
    this.update(false);
  }

  onDecisionCleared(childId: string): void {
    if (!this.decisions.delete(childId)) return;
    this.update(false);
  }

  mainStarted(): void {
    this.mainActive = true;
    if (this.reassertTimer !== undefined) {
      this.clearTimeoutFn(this.reassertTimer);
      this.reassertTimer = undefined;
    }
  }

  /** Reassert after pi core's turn-end `done` so a live fleet keeps working/blocked. */
  mainSettled(): void {
    this.mainActive = false;
    if (!this.active || this.disposed) return;
    const want = this.compute();
    if (want === null || want.state === "done") return;
    if (this.reassertTimer !== undefined) return;
    this.reassertTimer = this.setTimeoutFn(() => {
      this.reassertTimer = undefined;
      this.update(true);
    }, OSC7501_REASSERT_MS);
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    if (this.reassertTimer !== undefined) {
      this.clearTimeoutFn(this.reassertTimer);
      this.reassertTimer = undefined;
    }
    this.active = false;
    this.terminal = null;
  }

  private compute(): Osc7501Status | null {
    const decision = this.decisions.values().next().value;
    if (decision !== undefined) {
      return { state: "blocked", app: OSC7501_APP, kind: "question", message: decision };
    }
    if (this.fleet.size > 0) {
      const names = [...this.fleet.values()].map((c) => c.name);
      const n = names.length;
      return {
        state: "working",
        app: OSC7501_APP,
        message: `${n} subagent${n === 1 ? "" : "s"}: ${names.join(", ")}`,
      };
    }
    if (this.reportedActive && !this.mainActive) {
      return { state: "done", app: OSC7501_APP };
    }
    return null;
  }

  private update(force: boolean): void {
    if (!this.active || this.disposed) return;
    const want = this.compute();
    if (!want) return;
    const key = `${want.state}:${want.kind ?? ""}:${want.message ?? ""}`;
    if (!force && key === this.lastSentKey) return;
    this.lastSentKey = key;
    this.reportedActive = want.state !== "done";
    this.emitHook?.(want);
    this.terminal?.setProgramStatus?.(want);
  }
}

