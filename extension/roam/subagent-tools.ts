import { homedir } from "node:os";
import { join } from "node:path";
import {
  arr,
  BACKGROUND_CONTEXT,
  bool,
  described,
  int,
  type JsonObject,
  num,
  obj,
  oneOf,
  opt,
  str,
  uuidv7,
} from "@earendil-works/pi-roam/v1";
import { conversationId, type ConversationKey } from "@earendil-works/pi-roam/v1/harness";
import type { ConversationId } from "@earendil-works/pi-roam/v1/worker";
import {
  defineTool,
  type HarnessTool,
  type OpenHarness,
} from "@earendil-works/pi-roam/v1/worker/harness";
import { resolveAgent as resolveAgentDef } from "../src/agents/definition.ts";
import { createAgentLoader, type AgentLoader } from "../src/agents/loader.ts";
import { realClock } from "../src/clock.ts";
import { createComms, type CommsWithOrigin } from "../src/comms/comms.ts";
import { createRegistryCommsHost } from "../src/comms/registry-host.ts";
import { assertSiblingAllowed } from "../src/comms/routing.ts";
import { getFamulusHome, loadConfig, resolveSubagentConfig } from "../src/config-core.ts";
import { formatDuration, formatSubagentNotification } from "../src/format.ts";
import { NotifyCenter } from "../src/notify.ts";
import { PROMPTS } from "../src/prompts.generated.ts";
import { SubagentRegistry, type RunRecord } from "../src/subagent/registry.ts";
import { InProcessRunner } from "../src/subagent/runner.ts";
import { AGENT_WORK_KINDS, type AgentWorkKind, type ChildResult } from "../src/subagent/types.ts";
import {
  createDurableSessionFn,
  type DurableChildLink,
} from "./durable-session.ts";
import { famulusPlugin } from "./plugin.ts";

function textOut(text: string): { type: "text"; text: string }[] {
  return [{ type: "text", text }];
}

function interpolateChain(prompt: string, previous: string, outputs: Record<string, string>): string {
  let out = prompt.replaceAll("{previous}", previous);
  out = out.replace(/\{outputs\.([a-zA-Z0-9_-]+)\}/g, (_m, key: string) => outputs[key] ?? "");
  return out;
}

export interface RoamSubagentRuntime {
  readonly tools: () => HarnessTool[];
  readonly activeCount: () => number;
  readonly isChildConversation: (convId: ConversationId) => boolean;
  readonly onActiveCountChange: (listener: (count: number) => void) => () => void;
  readonly dispose: () => Promise<void>;
}

export interface RoamSubagentRuntimeDeps {
  readonly getHarness: () => OpenHarness | undefined;
  readonly getMainConversationKey: () => ConversationKey | undefined;
  readonly getCwd: () => string;
}

