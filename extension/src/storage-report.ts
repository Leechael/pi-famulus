/** How the stores under the famulus home are growing. Read-only. */
import type { Dirent, Stats } from "node:fs";
import { readdir, stat } from "node:fs/promises";
import { join } from "node:path";

export const STORAGE_BUDGET_MS = 3000;
/** Above this many session directories their contents are not sized. */
export const SESSION_SIZING_LIMIT = 5000;
/** The daemon's cap on parked control records (manager/src/gc.rs). */
export const MAX_PARKED_AGENTS = 256;
const STAT_CONCURRENCY = 32;
const SESSION_CONCURRENCY = 8;
/** pi names a child's session file `<timestamp>_<childId>.jsonl`; child ids are `ch_` + 8 hex. */
const CHILD_SESSION_FILE = /_ch_[0-9a-f]{8}\.jsonl$/;

export interface StoreUsage {
  files: number;
  bytes: number;
  /** False when the scan stopped early: the numbers are lower bounds. */
  complete: boolean;
}

export interface StorageReport {
  archive: StoreUsage & { oldestAgeMs?: number };
  /** `files` counts control records; `bytes` includes their prompt files. */
  control: StoreUsage;
  /** Null when `sessions/` could not be listed in time. */
  sessionDirs: number | null;
  /** True when there are too many session directories to size the two stores below. */
  sessionsSkipped: boolean;
  agentFiles: StoreUsage;
  taskFiles: StoreUsage;
  logs: StoreUsage;
  trash: { entries: number; complete: boolean };
  legacy: StoreUsage;
  total: StoreUsage;
}

export interface StorageScanOptions {
  now?: () => number;
  budgetMs?: number;
  sessionLimit?: number;
  signal?: AbortSignal;
}

