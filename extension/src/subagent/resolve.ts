/**
 * The one reading of `run_id` / `child_id` for the subagent tool's actions.
 *
 * A run is the union of what the registry holds and what the session's records
 * say: eviction, a restart or a resume of one child leaves part of a run only
 * on disk. Nothing here spawns, adopts or writes.
 */
import { isChildId } from "./agent-records";
import type { RunRecord } from "./registry";
import { runStatusOf } from "./stored-run";

export interface ResolveSources {
  held: () => readonly RunRecord[];
  /** This session's recorded runs. Reading them scans the records directory. */
  recorded?: () => readonly RunRecord[];
}

export interface Resolved {
  /** Every child of the run, the held state winning over the recorded one. */
  run: RunRecord;
  /** The child `childId` named; unset when none was named. */
  childId?: string;
}

/**
 * Undefined for an unknown `runId`, or when neither id is given. Throws for a
 * child that does not exist and for a name more than one child has.
 */
export function resolveTarget(
  sources: ResolveSources,
  { runId, childId: value }: { runId?: string; childId?: string },
): Resolved | undefined {
  // One scan per lookup, and only when the lookup needs the records.
  let records: readonly RunRecord[] | undefined;
  const recorded = () => (records ??= sources.recorded?.() ?? []);
  if (runId) {
    const run = mergedRun(sources, recorded(), runId);
    if (!run) return undefined;
    if (!value) return { run };
    const childId = pickChild(value, run.children.map((c) => c.childId), () =>
      run.children.filter((c) => c.name === value).map((c) => c.childId));
    if (!childId) {
      const known = run.children.map((c) => `${c.name} (${c.childId})`).join(", ");
      throw new Error(`no child "${value}" in run ${run.runId} (children: ${known})`);
    }
    return { run, childId };
  }
  if (!value) return undefined;
  const held = sources.held();
  const children = held.flatMap((run) => run.children);
  // Matching no held child and no name, the value can only be a recorded id.
  const childId = pickChild(value, children.map((c) => c.childId), () => {
    const stored = recorded().flatMap((run) => run.children);
    // A recorded id, like a held one, is never taken for a name.
    if (stored.some((c) => c.childId === value)) return [];
    return [...children, ...stored].filter((c) => c.name === value).map((c) => c.childId);
  }) ?? value;
  const holds = (run: RunRecord) => run.children.some((c) => c.childId === childId);
  const owner = (held.find(holds) ?? recorded().find(holds))?.runId;
  const run = owner === undefined ? undefined : mergedRun(sources, recorded(), owner);
  if (!run?.children.some((c) => c.childId === childId)) {
    throw new Error(`unknown child "${value}" (no run in this session holds it)`);
  }
  return { run, childId };
}

/**
 * The one of `ids` that `value` means: an exact id beats any name, and an id is
 * never taken for a name. Throws for a name more than one child has.
 */
export function pickChild(value: string, ids: readonly string[], named: () => string[]): string | undefined {
  if (ids.includes(value)) return value;
  if (isChildId(value)) return undefined;
  const matches = [...new Set(named())].sort();
  if (matches.length > 1) {
    throw new Error(`child name "${value}" is ambiguous (${matches.join(", ")}); pass one of these child ids`);
  }
  return matches[0];
}

function mergedRun(sources: ResolveSources, records: readonly RunRecord[], runId: string): RunRecord | undefined {
  const held = sources.held().find((run) => run.runId === runId);
  const stored = records.find((run) => run.runId === runId);
  if (!held) return stored;
  if (!stored) return held;
  const live = new Map(held.children.map((c) => [c.childId, c]));
  const recorded = new Set(stored.children.map((c) => c.childId));
  if (stored.children.every((c) => live.has(c.childId))) return held;
  const children = [
    ...stored.children.map((c) => live.get(c.childId) ?? c),
    ...held.children.filter((c) => !recorded.has(c.childId)),
  ];
  return {
    ...held,
    createdAt: Math.min(held.createdAt, stored.createdAt),
    status: runStatusOf(children),
    children,
  };
}