export function createRoamSubagentRuntime(deps: RoamSubagentRuntimeDeps): RoamSubagentRuntime {
  const home = getFamulusHome();
  const config = loadConfig(home);
  const subagentCfg = resolveSubagentConfig(config);
  const convToChild = new Map<ConversationId, DurableChildLink>();
  const activeListeners = new Set<(count: number) => void>();
  const asyncRuns = new Set<string>();
  const deliveredRuns = new Set<string>();

  const emitActiveCount = () => {
    const count = getActiveCount();
    for (const fn of [...activeListeners]) {
      try {
        fn(count);
      } catch {
        // ignore listener errors
      }
    }
  };

  const deliverWake = (text: string, whenBusy: "steer" | "followUp") => {
    const open = deps.getHarness();
    if (!open || open.closing) return;
    const mainKey = deps.getMainConversationKey();
    void open
      .submit(
        mainKey,
        {
          text,
          requestId: `famulus-subagent:${uuidv7()}`,
          author: { kind: "plugin", plugin: famulusPlugin.name, name: "famulus" },
          whenBusy,
        },
        BACKGROUND_CONTEXT,
      )
      .catch(() => {});
  };

  const notifyCenter = new NotifyCenter({
    clock: realClock,
    isIdle: () => true,
    sendMessage: (message, options) => {
      if (options.triggerTurn === false) return;
      deliverWake(message.content, options.deliverAs === "steer" ? "steer" : "followUp");
    },
  });

  const registry = new SubagentRegistry({ clock: realClock });

  const runner = new InProcessRunner({
    createSession: createDurableSessionFn({
      getHarness: deps.getHarness,
      getMainConversationKey: deps.getMainConversationKey,
      registerChildConversation: (convId, link) => {
        convToChild.set(convId, link);
        emitActiveCount();
      },
      unregisterChildConversation: (convId) => {
        convToChild.delete(convId);
        emitActiveCount();
      },
    }),
    acquire: (req, ticket) => registry.admitChild(req.childId, ticket),
    clock: realClock,
    stallMs: subagentCfg.stallMs,
    stallRetries: subagentCfg.stallRetries,
    stallRetryDelayMs: subagentCfg.stallRetryDelayMs,
    overrunRepeatMs: subagentCfg.overrunRepeatMs,
    hardTimeoutMs: subagentCfg.hardTimeoutMs,
    onOverrun: (tick) => {
      const found = findChildMeta(registry, tick.childId);
      const runId = found?.runId ?? "unknown";
      const name = found?.name ?? tick.childId;
      notifyCenter.notify({
        customType: "pi-famulus-wake",
        content: `<pi-famulus-wake kind="subagent-overrun" run-id="${runId}" child-id="${tick.childId}" name="${name}">\nSubagent "${name}" (${tick.childId}) has been running for ${formatDuration(tick.elapsedMs)} (soft budget ${formatDuration(tick.budgetMs)}, reminder #${tick.reminder}). Use subagent(action:"extend"|"steer"|"interrupt") to manage it.\n</pi-famulus-wake>`,
        details: { kind: "subagent-overrun", runId, childId: tick.childId, name },
      });
    },
  });

  registry.setRunner(runner);

  const notifyRunCompletion = (run: RunRecord) => {
    if (!asyncRuns.has(run.runId) || deliveredRuns.has(run.runId)) return;
    if (run.status === "running") return;
    deliveredRuns.add(run.runId);
    registry.markDelivered(run.runId);
    const children = run.children.map((c) => {
      const res = c.result;
      return {
        childId: c.childId,
        name: c.name,
        status: (res?.status ?? c.status) as "completed" | "failed" | "interrupted",
        prompt: c.prompt ?? "",
        text: res?.text ?? "",
        ...(res?.error ? { error: res.error } : {}),
        ...(res?.warning ? { warning: res.warning } : {}),
        durationMs: res?.durationMs ?? ((c.endedAt ?? realClock.now()) - c.startedAt),
      };
    });
    const totalMs = Math.max(0, run.children.reduce((m, c) => Math.max(m, c.endedAt ?? realClock.now()), run.createdAt) - run.createdAt);
    notifyCenter.notify(
      formatSubagentNotification({
        runId: run.runId,
        status: run.status === "completed" || run.status === "partial" || run.status === "failed" || run.status === "interrupted" ? run.status : "completed",
        durationMs: totalMs,
        children,
      }),
    );
  };

  registry.onTransition((run) => {
    emitActiveCount();
    notifyRunCompletion(run);
  });

  const commsHost = createRegistryCommsHost({
    getRegistry: () => registry,
    getNotifyCenter: () => notifyCenter,
    onResumeAccepted: (childId) => {
      const found = findChildMeta(registry, childId);
      if (found) {
        asyncRuns.add(found.runId);
        deliveredRuns.delete(found.runId);
      }
      emitActiveCount();
    },
  });

  const comms: CommsWithOrigin = createComms(commsHost, {
    clock: realClock,
    decisionTimeoutMs: subagentCfg.decisionTimeoutMs,
  });

  let cachedLoaderCwd = "";
  let agentLoader: AgentLoader | null = null;
  const getAgentLoader = (): AgentLoader => {
    const cwd = deps.getCwd();
    if (!agentLoader || cachedLoaderCwd !== cwd) {
      cachedLoaderCwd = cwd;
      agentLoader = createAgentLoader({
        userDir: join(homedir(), ".pi", "agent", "agents"),
        extraUserDirs: [join(homedir(), ".config", "pi", "agents")],
        projectDir: join(cwd, ".pi", "agents"),
      });
    }
    return agentLoader;
  };

  function getActiveCount(): number {
    let count = 0;
    for (const run of registry.list()) {
      for (const child of run.children) {
        if (child.status === "running" || child.status === "pending") count += 1;
      }
    }
    return count;
  }

  function formatRunSummary(run: RunRecord): string {
    const now = realClock.now();
    const endedAt = run.children.reduce((max, c) => Math.max(max, c.endedAt ?? now), run.createdAt);
    const lines = [
      `Run ${run.runId} (${run.kind}) — ${run.status} (${formatDuration(endedAt - run.createdAt)})`,
    ];
    for (const c of run.children) {
      const snippet = c.result?.text
        ? `: ${c.result.text.slice(0, 200)}`
        : c.result?.error
          ? `: ERROR ${c.result.error}`
          : "";
      lines.push(`- ${c.childId} (${c.name}${c.model ? `, ${c.model}` : ""}) [${c.status}]${snippet}`);
    }
    return lines.join("\n");
  }

  function runParallelTasks(
    tasks: { agent?: string; prompt: string; name?: string; work_kind?: AgentWorkKind }[],
    opts: { concurrency: number; failFast: boolean; model?: string; timeoutMs: number },
  ): { runId: string; done: Promise<void>; childCount: number } {
    const defs = getAgentLoader().reload().definitions;
    const run = registry.createRun("tasks");
    const runId = run.runId;
    const planned = tasks.map((t, i) => {
      const agent = resolveAgentDef(defs, t.agent);
      const name = t.name ?? `${agent.name}-${i + 1}`;
      const childId = registry.addChild(runId, {
        name,
        agent: agent.name,
        ...(t.work_kind ? { workKind: t.work_kind } : {}),
      });
      return { childId, agent, name, prompt: t.prompt, workKind: t.work_kind };
    });

    let failed = false;
    const done = (async () => {
      let nextIdx = 0;
      const workerCount = Math.min(opts.concurrency, planned.length);
      const workers = Array.from({ length: workerCount }, async () => {
        while (nextIdx < planned.length) {
          const item = planned[nextIdx++];
          if (!item) break;
          const handle = await registry.startChild(
            {
              childId: item.childId,
              runId,
              name: item.name,
              prompt: item.prompt,
              taskPrompt: item.prompt,
              agent: item.agent,
              conversation: "fresh",
              ...(opts.model ? { model: opts.model } : {}),
              ...(item.workKind ? { workKind: item.workKind } : {}),
              timeoutMs: opts.timeoutMs,
              depth: 1,
            },
            { shouldStart: () => !(opts.failFast && failed) },
          );
          const res: ChildResult = await handle.result;
          if (res.status === "failed") failed = true;
        }
      });
      await Promise.all(workers);
      const finalRun = registry.get(runId);
      if (finalRun) notifyRunCompletion(finalRun);
    })();

    return { runId, done, childCount: planned.length };
  }

  function runChainSteps(
    steps: { agent?: string; prompt: string; label?: string; work_kind?: AgentWorkKind }[],
    opts: { model?: string; timeoutMs: number },
  ): { runId: string; done: Promise<void>; childCount: number } {
    const defs = getAgentLoader().reload().definitions;
    const run = registry.createRun("chain");
    const runId = run.runId;
    const planned = steps.map((s, i) => {
      const agent = resolveAgentDef(defs, s.agent);
      const label = s.label ?? `step${i + 1}`;
      const childId = registry.addChild(runId, {
        name: label,
        agent: agent.name,
        ...(s.work_kind ? { workKind: s.work_kind } : {}),
      });
      return { childId, agent, label, prompt: s.prompt, workKind: s.work_kind };
    });

    const done = (async () => {
      let previous = "";
      const outputs: Record<string, string> = {};
      for (const item of planned) {
        const interpolated = interpolateChain(item.prompt, previous, outputs);
        const handle = await registry.startChild({
          childId: item.childId,
          runId,
          name: item.label,
          prompt: interpolated,
          taskPrompt: interpolated,
          agent: item.agent,
          conversation: "fresh",
          ...(opts.model ? { model: opts.model } : {}),
          ...(item.workKind ? { workKind: item.workKind } : {}),
          timeoutMs: opts.timeoutMs,
          depth: 1,
        });
        const res = await handle.result;
        previous = res.text;
        outputs[item.label] = res.text;
        if (res.status !== "completed") break;
      }
      const finalRun = registry.get(runId);
      if (finalRun) notifyRunCompletion(finalRun);
    })();

    return { runId, done, childCount: planned.length };
  }

  const subagentTool = defineTool({
    name: "subagent",
    direct: true,
    scope: "main",
    description: PROMPTS["tools.subagent.description"],
    parameters: obj({
      tasks: opt(
        described(
          arr(
            obj({
              agent: opt(str()),
              prompt: str(),
              name: opt(str()),
              work_kind: opt(oneOf(...AGENT_WORK_KINDS)),
            }),
          ),
          "Parallel subagent tasks (up to 10)",
        ),
      ),
      chain: opt(
        described(
          arr(
            obj({
              agent: opt(str()),
              prompt: str(),
              label: opt(str()),
              work_kind: opt(oneOf(...AGENT_WORK_KINDS)),
            }),
          ),
          "Sequential subagent steps supporting {previous} and {outputs.<label>} interpolation",
        ),
      ),
      async: opt(described(bool(), "Return run_id immediately without waiting for the foreground budget")),
      concurrency: opt(described(int({ min: 1, max: 8 }), "Max parallel tasks (default 4)")),
      fail_fast: opt(described(bool(), "Cancel unstarted tasks after first failure")),
      model: opt(described(str(), "Model override (provider/model, bare model, or model:thinking)")),
      timeout_ms: opt(described(num(), "Soft turn budget in ms (default 1800000, max 3600000)")),
      action: opt(
        described(
          oneOf("list", "get", "status", "interrupt", "resume", "steer", "extend", "models"),
          "Management action on existing runs or children",
        ),
      ),
      run_id: opt(described(str(), "Run ID for get/status/interrupt/resume/steer/extend")),
      child_id: opt(described(str(), "Child ID or name for interrupt/resume/steer/extend")),
      message: opt(described(str(), "Message for resume or steer")),
    }),
    structuredOutputSchema: obj(
      {
        text: str(),
      },
      { open: true },
    ),
    execute: async (args, _api, context) => {
      if (args.action) {
        switch (args.action) {
          case "list": {
            const runs = registry.list();
            const text =
              runs.length === 0
                ? "No subagent runs in this session."
                : runs.map((r) => formatRunSummary(r)).join("\n\n");
            return { output: textOut(text), structuredOutput: { status: "ok", text } as JsonObject };
          }
          case "get":
          case "status": {
            if (!args.run_id) throw new Error("run_id is required for get/status");
            const run = registry.get(args.run_id);
            if (!run) throw new Error(`Unknown run_id: ${args.run_id}`);
            const text = formatRunSummary(run);
            return {
              output: textOut(text),
              structuredOutput: { run_id: run.runId, status: run.status, text } as JsonObject,
            };
          }
          case "models": {
            const open = deps.getHarness();
            const mainKey = deps.getMainConversationKey();
            const conv = open
              ? mainKey
                ? await open.durable.conversation(conversationId(mainKey), context)
                : await open.durable.root(context)
              : undefined;
            const agent = conv ? await conv.agent(context) : undefined;
            const current = agent?.model ? `${agent.model.provider}/${agent.model.modelId}` : "(session default)";
            const text = `Current session model: ${current}\nPass any provider/modelId configured in Pi Roam (optional :thinking suffix, e.g. :high).`;
            return { output: textOut(text), structuredOutput: { status: "ok", text } as JsonObject };
          }
          case "interrupt": {
            if (args.child_id) {
              const childId = resolveChildId(registry, args.run_id, args.child_id);
              const handle = registry.handle(childId);
              if (!handle) throw new Error(`Unknown child_id: ${args.child_id}`);
              await handle.interrupt();
              const text = `Interrupted subagent ${childId}.`;
              return { output: textOut(text), structuredOutput: { status: "interrupted", text } as JsonObject };
            }
            if (!args.run_id) throw new Error("run_id or child_id is required for interrupt");
            const run = registry.get(args.run_id);
            if (!run) throw new Error(`Unknown run_id: ${args.run_id}`);
            await Promise.all(
              run.children.map((c) => registry.handle(c.childId)?.interrupt().catch(() => {})),
            );
            const text = `Interrupted run ${args.run_id}.`;
            return {
              output: textOut(text),
              structuredOutput: { run_id: args.run_id, status: "interrupted", text } as JsonObject,
            };
          }
          case "steer": {
            if (!args.message) throw new Error("message is required for steer");
            const childId = resolveChildId(registry, args.run_id, args.child_id);
            const handle = registry.handle(childId);
            if (!handle) throw new Error(`Unknown child: ${childId}`);
            await handle.steer(args.message);
            const text = `Steered subagent ${childId}.`;
            return { output: textOut(text), structuredOutput: { status: "steered", text } as JsonObject };
          }
          case "resume": {
            if (!args.message) throw new Error("message is required for resume");
            const childId = resolveChildId(registry, args.run_id, args.child_id);
            await registry.resumeChild(
              childId,
              args.message,
              args.timeout_ms ? { timeoutMs: args.timeout_ms } : undefined,
            );
            const found = findChildMeta(registry, childId);
            if (found) {
              asyncRuns.add(found.runId);
              deliveredRuns.delete(found.runId);
            }
            emitActiveCount();
            const text = `Resumed subagent ${childId}. Completion will arrive as a wake.`;
            return { output: textOut(text), structuredOutput: { status: "running", async: true, text } as JsonObject };
          }
          case "extend": {
            const childId = resolveChildId(registry, args.run_id, args.child_id);
            const handle = registry.handle(childId);
            if (!handle) throw new Error(`Unknown child: ${childId}`);
            const ext = handle.extend(args.timeout_ms);
            const text = `Extended soft budget for ${childId} (new deadline: ${new Date(ext.deadlineAt).toISOString()}).`;
            return { output: textOut(text), structuredOutput: { status: "extended", text } as JsonObject };
          }
        }
      }

      const timeoutMs = Math.min(3_600_000, Math.max(10_000, args.timeout_ms ?? subagentCfg.timeoutMs));
      const budgetMs = subagentCfg.budgetMs;

      if (args.tasks && args.tasks.length > 0) {
        if (args.tasks.length > 10) throw new Error("At most 10 parallel tasks per subagent call.");
        const launch = runParallelTasks(
          args.tasks.map((t) => ({
            ...(t.agent ? { agent: t.agent } : {}),
            prompt: t.prompt,
            ...(t.name ? { name: t.name } : {}),
            ...(t.work_kind ? { work_kind: t.work_kind as AgentWorkKind } : {}),
          })),
          {
            concurrency: args.concurrency ?? 4,
            failFast: args.fail_fast === true,
            ...(args.model ? { model: args.model } : {}),
            timeoutMs,
          },
        );
        emitActiveCount();
        return await waitOrBackgroundRun(
          registry,
          asyncRuns,
          deliveredRuns,
          launch.runId,
          launch.done,
          launch.childCount,
          args.async === true,
          budgetMs,
          context,
        );
      }

      if (args.chain && args.chain.length > 0) {
        const launch = runChainSteps(
          args.chain.map((step) => ({
            ...(step.agent ? { agent: step.agent } : {}),
            prompt: step.prompt,
            ...(step.label ? { label: step.label } : {}),
            ...(step.work_kind ? { work_kind: step.work_kind as AgentWorkKind } : {}),
          })),
          {
            ...(args.model ? { model: args.model } : {}),
            timeoutMs,
          },
        );
        emitActiveCount();
        return await waitOrBackgroundRun(
          registry,
          asyncRuns,
          deliveredRuns,
          launch.runId,
          launch.done,
          launch.childCount,
          args.async === true,
          budgetMs,
          context,
        );
      }

      throw new Error("subagent requires `tasks`, `chain`, or `action`.");
    },
  });

  const agentMessageTool = defineTool({
    name: "agent_message",
    direct: true,
    description: PROMPTS["tools.agent_message.description"],
    parameters: obj({
      action: described(oneOf("send", "reply", "broadcast", "list"), PROMPTS["tools.agent_message.param.action"]),
      to: opt(described(str(), PROMPTS["tools.agent_message.param.to"])),
      message: opt(described(str(), PROMPTS["tools.agent_message.param.message"])),
      delivery: opt(described(oneOf("steer", "queue"), PROMPTS["tools.agent_message.param.delivery"])),
    }),
    structuredOutputSchema: obj(
      {
        action: str(),
        ok: bool(),
        text: str(),
      },
      { open: true },
    ),
    execute: async (args, api) => {
      const link = convToChild.get(api.conversationId);
      const isChild = link !== undefined;
      const fromLabel = isChild ? link.childId : "supervisor";
      const delivery: "steer" | "queue" = args.delivery === "queue" ? "queue" : "steer";

      if (args.action === "list") {
        const pending = comms.pendingRequests();
        const children = commsHost.listChildren();
        const runIds = [...new Set(children.map((c) => c.runId))];
        const log = runIds.flatMap((rid) => comms.log(rid, 20)).slice(-20);
        const lines = [
          `Pending decision requests: ${pending.length}`,
          ...pending.map((p) => `- ${p.childId} (${p.name}): "${p.message}"`),
          "",
          `Children: ${children.length}`,
          ...children.map((c) => `- ${c.childId} [${c.runId}] ${c.name} — ${c.status}`),
          "",
          `Recent messages: ${log.length}`,
          ...log.map((e) => `- ${e.from} -> ${e.to} (${e.kind}): ${e.message}`),
        ];
        const text = lines.join("\n");
        return { output: textOut(text), structuredOutput: { action: "list", ok: true, text } };
      }

      if (!args.message || !args.message.trim()) {
        const text = `Error: message is required for action "${args.action}".`;
        return { isError: true, output: textOut(text), structuredOutput: { action: args.action, ok: false, text } };
      }

      if (args.action === "broadcast") {
        if (isChild) {
          const text = "Error: only the parent agent may broadcast to all children.";
          return { isError: true, output: textOut(text), structuredOutput: { action: "broadcast", ok: false, text } };
        }
        const runIds = [...new Set(commsHost.listChildren().map((c) => c.runId))];
        const delivered: string[] = [];
        for (const rid of runIds) {
          const sent = await comms.broadcast(rid, args.message);
          delivered.push(...sent);
        }
        const text = `Broadcast delivered to ${delivered.length} running child(ren): ${delivered.join(", ") || "none"}.`;
        return { output: textOut(text), structuredOutput: { action: "broadcast", ok: true, text } };
      }

      if (!args.to) {
        const text = `Error: 'to' is required for action "${args.action}".`;
        return { isError: true, output: textOut(text), structuredOutput: { action: args.action, ok: false, text } };
      }

      const target = resolveChildFromComms(commsHost, args.to);
      if (!target) {
        const text = `Error: unknown child "${args.to}".`;
        return { isError: true, output: textOut(text), structuredOutput: { action: args.action, ok: false, text } };
      }

      if (args.action === "reply") {
        if (isChild) {
          const text = "Error: only the parent agent may reply to decision requests.";
          return { isError: true, output: textOut(text), structuredOutput: { action: "reply", ok: false, text } };
        }
        comms.reply(target.childId, args.message, fromLabel);
        const text = `Replied to ${target.childId} (${target.name}).`;
        return { output: textOut(text), structuredOutput: { action: "reply", ok: true, text } };
      }

      // send
      if (isChild) {
        assertSiblingAllowed(commsHost, link.childId, target.childId);
      }
      await comms.send(target.childId, args.message, delivery, fromLabel);
      const text = `Sent (${delivery}) to ${target.childId} (${target.name}).`;
      return { output: textOut(text), structuredOutput: { action: "send", ok: true, text } };
    },
  });

  const contactSupervisorTool = defineTool({
    name: "contact_supervisor",
    direct: true,
    description: PROMPTS["tools.child.contact_supervisor.description"],
    parameters: obj({
      reason: described(oneOf("need_decision", "progress_update"), PROMPTS["tools.child.contact_supervisor.param.reason"]),
      message: described(str(), PROMPTS["tools.child.contact_supervisor.param.message"]),
    }),
    structuredOutputSchema: obj({
      reason: str(),
      replied: bool(),
      text: str(),
    }),
    execute: async (args, api) => {
      const link = convToChild.get(api.conversationId);
      if (!link) {
        const text = "contact_supervisor is only available inside a famulus subagent.";
        return { isError: true, output: textOut(text), structuredOutput: { reason: args.reason, replied: false, text } };
      }
      const reply = await comms.contactSupervisor(link.childId, args.reason, args.message);
      return {
        output: textOut(reply),
        structuredOutput: {
          reason: args.reason,
          replied: args.reason === "need_decision",
          text: reply,
        },
      };
    },
  });

  return {
    tools: () => [subagentTool, agentMessageTool, contactSupervisorTool],
    activeCount: getActiveCount,
    isChildConversation: (convId) => convToChild.has(convId),
    onActiveCountChange: (listener) => {
      activeListeners.add(listener);
      return () => activeListeners.delete(listener);
    },
    dispose: async () => {
      comms.dispose();
      notifyCenter.dispose();
      for (const run of registry.list()) {
        await registry.disposeRun(run.runId).catch(() => {});
      }
      convToChild.clear();
      activeListeners.clear();
    },
  };
}