export async function collectStorageReport(home: string, legacyDir: string, opts: StorageScanOptions = {}): Promise<StorageReport> {
  const now = opts.now ?? Date.now;
  const startedAt = now();
  const deadline = startedAt + (opts.budgetMs ?? STORAGE_BUDGET_MS);
  const stopped = () => opts.signal?.aborted === true || now() > deadline;

  const empty = (): StoreUsage => ({ files: 0, bytes: 0, complete: true });
  const report: StorageReport = {
    archive: empty(), control: empty(), sessionDirs: 0, sessionsSkipped: false, agentFiles: empty(), taskFiles: empty(),
    logs: empty(), trash: { entries: 0, complete: true }, legacy: empty(), total: empty(),
  };
  const add = (store: StoreUsage, info: Stats) => {
    store.files++;
    store.bytes += info.size;
  };
  const toTotal = (info: Stats) => add(report.total, info);
  /** A scan that fed `stores` (and the total) ended early. */
  const mark = (complete: boolean, ...stores: { complete: boolean }[]) => {
    if (complete) return;
    for (const store of [...stores, report.total]) store.complete = false;
  };

  if (opts.signal?.aborted) {
    const stores = [report.archive, report.control, report.agentFiles, report.taskFiles, report.logs, report.trash, report.legacy, report.total];
    for (const store of stores) store.complete = false;
    return { ...report, sessionDirs: null };
  }

  const read = async (dir: string): Promise<{ entries: Dirent[]; complete: boolean }> => {
    try {
      return { entries: await readdir(dir, { withFileTypes: true }), complete: true };
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code;
      return { entries: [], complete: code === "ENOENT" || code === "ENOTDIR" };
    }
  };
  const list = async (dir: string) => (stopped() ? { entries: [] as Dirent[], complete: false } : read(dir));
  /** Symlinks are neither files nor directories here, so nothing outside is followed. */
  const names = (entries: Dirent[], kind: "file" | "dir") =>
    entries.filter((e) => (kind === "file" ? e.isFile() : e.isDirectory())).map((e) => e.name);

  const sizeFiles = async (dir: string, files: string[], visit: (info: Stats, name: string) => void): Promise<boolean> => {
    let complete = true;
    for (let i = 0; i < files.length; i += STAT_CONCURRENCY) {
      if (stopped()) return false;
      await Promise.all(files.slice(i, i + STAT_CONCURRENCY).map(async (name) => {
        try {
          visit(await stat(join(dir, name)), name);
        } catch (error) {
          // Gone since it was listed: skip it.
          if ((error as NodeJS.ErrnoException).code !== "ENOENT") complete = false;
        }
      }));
    }
    return complete;
  };
  const walk = async (
    dir: string,
    visit: (info: Stats, name: string) => void,
    listing?: { entries: Dirent[]; complete: boolean },
  ): Promise<boolean> => {
    const { entries, complete: listed } = listing ?? (await list(dir));
    let complete = (await sizeFiles(dir, names(entries, "file"), visit)) && listed;
    for (const sub of names(entries, "dir")) complete = (await walk(join(dir, sub), visit)) && complete;
    return complete;
  };

  // One readdir, always: the count matters most when nothing else can be sized.
  const sessionsRoot = join(home, "sessions");
  const sessions = await read(sessionsRoot);
  const sessionNames = names(sessions.entries, "dir");
  report.sessionDirs = sessions.complete ? sessionNames.length : null;

  const top = await list(home);
  const isLog = (name: string) => name.startsWith("manager.log") || name.startsWith("events.jsonl");
  mark(top.complete, report.logs);
  mark(await sizeFiles(home, names(top.entries, "file"), (info, name) => {
    toTotal(info);
    if (isLog(name)) add(report.logs, info);
  }), report.logs);

  const agentsDir = join(home, "agents");
  const agents = await list(agentsDir);
  mark(agents.complete, report.control, report.archive);
  mark(await sizeFiles(agentsDir, names(agents.entries, "file"), (info, name) => {
    toTotal(info);
    if (name.endsWith(".json")) add(report.control, info);
  }), report.control);
  for (const sub of names(agents.entries, "dir")) {
    if (sub === "prompts") {
      mark(await walk(join(agentsDir, sub), (info, name) => {
        toTotal(info);
        if (name.endsWith(".md")) report.control.bytes += info.size;
      }), report.control);
    } else if (sub === "sessions") {
      mark(await walk(join(agentsDir, sub), (info) => {
        toTotal(info);
        add(report.archive, info);
        const age = Math.max(0, startedAt - info.mtimeMs);
        report.archive.oldestAgeMs = Math.max(report.archive.oldestAgeMs ?? 0, age);
      }), report.archive);
    } else {
      mark(await walk(join(agentsDir, sub), toTotal));
    }
  }

  mark(sessions.complete, report.agentFiles, report.taskFiles);
  mark(await sizeFiles(sessionsRoot, names(sessions.entries, "file"), toTotal));
  if (sessionNames.length > (opts.sessionLimit ?? SESSION_SIZING_LIMIT)) {
    report.sessionsSkipped = true;
    mark(false, report.agentFiles, report.taskFiles);
  } else {
    const sizeSession = async (session: string) => {
      const dir = join(sessionsRoot, session);
      const inside = await list(dir);
      mark(inside.complete, report.agentFiles, report.taskFiles);
      mark(await sizeFiles(dir, names(inside.entries, "file"), toTotal));
      for (const sub of names(inside.entries, "dir")) {
        const store = sub === "agents" ? report.agentFiles : sub === "tasks" ? report.taskFiles : undefined;
        mark(await walk(join(dir, sub), (info) => {
          toTotal(info);
          if (store) add(store, info);
        }), ...(store ? [store] : []));
      }
    };
    for (let i = 0; i < sessionNames.length; i += SESSION_CONCURRENCY) {
      if (stopped()) {
        mark(false, report.agentFiles, report.taskFiles);
        break;
      }
      await Promise.all(sessionNames.slice(i, i + SESSION_CONCURRENCY).map(sizeSession));
    }
  }

  for (const sub of names(top.entries, "dir")) {
    if (sub !== "agents" && sub !== "sessions" && sub !== "trash") mark(await walk(join(home, sub), toTotal));
  }

  const trashDir = join(home, "trash");
  const trash = await list(trashDir);
  report.trash = { entries: trash.entries.length, complete: trash.complete };
  mark(trash.complete);
  mark(await walk(trashDir, toTotal, trash));

  // Outside the home, so not part of the total: its own completeness only.
  // Last, so that a large one cannot spend the budget of the home's stores.
  const addLegacy = (info: Stats) => add(report.legacy, info);
  const sizeLegacy = async (dir: string, entries: Dirent[]) =>
    sizeFiles(dir, names(entries, "file").filter((name) => CHILD_SESSION_FILE.test(name)), addLegacy);
  const legacy = await list(legacyDir);
  let legacyComplete = (await sizeLegacy(legacyDir, legacy.entries)) && legacy.complete;
  for (const sub of names(legacy.entries, "dir")) {
    const inner = await list(join(legacyDir, sub));
    legacyComplete = (await sizeLegacy(join(legacyDir, sub), inner.entries)) && inner.complete && legacyComplete;
  }
  report.legacy.complete = legacyComplete;
  return report;
}
