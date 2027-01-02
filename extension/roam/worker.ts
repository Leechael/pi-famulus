import {
  contribute,
  defineFacet,
  withTicks,
} from "@earendil-works/pi-roam/v1";
import type { ConversationKey } from "@earendil-works/pi-roam/v1/harness";
import {
  chord,
  defineExtension,
  GenerationTask,
  hook,
  section,
  ToolTask,
  WorkerBusy,
  WorkerRuntime,
} from "@earendil-works/pi-roam/v1/worker";
import {
  againWhen,
  HarnessPlugins,
  HeldThings,
  managedPart,
  SessionHarness,
  SessionSettings,
  switchesTools,
  thingHarness,
  type HarnessTool,
} from "@earendil-works/pi-roam/v1/worker/harness";
import { crossSessionPrompt } from "../src/intercom/surface.ts";
import { fill, PROMPTS } from "../src/prompts.generated.ts";
import { createBashWrap } from "./bash-wrap.ts";
import { FAMULUS_SWITCHES, FamulusToolsKind } from "./contract.ts";
import { FamulusAnchor } from "./durable-session.ts";
import { createMessagingRoamTools } from "./messaging-tools.ts";
import { FamulusBridge } from "./own.ts";
import { famulusPlugin } from "./plugin.ts";
import { createRoamSubagentRuntime } from "./subagent-tools.ts";
import { createMonitorRoamTool, createTaskRoamTools } from "./task-tools.ts";

const FAMULUS_GUIDELINES = fill("guidelines.parent", {
  monitorIdle: PROMPTS["guidelines.monitor-idle"],
});

