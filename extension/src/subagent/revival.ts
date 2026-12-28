/** The prompt of a child's first turn, and what it assumes (scale design §9.3). */
import type { AgentDefinition, ComposedPrompt } from "./types";

export function buildPrompt(agent: AgentDefinition, task: string): string {
  const system = agent.systemPrompt.trim();
  if (!system) return task;
  return `${system}\n\n---\n\n${task}`;
}

export function launchPrompt(agent: AgentDefinition, task: string): ComposedPrompt {
  return { text: buildPrompt(agent, task), conversation: "fresh" };
}