function findChildMeta(registry: SubagentRegistry, childId: string): { runId: string; name: string } | undefined {
  for (const run of registry.list()) {
    const child = run.children.find((c) => c.childId === childId);
    if (child) return { runId: run.runId, name: child.name };
  }
  return undefined;
}

function resolveChildId(registry: SubagentRegistry, runId?: string, childRef?: string): string {
  if (childRef) {
    if (registry.handle(childRef)) return childRef;
    for (const run of registry.list()) {
      if (runId && run.runId !== runId) continue;
      const found = run.children.find((c) => c.name === childRef || c.childId === childRef);
      if (found) return found.childId;
    }
    return childRef;
  }
  if (runId) {
    const run = registry.get(runId);
    if (run && run.children.length === 1) return run.children[0].childId;
  }
  throw new Error("Specify child_id (or a run_id with a single child).");
}

function resolveChildFromComms(
  host: ReturnType<typeof createRegistryCommsHost>,
  ref: string,
) {
  const all = host.listChildren();
  const byId = all.find((c) => c.childId === ref);
  if (byId) return byId;
  const byName = all.filter((c) => c.name === ref);
  if (byName.length > 1) {
    throw new Error(`Ambiguous child name "${ref}" (${byName.map((c) => c.childId).join(", ")}); use child_id.`);
  }
  return byName[0];
}

