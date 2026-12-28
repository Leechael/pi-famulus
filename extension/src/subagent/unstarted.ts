/**
 * A child that never had a conversation has no memory of its task: a resume
 * must hand the task over again, or not start the child at all.
 */
import { composed, type AgentDefinition, type ComposedPrompt, type RevivalPlan } from "./types";

export function buildPrompt(agent: AgentDefinition, prompt: string): string {
  const system = agent.systemPrompt.trim();
  if (!system) return prompt;
  return `${system}\n\n---\n\n${prompt}`;
}

export interface ResumeSources {
  /** The task this process was given for the child. */
  heldTask: (childId: string) => string | undefined;
  resolveAgent: (name: string) => AgentDefinition;
}

/**
 * What to send when resuming `child` as planned. Throws when its task is needed
 * and lost, or when its session file could be neither found nor ruled out.
 */
export function resumePrompt(
  sources: ResumeSources,
  child: { childId: string; agent: string },
  message: string,
  plan: RevivalPlan | undefined,
): ComposedPrompt {
  if (plan?.unproven && plan.file === undefined && !(plan.warm && plan.hadTurn)) throw plan.unproven;
  if (!plan || plan.hadTurn || plan.file !== undefined) return composed(message);
  // deferred: a process that was given the task, never replied and left no file refuses this `fresh` text | impact: a resume fails with "already has a conversation" until that process is parked | trigger: a report of a child that cannot be resumed until it parks
  const task = sources.heldTask(child.childId) ?? plan.task;
  if (task === undefined) {
    throw new Error(
      `subagent ${child.childId} never started and its task is no longer available; launch a new subagent for it`,
    );
  }
  return { text: `${buildPrompt(sources.resolveAgent(child.agent), task)}\n\n${message}`, conversation: "fresh" };
}
