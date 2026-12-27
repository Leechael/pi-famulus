/** The Storage page of /famulus: how large the stores under the famulus home are. */
import { MAX_PARKED_AGENTS } from "../storage-report";
import type { StorageReport, StoreUsage } from "../storage-report";
import { wrapTextWithAnsi, type PiTuiInteractive, type PiTuiModule } from "./pi-tui-load";
import { parseDuration } from "../config";
import { readConfig } from "./famulus-settings";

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

function formatStorageAge(ms: number): string {
  const hours = Math.floor(ms / 3_600_000);
  if (hours >= 24) return `${Math.floor(hours / 24)}d`;
  return hours >= 1 ? `${hours}h` : "under 1h";
}

/** `subagentSessionRetention` as configured, or the daemon's default, labelled. */
export function sessionRetentionText(configPath: string): string {
  try {
    const value = readConfig(configPath).subagentSessionRetention;
    if (typeof value === "string" && parseDuration(value) !== undefined) return value.trim();
  } catch {
    // An unreadable config means the daemon runs with its default too.
  }
  return "60d (default)";
}

const count = (n: number, one: string, many = `${one}s`) => `${n.toLocaleString("en-US")} ${n === 1 ? one : many}`;
const bound = (complete: boolean) => (complete ? "" : "at least ");
const usage = (store: StoreUsage, noun = "file") => `${bound(store.complete)}${count(store.files, noun)} · ${formatBytes(store.bytes)}`;

export function formatStorageRows(report: StorageReport, retention: string): [label: string, value: string][] {
  const { archive, control, sessionDirs, logs, trash, total } = report;
  const perSession = (store: StoreUsage) =>
    report.sessionsSkipped ? `not sized (${count(sessionDirs ?? 0, "session directory", "session directories")})` : usage(store);
  return [
    [
      "Subagent session archive",
      `${usage(archive)}${archive.oldestAgeMs === undefined ? "" : ` · oldest ${formatStorageAge(archive.oldestAgeMs)}`} · retention ${retention}`,
    ],
    ["Hosted control records", `${usage(control, "record")} · cap ${MAX_PARKED_AGENTS}`],
    ["Session directories", sessionDirs === null ? "could not be listed" : sessionDirs.toLocaleString("en-US")],
    ["Agent records, transcripts", perSession(report.agentFiles)],
    ["Task artifacts", perSession(report.taskFiles)],
    ["Logs", `${bound(logs.complete)}${formatBytes(logs.bytes)}`],
    ["Pending deletion", `${bound(trash.complete)}${count(trash.entries, "entry", "entries")}`],
    ["Legacy child sessions", usage(report.legacy)],
    ["Home total", `${bound(total.complete)}${formatBytes(total.bytes)}`],
  ];
}

export interface StoragePageDeps {
  tui: PiTuiModule;
  theme: { fg(color: string, text: string): string };
  requestRender(): void;
}

export interface StorageSource {
  home: string;
  legacyDir: string;
  retention: string;
  collect(signal: AbortSignal): Promise<StorageReport>;
}

/** Scans while open; esc stops the scan and returns to the overview. */
export function storagePage(deps: StoragePageDeps, source: StorageSource, close: () => void): PiTuiInteractive {
  const abort = new AbortController();
  const { theme } = deps;
  let body = [theme.fg("dim", "Scanning…")];
  void source.collect(abort.signal).then(
    (report) => {
      if (abort.signal.aborted) return;
      body = formatStorageRows(report, source.retention).map(([label, value]) => `  ${theme.fg("dim", label.padEnd(28))}${value}`);
      body.push("", theme.fg("dim", `Legacy sessions are looked for in ${source.legacyDir}`));
      deps.requestRender();
    },
    (error: Error) => {
      if (abort.signal.aborted) return;
      body = [theme.fg("error", `Scan failed: ${error.message}`)];
      deps.requestRender();
    },
  );
  return {
    render: (width) =>
      [theme.fg("accent", "Storage"), theme.fg("dim", source.home), "", ...body, "", theme.fg("dim", "esc back")]
        .flatMap((line) => wrapTextWithAnsi(line, width)),
    invalidate: () => {},
    handleInput: (data) => {
      if (!deps.tui.matchesKey(data, "escape") && !deps.tui.matchesKey(data, "ctrl+c")) return;
      abort.abort();
      close();
    },
  };
}
