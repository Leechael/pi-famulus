/** The Storage page of /famulus: what each store under the famulus home holds. */
import { collectStorageReport, type StorageReport, type StorageScanOptions, type Usage } from "../storage-report";
import { wrapTextWithAnsi, type PiTuiInteractive, type PiTuiModule } from "./pi-tui-load";

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1023.95 && unit < units.length - 1) {
    value /= 1024;
    unit++;
  }
  return `${value.toFixed(1)} ${units[unit]}`;
}

function formatAge(ms: number): string {
  if (ms >= 86_400_000) return `${Math.floor(ms / 86_400_000)}d`;
  if (ms >= 3_600_000) return `${Math.floor(ms / 3_600_000)}h`;
  return ms >= 60_000 ? `${Math.floor(ms / 60_000)}m` : "under 1m";
}

/** One line per store, then the total and what the numbers leave out. */
export function formatStorageReport(report: StorageReport, now = Date.now()): string[] {
  const atLeast = (complete: boolean) => (complete ? "" : "≥");
  const row = (label: string, count: string, size = "", ages = "") =>
    `  ${label.padEnd(26)}${count.padStart(9)}  ${size.padStart(10)}  ${ages}`.trimEnd();
  const store = (label: string, usage: Usage) => {
    const age = (ms: number) => formatAge(Math.max(0, now - ms));
    const ages = usage.oldestMs === undefined ? "" : `${age(usage.oldestMs)} / ${age(usage.newestMs!)}`;
    return row(label, `${atLeast(usage.complete)}${usage.count}`, `${atLeast(usage.complete)}${formatBytes(usage.bytes)}`, ages);
  };
  const lines = [
    row("Store", "entries", "disk", "oldest / newest"),
    row("Session directories", `${atLeast(report.sessionDirs.complete)}${report.sessionDirs.count}`),
    store("  empty", report.emptySessions),
    store("  with content", report.sessions),
    store("    of which tasks", report.tasks),
    store("    of which agent records", report.agentRecords),
    store("Control records", report.controlRecords),
    store("Prompts", report.prompts),
    store("Conversation archive", report.archive),
    store("Trash", report.trash),
    row("Total", "", `${atLeast(report.total.complete)}${formatBytes(report.total.bytes)}`),
  ];
  if (report.stopped) {
    const bound = report.stopped === "entries" ? "too many entries" : "it took too long";
    lines.push("", `Partial: the scan stopped early (${bound}); numbers marked ≥ are lower bounds.`);
  }
  const { unreadable } = report;
  if (unreadable.length > 0) {
    const more = unreadable.length > 3 ? ` and ${unreadable.length - 3} more` : "";
    lines.push("", `Not read: ${unreadable.slice(0, 3).join(", ")}${more}`);
  }
  return lines;
}

export interface StoragePageDeps {
  tui: PiTuiModule;
  theme: { fg(color: string, text: string): string };
  requestRender(): void;
}

/** Scans when opened and on `r`; esc stops the scan and returns to the overview. */
export function storagePage(
  deps: StoragePageDeps,
  home: string,
  close: () => void,
  options: Omit<StorageScanOptions, "signal"> = {},
): PiTuiInteractive {
  const { theme } = deps;
  let body: string[] = [];
  let scanning: AbortController | null = null;
  const scan = () => {
    const abort = new AbortController();
    scanning = abort;
    body = [theme.fg("dim", "Scanning…")];
    const finish = (lines: string[]) => {
      if (abort.signal.aborted) return;
      scanning = null;
      body = lines;
      deps.requestRender();
    };
    void collectStorageReport(home, { ...options, signal: abort.signal }).then(
      (report) => finish(formatStorageReport(report)),
      (error: Error) => finish([theme.fg("error", `Scan failed: ${error.message}`)]),
    );
  };
  scan();
  return {
    render: (width) =>
      [theme.fg("accent", "Storage"), theme.fg("dim", home), "", ...body, "", theme.fg("dim", "r refresh · esc back")]
        .flatMap((line) => wrapTextWithAnsi(line, width)),
    invalidate: () => {},
    handleInput: (data) => {
      if (deps.tui.matchesKey(data, "r")) {
        if (!scanning) scan();
      } else if (deps.tui.matchesKey(data, "escape") || deps.tui.matchesKey(data, "ctrl+c")) {
        scanning?.abort();
        close();
      }
    },
  };
}
