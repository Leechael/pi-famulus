/**
 * What a child that is to take another turn must be told (scale design §9.3,
 * §10): a child with a conversation gets the message alone; one that never had
 * a conversation gets its task again with it; one whose conversation is gone is
 * not started.
 */
import { readdirSync, realpathSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { basename, join, resolve } from "node:path";
import type { ManagerClient } from "../manager-client.ts";
import { hadConversation, type AgentChildRecord } from "./agent-records.ts";
import type { AgentDefinition, ComposedPrompt } from "./types.ts";

export type Revival =
  /** `sessionFile` is absent when only the running process holds the conversation. */
  | { conversation: "required"; sessionFile?: string }
  | { conversation: "fresh"; task: string };

export function buildPrompt(agent: AgentDefinition, task: string): string {
  const system = agent.systemPrompt.trim();
  if (!system) return task;
  return `${system}\n\n---\n\n${task}`;
}

export function launchPrompt(agent: AgentDefinition, task: string): ComposedPrompt {
  return { text: buildPrompt(agent, task), conversation: "fresh" };
}

/** The agent definition is looked up only when the task has to be sent again. */
export function resumePrompt(agent: () => AgentDefinition, revival: Revival, message: string): ComposedPrompt {
  if (revival.conversation === "required") return { text: message, conversation: "required" };
  return { text: `${buildPrompt(agent(), revival.task)}\n\n${message}`, conversation: "fresh" };
}

export class ConversationGoneError extends Error {
  constructor(childId: string) {
    super(`subagent ${childId} cannot be resumed: its conversation is gone (no session file for it)`);
    this.name = "ConversationGoneError";
  }
}

/**
 * The child's session file: the one named `known`, else any carrying its id, in
 * the daemon's archive or where pi keeps sessions of `cwd`. Undefined means
 * proven absent: every place is cleanly not found or an empty file. Throws when
 * none was found and some place proves neither.
 */
export function findSessionFile(home: string, childId: string, cwd: string, known?: string): string | undefined {
  const agentDir = process.env.PI_CODING_AGENT_DIR ?? join(homedir(), ".pi", "agent");
  const envDir = process.env.PI_CODING_AGENT_SESSION_DIR;
  let real = cwd;
  try {
    real = realpathSync(cwd);
  } catch {
    // Named as given, then.
  }
  const dirs = [
    join(home, "agents", "sessions"),
    ...(envDir
      ? [resolve(cwd, envDir)]
      : [...new Set([real, resolve(cwd)])].map((dir) =>
          join(agentDir, "sessions", `--${dir.replace(/^[/\\]/, "").replace(/[/\\:]/g, "-")}--`))),
  ];
  let unproven: Error | undefined;
  const cannotTell = (path: string, why: string): void => {
    unproven ??= new Error(
      `subagent ${childId} was not started: cannot tell whether it has a conversation, because ${path} ${why}`,
    );
  };
  const failed = (path: string, error: unknown): void => {
    const code = (error as NodeJS.ErrnoException).code;
    if (code !== "ENOENT") cannotTell(path, `cannot be read (${code})`);
  };
  const holds = (path: string): boolean => {
    try {
      const stat = statSync(path);
      if (stat.isFile()) return stat.size > 0;
      cannotTell(path, "is not a file");
    } catch (error) {
      failed(path, error);
    }
    return false;
  };
  const listed = (dir: string): string[] => {
    try {
      // pi names it `<timestamp>_<session id>.jsonl`; the newest first.
      return readdirSync(dir).filter((name) => name.endsWith(`_${childId}.jsonl`)).sort().reverse()
        .map((name) => join(dir, name));
    } catch (error) {
      failed(dir, error);
      return [];
    }
  };
  const named = known
    ? [join(dirs[0]!, basename(known)), resolve(cwd, known), ...dirs.slice(1).map((dir) => join(dir, basename(known)))]
    : [];
  const found = named.find(holds) ?? dirs.flatMap(listed).find(holds);
  if (found === undefined && unproven) throw unproven;
  return found;
}

export interface RevivalSources {
  client: ManagerClient | null;
  home: string;
  cwd: string;
  record: AgentChildRecord;
  /** The whole task, when this process still has it. */
  task: string | undefined;
}

/** A record's copy of the task, unless it was cut short. */
function wholeTask(head: string | undefined): string | undefined {
  return head && head.length <= 2000 ? head : undefined;
}

export async function planRevival({ client, home, cwd, record, task }: RevivalSources): Promise<Revival> {
  const childId = record.child_id;
  if (!client || !(await client.ensureAvailable())) {
    throw new Error("pi-famulus daemon is not connected; a subagent needs it to run pi --mode rpc.");
  }
  const hosted = await client.hostedLookup({ sessionId: childId });
  const known = typeof hosted?.session_file === "string" ? hosted.session_file : undefined;
  const sessionFile = findSessionFile(home, childId, cwd, known);
  if (sessionFile !== undefined) return { conversation: "required", sessionFile };
  if (hadConversation(record)) {
    // A process the daemon still runs has it in memory.
    if (hosted?.residency === "warm") return { conversation: "required" };
    throw new ConversationGoneError(childId);
  }
  // deferred: a process that took an input, never answered and wrote no file still counts as a conversation to the daemon | impact: a resume is refused with E_SESSION_EXISTS until that process is parked | trigger: a report of a child that cannot be resumed until it parks
  const whole = task || wholeTask(record.prompt_head);
  if (!whole) {
    throw new Error(
      `subagent ${childId} never started and its task is no longer available; launch a new subagent for it`,
    );
  }
  return { conversation: "fresh", task: whole };
}