async function waitOrBackgroundRun(
  registry: SubagentRegistry,
  asyncRuns: Set<string>,
  deliveredRuns: Set<string>,
  runId: string,
  done: Promise<void>,
  childCount: number,
  explicitAsync: boolean,
  budgetMs: number,
  context: { readonly abortSignal?: AbortSignal },
) {
  if (explicitAsync) {
    asyncRuns.add(runId);
    const text = `Started subagent run ${runId} (${childCount} child(ren)) in background. Results will arrive as <pi-famulus-wake kind="subagent-done">. End your turn without polling.`;
    return {
      output: textOut(text),
      structuredOutput: { run_id: runId, status: "running", async: true, text } as JsonObject,
    };
  }

  let timer: ReturnType<typeof setTimeout> | undefined;
  const raced = await Promise.race([
    done.then(() => "done" as const),
    new Promise<"budget">((resolve) => {
      timer = setTimeout(() => resolve("budget"), budgetMs);
    }),
    new Promise<"aborted">((resolve) => {
      if (context.abortSignal?.aborted) resolve("aborted");
      else context.abortSignal?.addEventListener("abort", () => resolve("aborted"), { once: true });
    }),
  ]);
  if (timer) clearTimeout(timer);

  if (raced === "aborted") {
    throw new Error("Subagent wait aborted.");
  }

  if (raced === "budget") {
    asyncRuns.add(runId);
    const text = `Subagent run ${runId} exceeded ${Math.round(budgetMs / 1000)}s foreground budget and continues in the background (${childCount} child(ren)). Results will arrive as <pi-famulus-wake kind="subagent-done">. End your turn without polling.`;
    return {
      output: textOut(text),
      structuredOutput: { run_id: runId, status: "running", async: true, text } as JsonObject,
    };
  }

  deliveredRuns.add(runId);
  registry.markDelivered(runId);
  const run = registry.get(runId);
  const lines = [
    `Subagent run ${runId} finished (${run?.status ?? "completed"}):`,
    ...(run?.children ?? []).map((c) => {
      const body = c.result?.text || c.result?.error || "(no output)";
      return `\n### ${c.name} (${c.childId}, ${c.status})\n${body}`;
    }),
  ];
  const text = lines.join("\n");
  return {
    output: textOut(text),
    structuredOutput: { run_id: runId, status: run?.status ?? "completed", async: false, text } as JsonObject,
  };
}