export default defineFacet((host, self) => {
  switchesTools(self, FamulusToolsKind, {
    description:
      "Famulus: auto-backgrounding bash, persistent monitors, background tasks, subagents, and cross-session mesh messaging.",
    names: FAMULUS_SWITCHES,
    seed: "Famulus tools",
  });

  contribute(host, famulusPlugin.id("runtime"), (part) => {
    const runtime = part.registry(WorkerRuntime);
    const harness = part.registry(SessionHarness);
    const held = part.registry(HeldThings);
    const settings = part.registry(SessionSettings);

    let bashSwitchOn = false;
    let messagingSwitchOn = false;
    let currentCwd = process.cwd();

    const getMainKey = (): ConversationKey | undefined => {
      const s = settings.value;
      return s && s.known ? s.main : undefined;
    };

    const subagentRuntime = createRoamSubagentRuntime({
      getHarness: () => harness.value,
      getMainConversationKey: getMainKey,
      getCwd: () => currentCwd,
    });

    const busyCount = part.writable<number>(0);
    part.contribute(WorkerBusy, busyCount);
    subagentRuntime.onActiveCountChange((count) => busyCount.set(count));

    let currentSessionName = "";
    let lastSyncedBusy: boolean | undefined;
    const syncIntercom = (busy: boolean, ctx: Parameters<typeof chord>[1]) => {
      if (!messagingSwitchOn) return;
      if (lastSyncedBusy === busy) return;
      lastSyncedBusy = busy;
      void chord(
        async (c) =>
          (await c.get(FamulusBridge, {})).intercomSync(
            {
              ...(currentSessionName ? { name: currentSessionName } : {}),
              cwd: currentCwd,
              busy,
            },
            c,
          ),
        ctx,
      ).catch(() => {});
    };

    part.on(harness, ({ value }, ctx) => {
      if (!value) return;
      part.on(value.active, ({ value: active }, innerCtx) => {
        syncIntercom(active, innerCtx);
      });
    });

    const unregEnd = runtime.value.atEnd(async () => {
      await subagentRuntime.dispose();
    });
    void unregEnd;

    const bashWrap = createBashWrap({
      isEnabled: () => bashSwitchOn,
      getHarness: () => harness.value,
      getHolding: () => held.value,
    });

    let lastUserMsgCount = 0;
    const genHook = hook(GenerationTask, {
      beforeRequest: async (request, api, context) => {
        if (subagentRuntime.isChildConversation(api.conversationId)) return undefined;
        let userCount = 0;
        for (const msg of request.messages) {
          if (msg.role === "user") userCount += 1;
        }
        if (userCount > lastUserMsgCount) {
          lastUserMsgCount = userCount;
          await chord(
            async (ctx) => (await ctx.get(FamulusBridge, {})).pollNote({ kind: "user" }, ctx),
            context,
          ).catch(() => {});
        }
        return undefined;
      },
      afterResponse: async (message, api, context) => {
        if (subagentRuntime.isChildConversation(api.conversationId)) return;
        const hasToolCalls = message.content.some((c) => c.type === "toolCall");
        void chord(
          async (ctx) => (await ctx.get(FamulusBridge, {})).pollNote({ kind: "assistant", hasToolCalls }, ctx),
          context,
        ).catch(() => {});
      },
    });

    const pollHook = hook(ToolTask, {
      beforeTool: async (call, api, context) => {
        if (subagentRuntime.isChildConversation(api.conversationId)) return undefined;
        if (call.name !== "task_output" && call.name !== "task_list") {
          void chord(
            async (ctx) => (await ctx.get(FamulusBridge, {})).pollNote({ kind: "reset" }, ctx),
            context,
          ).catch(() => {});
          return undefined;
        }
        const args = (call.arguments ?? {}) as { task_id?: unknown; cursor?: unknown };
        const res = await chord(
          async (ctx) =>
            (await ctx.get(FamulusBridge, {})).pollCheck(
              {
                toolName: call.name,
                ...(typeof args.task_id === "string" ? { taskId: args.task_id } : {}),
                ...(typeof args.cursor === "number" ? { cursor: args.cursor } : {}),
              },
              ctx,
            ),
          context,
        ).catch(() => ({ block: false, reason: undefined as string | undefined }));
        if (res.block && res.reason) {
          return { block: res.reason };
        }
        return undefined;
      },
    });

    const guidelinesSection = section("pi-famulus", () => {
      const parts: string[] = [];
      if (bashSwitchOn) parts.push(FAMULUS_GUIDELINES);
      if (messagingSwitchOn) parts.push(crossSessionPrompt());
      return parts.length > 0 ? parts.join("\n\n") : undefined;
    });

    part.contribute(HarnessPlugins, [
      defineExtension({
        name: famulusPlugin.id("core"),
        wraps: [bashWrap],
        hooks: [genHook, pollHook],
        sections: [guidelinesSection],
        tasks: [FamulusAnchor],
      }),
    ]);

    const taskSources = {
      getHarness: () => harness.value,
      getHolding: () => held.value,
    };

    thingHarness(part, FamulusToolsKind, (things, objects) => {
      const nearest = things.at(-1);
      const use = nearest === undefined ? undefined : withTicks(nearest.ref, "use");
      if (nearest === undefined || use === undefined) {
        bashSwitchOn = false;
        messagingSwitchOn = false;
        return managedPart(["manage"]);
      }
      const off = new Set<string>(use.disabled.value);
      bashSwitchOn = !off.has("bash");
      messagingSwitchOn = !off.has("messaging");

      const tools: HarnessTool[] = [];
      if (!off.has("monitor")) tools.push(createMonitorRoamTool(taskSources));
      if (!off.has("tasks")) tools.push(...createTaskRoamTools());
      if (!off.has("subagent")) tools.push(...subagentRuntime.tools());
      if (!off.has("messaging")) tools.push(...createMessagingRoamTools());

      return {
        tools,
        effect: async (_h, ctx) => {
          const open = harness.value;
          const mainKey = getMainKey();
          const loc = open && mainKey ? await open.location(mainKey, ctx).catch(() => undefined) : undefined;
          if (loc?.folder) currentCwd = loc.folder;
          if (!messagingSwitchOn) return;
          currentSessionName = objects.here.info.value.name;
          lastSyncedBusy = undefined;
          syncIntercom(harness.value?.active.value === true, ctx);
        },
        ...managedPart(use.disabled.value),
        again: againWhen([use.disabled], (now) => {
          const disabled: readonly string[] = now;
          return [...FAMULUS_SWITCHES, "manage"].filter((name) => disabled.includes(name)).join(",");
        }),
      };
    });
  });
});
