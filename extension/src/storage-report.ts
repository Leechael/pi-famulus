/**
 * What each store under the famulus home holds and how much disk it uses.
 * Read-only. A store directory that is a link is read through it, as the daemon
 * reads it; no other link is followed.
 */
import type { Dirent, Stats } from "node:fs";
import { lstat, opendir } from "node:fs/promises";
import { join } from "node:path";

/** A scan stops after looking at this many entries, or after this long. */
export const STORAGE_MAX_ENTRIES = 200_000;
export const STORAGE_BUDGET_MS = 5000;
/** Stats, and session directories, in flight at once. */
const BATCH = 32;

export interface Usage {
  count: number;
  bytes: number;
  /** Modification times of the counted entries. */
  oldestMs?: number;
  newestMs?: number;
  /** False when part of the store was not read: the numbers are lower bounds. */
  complete: boolean;
}

export interface StorageReport {
  /** Every session directory; `emptySessions` and `sessions` split those looked into. */
  sessionDirs: { count: number; complete: boolean };
  emptySessions: Usage;
  /** With a task or an agent record; `bytes` is the whole directory, the next two stores included. */
  sessions: Usage;
  tasks: Usage;
  agentRecords: Usage;
  controlRecords: Usage;
  prompts: Usage;
  archive: Usage;
  trash: Usage;
  /** Every file under the home. */
  total: Usage;
  /** Directories that could not be read, relative to the home. */
  unreadable: string[];
  /** Set when a bound ended the scan early. */
  stopped?: "entries" | "time";
}

export interface StorageScanOptions {
  maxEntries?: number;
  budgetMs?: number;
  now?: () => number;
  signal?: AbortSignal;
}

const diskBytes = (info: Stats) => (info.blocks ? info.blocks * 512 : info.size);

function add(store: Usage, bytes: number, mtimeMs?: number): void {
  store.count++;
  store.bytes += bytes;
  if (mtimeMs === undefined) return;
  store.oldestMs = Math.min(store.oldestMs ?? mtimeMs, mtimeMs);
  store.newestMs = Math.max(store.newestMs ?? mtimeMs, mtimeMs);
}

