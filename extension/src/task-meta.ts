/** Past this many entries, finished tasks' metadata is dropped, oldest first. */
export const TASK_META_CAP = 512;

/**
 * Trim per-task metadata to the cap. Only an entry whose task has ended and
 * that no exit notification still needs is removed, so the map exceeds the cap
 * only by the number of live tasks.
 */
export function pruneTaskMeta(
  meta: Map<string, { ended?: boolean }>,
  awaitingExit: ReadonlySet<string>,
  cap: number = TASK_META_CAP,
): void {
  for (const [id, entry] of meta) {
    if (meta.size <= cap) return;
    if (entry.ended && !awaitingExit.has(id)) meta.delete(id);
  }
}
