/**
 * The one way the subagent tool and agent_message ready a child for a new turn,
 * re-creating it first when it has no live session.
 */
import type { RunRecord, SubagentRegistry } from "./registry";
import { ConversationGoneError, type ComposedPrompt, type Conversation, type RevivalPlan } from "./types";
import { resumePrompt, type ResumeSources } from "./unstarted";

export interface RestartDeps extends Omit<ResumeSources, "heldTask"> {
  registry: SubagentRegistry;
  planRevival?: (childId: string) => Promise<RevivalPlan | undefined>;
  recoverChild?: (childId: string, plan?: RevivalPlan, conversation?: Conversation) => Promise<unknown>;
}

/**
 * `prompt` is what the child must receive for `message`; it is unset when the
 * child is still at work and takes the message as it is. Throws, with nothing
 * started, for a child that must not be started.
 */
export async function reviveChild(
  { registry, planRevival, recoverChild, resolveAgent }: RestartDeps,
  run: RunRecord,
  childId: string,
  message: string,
): Promise<{ prompt?: ComposedPrompt; restarted: boolean }> {
  const child = run.children.find((c) => c.childId === childId)!;
  // Held and waiting for a slot: it has a turn coming.
  const queued = child.status === "pending" && registry.get(run.runId)?.children.some((c) => c.childId === childId);
  const restarted = !queued && !registry.live(childId);
  if (restarted && child.conversationGone) throw new ConversationGoneError(childId);
  const ended = child.status !== "running" && child.status !== "pending";
  // Decided and composed before recovery: attaching may create the child's
  // session file, and a child whose task is lost must not be started at all.
  const plan = restarted || ended ? await planRevival?.(childId) : undefined;
  const prompt = restarted || ended
    ? resumePrompt({ resolveAgent, heldTask: (id) => registry.taskOf(id) }, child, message, plan)
    : undefined;
  if (restarted) await recoverChild?.(childId, plan, prompt?.conversation);
  else if (plan) registry.carryRevival(childId, plan);
  return { prompt, restarted };
}
