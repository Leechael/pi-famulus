/**
 * A child that never had a conversation has no memory of its task: a resume
 * must hand the task over again, or not start the child at all.
 */
import type { AgentDefinition } from "./types";

export function buildPrompt(agent: AgentDefinition, prompt: string): string {
  const system = agent.systemPrompt.trim();
  if (!system) return prompt;
  return `${system}\n\n---\n\n${prompt}`;
}

/** Set for a child with no conversation; `task` when its record holds all of it. */
export interface UnstartedChild {
  task?: string;
}

export interface ResumeSources {
  /** The task this process was given for the child. */
  heldTask: (childId: string) => string | undefined;
  unstartedChild?: (childId: string) => Promise<UnstartedChild | undefined>;
  resolveAgent: (name: string) => AgentDefinition;
}

/** What to send when resuming `child`. Throws when its task is needed and lost. */
export async function resumePrompt(
  sources: ResumeSources,
  child: { childId: string; agent: string },
  message: string,
): Promise<string> {
  const unstarted = await sources.unstartedChild?.(child.childId);
  if (!unstarted) return message;
  const task = sources.heldTask(child.childId) ?? unstarted.task;
  if (task === undefined) {
    throw new Error(
      `subagent ${child.childId} never started and its task is no longer available; launch a new subagent for it`,
    );
  }
  return `${buildPrompt(sources.resolveAgent(child.agent), task)}\n\n${message}`;
}
