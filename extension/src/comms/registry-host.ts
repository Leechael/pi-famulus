/**
 * CommsHost adapter over the subagent RunRegistry (integration wiring, §4.7).
 *
 * Lives in comms/ so the M4 module stays self-contained; the registry is
 * accessed structurally (RunRegistry query surface from appendix B) plus the
 * concrete SubagentRegistry.handle() lookup.
 */
import { namesChild } from "../subagent/agent-records";
import type { SubagentRegistry } from "../subagent/registry";
import type { ComposedPrompt } from "../subagent/types";
import { FAMULUS_WAKE_CUSTOM_TYPE } from "../wake";

import type { ChildHandle, ChildStatus, CommsHost } from "./types";

export interface RegistryHostDeps {
  getRegistry: () => SubagentRegistry | null;
  /** NotifyCenter-compatible sink for supervisor-bound notifications. */
  getNotifyCenter: () => {
    notify(msg: { customType: string; content: string; details?: unknown }): void;
  } | null;
  /** The subagent tool registers this so a send-to-idle turn wakes the parent. */
  onResumeAccepted?: (childId: string) => void;
  /**
   * Readies a finished child for `message`, re-creating it if it has no live
   * session, and returns what it must receive; throws to refuse.
   */
  revive?: (childId: string, message: string) => Promise<ComposedPrompt | string>;
  /** Every child this session's records hold. Read-only. */
  recordedChildren?: () => ListedChild[];
}

type ListedChild = ReturnType<CommsHost["listChildren"]>[number];

/** Stands in for the handle of a child with no session here; a send revives it first. */
function detachedHandle(childId: string): ChildHandle {
  const refuse = async (): Promise<never> => {
    throw new Error(`subagent ${childId} has no live session`);
  };
  return {
    childId,
    result: new Promise(() => {}),
    steer: refuse,
    followUp: refuse,
    resume: refuse,
    interrupt: refuse,
    status: () => "interrupted",
    lastEventAt: () => 0,
  };
}


export function createRegistryCommsHost(deps: RegistryHostDeps): CommsHost {
  const locate = (childId: string) => {
    const registry = deps.getRegistry();
    if (!registry) return undefined;
    for (const run of registry.list()) {
      const child = run.children.find((c) => namesChild(c, childId));
      if (child) return { run, child };
    }
    return undefined;
  };

  const ended = (status: ChildStatus) => status !== "pending" && status !== "running";

  // deferred: each call reads the whole records directory, several times per send to a child only the records hold | impact: a send stalls the parent for as long as the session's records take to read | trigger: a report of a slow agent_message in a session with many records
  /**
   * Every child a send can reach, each id once, the held state winning. A
   * recorded child this session does not hold and left running counts as
   * interrupted.
   */
  const listChildren = (): ListedChild[] => {
    const registry = deps.getRegistry();
    if (!registry) return [];
    const held = registry.list().flatMap((run) =>
      run.children.map((c) => ({ childId: c.childId, runId: run.runId, name: c.name, status: c.status })),
    );
    const ids = new Set(held.map((c) => c.childId));
    const stored = (deps.recordedChildren?.() ?? [])
      .filter((c) => !ids.has(c.childId))
      .map((c) => (ended(c.status) ? c : { ...c, status: "interrupted" as const }));
    return [...held, ...stored];
  };

  return {
    getChild(childId) {
      const held = locate(childId);
      if (!held) {
        const found = listChildren().find((c) => c.childId === childId);
        return found && { handle: detachedHandle(found.childId), runId: found.runId, name: found.name, status: found.status };
      }
      const { run, child } = held;
      // A launch that was refused or skipped left no handle at all.
      const handle = deps.getRegistry()?.handle(child.childId) ??
        (ended(child.status) ? detachedHandle(child.childId) : undefined);
      return handle && { handle, runId: run.runId, name: child.name, status: child.status };
    },

    listChildren,

    sameRun(childIdA, childIdB) {
      const a = locate(childIdA);
      const b = locate(childIdB);
      return a !== undefined && b !== undefined && a.run.runId === b.run.runId;
    },

    notifySupervisor(wake) {
      deps.getNotifyCenter()?.notify({
        customType: FAMULUS_WAKE_CUSTOM_TYPE,
        content: wake.content,
        details: wake.details,
      });
    },

    async resumeChild(childId: string, message: string) {
      const registry = deps.getRegistry();
      if (!registry) throw new Error("subagent system is not initialized");
      const prompt = deps.revive ? await deps.revive(childId, message) : message;
      const accepted = await registry.resumeChild(childId, prompt);
      deps.onResumeAccepted?.(childId);
      return accepted;
    },
  };
}