export async function collectStorageReport(home: string, opts: StorageScanOptions = {}): Promise<StorageReport> {
  const now = opts.now ?? Date.now;
  const deadline = now() + (opts.budgetMs ?? STORAGE_BUDGET_MS);
  let left = opts.maxEntries ?? STORAGE_MAX_ENTRIES;

  const usage = (): Usage => ({ count: 0, bytes: 0, complete: true });
  const report: StorageReport = {
    sessionDirs: { count: 0, complete: true }, emptySessions: usage(), sessions: usage(), tasks: usage(), agentRecords: usage(),
    controlRecords: usage(), prompts: usage(), archive: usage(), trash: usage(), total: usage(), unreadable: [],
  };
  const incomplete = (stores: { complete: boolean }[]) => {
    for (const store of [...stores, report.total]) store.complete = false;
  };

  /** How many of `wanted` entries may still be looked at; 0 ends the scan. */
  const take = (wanted: number): number => {
    if (opts.signal?.aborted) return 0;
    if (now() > deadline) {
      report.stopped ??= "time";
      return 0;
    }
    const granted = Math.min(wanted, left);
    left -= granted;
    if (granted < wanted) report.stopped ??= "entries";
    return granted;
  };

  /**
   * Hand the entries of `<home>/<rel>` to `visit`, a batch at a time.
   * False when some were not handed over; `stores` are then lower bounds.
   */
  const list = async (rel: string, stores: Usage[], visit: (batch: Dirent[]) => Promise<boolean>): Promise<boolean> => {
    try {
      let complete = true;
      let batch: Dirent[] = [];
      const flush = async () => {
        const granted = take(batch.length);
        if (granted > 0 && !(await visit(batch.slice(0, granted)))) complete = false;
        const whole = granted === batch.length;
        batch = [];
        return whole;
      };
      // Leaving the loop early closes the directory.
      for await (const entry of await opendir(join(home, rel))) {
        batch.push(entry);
        if (batch.length === BATCH && !(await flush())) {
          incomplete(stores);
          return false;
        }
      }
      if (batch.length > 0 && !(await flush())) complete = false;
      if (!complete) incomplete(stores);
      return complete;
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code;
      if (code === "ENOENT" || code === "ENOTDIR") return true;
      report.unreadable.push(rel || ".");
      incomplete(stores);
      return false;
    }
  };

  /** Null when the entry is gone, or (with `stores` marked) cannot be read. */
  const look = async (rel: string, stores: Usage[]): Promise<Stats | null> => {
    try {
      return await lstat(join(home, rel));
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT") {
        report.unreadable.push(rel);
        incomplete(stores);
      }
      return null;
    }
  };

  type Visit = (name: string, info: Stats) => void;

  /** Look at the files of one batch, each also counted into the total. */
  const visitFiles = (rel: string, batch: Dirent[], stores: Usage[], visit: Visit) =>
    Promise.all(batch.filter((e) => e.isFile()).map(async (e) => {
      const info = await look(join(rel, e.name), stores);
      if (!info) return;
      add(report.total, diskBytes(info), info.mtimeMs);
      visit(e.name, info);
    }));

  /** Every file below `rel`. */
  const walk = (rel: string, stores: Usage[], visit: Visit): Promise<boolean> =>
    list(rel, stores, async (batch) => {
      let complete = true;
      await visitFiles(rel, batch, stores, visit);
      for (const e of batch) {
        if (e.isDirectory()) complete = (await walk(join(rel, e.name), stores, visit)) && complete;
      }
      return complete;
    });
  const counted = (store: Usage, accept: (name: string) => boolean = () => true): Visit => (name, info) => {
    if (accept(name)) add(store, diskBytes(info), info.mtimeMs);
    else store.bytes += diskBytes(info);
  };
  const isRecord = (name: string) => name.endsWith(".json");

  const sessionStores = [report.emptySessions, report.sessions, report.tasks, report.agentRecords];

  /** Sort one session directory into empty or with content, and size it. */
  const scanSession = async (name: string): Promise<void> => {
    const rel = join("sessions", name);
    const either = [report.emptySessions, report.sessions];
    let bytes = 0;
    let newest: number | undefined;
    let content = false;
    const seen = (info: Stats) => {
      bytes += diskBytes(info);
      newest = Math.max(newest ?? info.mtimeMs, info.mtimeMs);
    };
    const complete = await list(rel, sessionStores, async (batch) => {
      let whole = true;
      await visitFiles(rel, batch, either, (_name, info) => seen(info));
      for (const e of batch.filter((entry) => entry.isDirectory())) {
        const store = e.name === "tasks" ? report.tasks : e.name === "agents" ? report.agentRecords : undefined;
        const visit = store && counted(store, isRecord);
        whole = (await walk(join(rel, e.name), store ? [...either, store] : either, (file, info) => {
          seen(info);
          if (!visit) return;
          content ||= isRecord(file);
          visit(file, info);
        })) && whole;
      }
      return whole;
    });
    // Partly unread and no record found: not known to be empty.
    if (!content && !complete) return;
    // A directory without files is as old as itself.
    newest ??= (await look(rel, either))?.mtimeMs;
    add(content ? report.sessions : report.emptySessions, bytes, newest);
  };

  const agentStores = [report.controlRecords, report.prompts, report.archive];
  const allStores = [...agentStores, ...sessionStores, report.sessionDirs, report.trash];

  /** The files directly in `rel`; the other entries are collected into `rest`. */
  const files = (rel: string, stores: Usage[], visit: Visit, rest: Dirent[]) =>
    list(rel, stores, async (batch) => {
      await visitFiles(rel, batch, stores, visit);
      rest.push(...batch.filter((e) => !e.isFile()));
      return true;
    });

  // Smallest stores first, so that many session directories cannot spend the
  // bounds before the others are read.
  const top: Dirent[] = [];
  await files("", [...agentStores, ...sessionStores, report.trash], () => {}, top);

  const agents: Dirent[] = [];
  await files("agents", agentStores, (name, info) => {
    if (isRecord(name)) add(report.controlRecords, diskBytes(info), info.mtimeMs);
  }, agents);
  for (const e of agents) {
    const store = e.name === "prompts" ? report.prompts : e.name === "sessions" ? report.archive : undefined;
    const rel = join("agents", e.name);
    if (store) await walk(rel, [store], counted(store));
    else if (e.isDirectory()) await walk(rel, [], () => {});
  }

  // Trash entries are what was moved there; their size is everything below.
  await list("trash", [report.trash], async (batch) => {
    let whole = true;
    for (const e of batch) {
      const rel = join("trash", e.name);
      const info = await look(rel, [report.trash]);
      if (!info) continue;
      add(report.trash, 0, info.mtimeMs);
      const size = (file: Stats) => {
        report.trash.bytes += diskBytes(file);
      };
      if (info.isDirectory()) whole = (await walk(rel, [report.trash], (_name, file) => size(file))) && whole;
      else if (info.isFile()) {
        add(report.total, diskBytes(info), info.mtimeMs);
        size(info);
      }
    }
    return whole;
  });

  // Every name is listed, outside the bounds: how many session directories
  // there are matters most when they cannot all be looked into.
  const sessions: string[] = [];
  /** Files beside them belong to no session but take disk. */
  const strays: Dirent[] = [];
  try {
    for await (const e of await opendir(join(home, "sessions"))) {
      if (opts.signal?.aborted) break;
      if (e.isDirectory()) sessions.push(e.name);
      else if (e.isFile()) strays.push(e);
    }
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code !== "ENOENT" && code !== "ENOTDIR") {
      report.unreadable.push("sessions");
      incomplete([...sessionStores, report.sessionDirs]);
    }
  }
  report.sessionDirs.count = sessions.length;
  for (let i = 0; i < sessions.length; i += BATCH) {
    const batch = sessions.slice(i, i + BATCH);
    const granted = take(batch.length);
    await Promise.all(batch.slice(0, granted).map(scanSession));
    if (granted < batch.length) {
      incomplete(sessionStores);
      break;
    }
  }
  await visitFiles("sessions", strays.slice(0, take(strays.length)), [], () => {});

  for (const e of top) {
    if (e.isDirectory() && !["agents", "sessions", "trash"].includes(e.name)) await walk(e.name, [], () => {});
  }

  if (opts.signal?.aborted) incomplete(allStores);
  return report;
}
