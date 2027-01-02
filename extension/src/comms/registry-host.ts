/**
 * CommsHost adapter over the subagent RunRegistry (integration wiring, §4.7).
 *
 * Lives in comms/ so the M4 module stays self-contained; the registry is
 * accessed structurally (RunRegistry query surface from appendix B) plus the
 * concrete SubagentRegistry.handle() lookup.
 */
import type { SubagentRegistry } from "../subagent/registry.ts";
import type { ComposedPrompt } from "../subagent/types.ts";
import { FAMULUS_WAKE_CUSTOM_TYPE } from "../wake.ts";

import type { CommsHost } from "./types.ts";

export interface RegistryHostDeps {
  getRegistry: () => SubagentRegistry | null;
  /** NotifyCenter-compatible sink for supervisor-bound notifications. */
  getNotifyCenter: () => {
    notify(msg: { customType: string; content: string; details?: unknown }): void;
  } | null;
  /** The subagent tool registers this so a send-to-idle turn wakes the parent. */
  onResumeAccepted?: (childId: string) => void;
  /** What an ended child must receive for a message; throws when it must not take a turn. */
  composeTurn?: (childId: string, message: string) => Promise<ComposedPrompt>;
  /** Take up a child this session has only on disk. */
  recoverChild?: (childIdOrName: string) => Promise<void>;
}


export function createRegistryCommsHost(deps: RegistryHostDeps): CommsHost {
  const locate = (childId: string) => {
    const registry = deps.getRegistry();
    if (!registry) return undefined;
    for (const run of registry.list()) {
      const child = run.children.find((c) => c.childId === childId || c.name === childId);
      if (child) return { run, child };
    }
    return undefined;
  };

  return {
    getChild(childId) {
      const found = locate(childId);
      const handle = deps.getRegistry()?.handle(found?.child.childId ?? childId);
      if (!found || !handle) return undefined;
      return {
        handle,
        runId: found.run.runId,
        name: found.child.name,
        status: found.child.status,
      };
    },

    listChildren() {
      const registry = deps.getRegistry();
      if (!registry) return [];
      return registry.list().flatMap((run) =>
        run.children.map((c) => ({
          childId: c.childId,
          runId: run.runId,
          name: c.name,
          status: c.status,
        })),
      );
    },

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

    recoverChild: async (childIdOrName) => deps.recoverChild?.(childIdOrName),

    async resumeChild(childId: string, message: string) {
      const registry = deps.getRegistry();
      if (!registry) throw new Error("subagent system is not initialized");
      const prompt = await deps.composeTurn?.(childId, message) ?? message;
      const accepted = await registry.resumeChild(childId, prompt);
      deps.onResumeAccepted?.(childId);
      return accepted;
    },
  };
}
