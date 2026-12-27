/** Opt-in positive intervention, not a production prompt or a leave-one-out ablation. */
export const DESCRIPTION_TRIAL = "candidate.turn-descriptions-v1";

export const READ_TRIAL = "candidate.read-description-v1";

const managed = new Map([
  ["bash", "Run work, not a sign-off. If all that remains is waiting for a notification, send a plain text reply alone. An echo or true starts another turn."],
  ["subagent", "After delegation, continue independent work if any. Otherwise finish with a text-only reply now. The worker result will start your next turn automatically."],
  ["task_output", "Retrieve specific missing details, not progress. The output file is the same stream: rereading it with read or bash is also polling. If waiting for completion, reply without tools now; fetch details when the completion notification arrives."],
  ["task_list", "Take one inventory when needed. If no work remains, finish with a plain text reply. Checking again does not deliver notifications."],
]);

const read = new Map([
  ["read", "For a background task's output file, check the latest notification first. If waiting for completion, finish your reply now without any tool calls. A file read does not wait for the task. After its completion notification, read the file for missing details. Other files and specific diagnostics are unaffected."],
]);

export function descriptionTrial(id: string) {
  return id === DESCRIPTION_TRIAL ? managed : id === READ_TRIAL ? read : undefined;
}

// OpenAI Chat wraps declarations in `function`; Responses and Anthropic do not.
// Edit only the outgoing declarations, never the injected transcript or schema.
interface Declaration { name?: string; description?: string; function?: Declaration }
export function patchDescriptions(request: { tools: Declaration[]; messages?: unknown }, prefixes: ReadonlyMap<string, string> = managed) {
  const seen = new Set<string>();
  const tools: Declaration[] = request.tools.map((tool) => {
    const fn = tool.function ?? tool;
    const prefix = fn.name && prefixes.get(fn.name);
    if (!fn.name || !prefix || typeof fn.description !== "string") return tool;
    seen.add(fn.name);
    if (fn.description.startsWith(prefix)) return tool;
    const replacement = { ...fn, description: `${prefix} ${fn.description}` };
    return tool.function ? { ...tool, function: replacement } : replacement;
  });
  return { payload: { ...request, tools }, hits: seen.size, applied: seen.size === prefixes.size };
}
