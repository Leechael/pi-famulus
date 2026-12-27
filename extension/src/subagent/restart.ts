/**
 * The one way the subagent tool and agent_message ready a child for a new turn,
 * re-creating it first when it has no live session.
 */
import type { RunRecord, SubagentRegistry } from "./registry";
import { ConversationGoneError } from "./types";
import { resumePrompt, type ResumeSources } from "./unstarted";

export interface RestartDeps extends Omit<ResumeSources, "heldTask"> {
  registry: SubagentRegistry;
  recoverChild?: (childId: string) => Promise<unknown>;
}

/**
 * `prompt` is what the child must receive for `message`; it is unset when the
 * child is still at work and takes the message as it is. Throws, with nothing
 * started, for a child that must not be started.
 */
export async function reviveChild(
  { registry, recoverChild, ...sources }: RestartDeps,
  run: RunRecord,
  childId: string,
  message: string | undefined,
): Promise<{ prompt?: string; restarted: boolean }> {
  const child = run.children.find((c) => c.childId === childId)!;
  // Held and waiting for a slot: it has a turn coming.
  const queued = child.status === "pending" && registry.get(run.runId)?.children.some((c) => c.childId === childId);
  const restarted = !queued && !registry.live(childId);
  if (restarted && child.conversationGone) throw new ConversationGoneError(childId);
  const ended = child.status !== "running" && child.status !== "pending";
  // Composed before recovery: attaching may create the child's session file,
  // and a child whose task is lost must not be started at all.
  const prompt = message && (restarted || ended)
    ? await resumePrompt({ ...sources, heldTask: (id) => registry.taskOf(id) }, child, message)
    : undefined;
  if (restarted) await recoverChild?.(childId);
  return { prompt, restarted };
}
