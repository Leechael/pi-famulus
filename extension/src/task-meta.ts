import { WORK_RETAIN_MS } from "./work-index";

/** Past this many entries, old finished tasks' metadata is dropped, oldest first. */
export const TASK_META_CAP = 512;

/**
 * Trim per-task metadata towards the cap. An entry is removed only when its
 * task ended more than WORK_RETAIN_MS ago and no exit notification still needs
 * it. Until then task_list can report the task, and an entry that is gone would
 * make it look unseen and raise a second completion wake. Within that window
 * the map is bounded by time, not by the cap.
 */
export function pruneTaskMeta(
  meta: Map<string, { endedAt?: number }>,
  awaitingExit: ReadonlySet<string>,
  now: number,
  cap: number = TASK_META_CAP,
): void {
  for (const [id, entry] of meta) {
    if (meta.size <= cap) return;
    if (entry.endedAt !== undefined && now - entry.endedAt > WORK_RETAIN_MS && !awaitingExit.has(id)) meta.delete(id);
  }
}
