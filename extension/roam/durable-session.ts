import {
  AssistantEntry,
  BACKGROUND_CONTEXT,
  type Context,
  UserEntry,
} from "@earendil-works/pi-roam/v1";
import { conversationId, type ConversationKey } from "@earendil-works/pi-roam/v1/harness";
import {
  type AgentChange,
  type Conversation,
  type ConversationId,
  defineTask,
  type ModelRef,
  type ModelThinkingLevel,
  type TaskId,
  type ToolRegistration,
  UsageDoc,
} from "@earendil-works/pi-roam/v1/worker";
import type { OpenHarness } from "@earendil-works/pi-roam/v1/worker/harness";
import { PROMPTS } from "../src/prompts.generated.ts";
import { splitThinkingSuffix } from "../src/subagent/model-spec.ts";
import type {
  ChildRunRequest,
  ChildSessionAdapter,
  ChildSessionEvent,
  ChildTokenUsage,
  Conversation as FamulusConversationMode,
  ConversationTurn,
  CreateSessionFn,
} from "../src/subagent/types.ts";
import { famulusPlugin } from "./plugin.ts";

/**
 * Background anchor owning each famulus subagent conversation so:
 * - topLevel(api, context) is false (subagent gets foreground-only bash and no scope:"main" tools),
 * - the main conversation's idle waits do not block on background subagents.
 */
export const FamulusAnchor = defineTask<null, { phase: "done" }, null>({
  name: famulusPlugin.id("anchor"),
  version: 1,
  initial: () => ({ phase: "done" }),
  phases: {
    done: (_anchor, runtime, context) =>
      runtime.commit(() => ({ status: "terminal", outcome: { status: "completed", result: null } }), context),
  },
  abort: (_anchor, runtime, context) =>
    runtime.commit(() => ({ status: "terminal", outcome: { status: "aborted" } }), context),
});

const CHILD_EXCLUDED_TOOLS = new Set([
  "subagent",
  "monitor",
  "task_list",
  "task_output",
  "task_stop",
  "SendMessage",
  "ListSessions",
]);

const CHILD_COMMS_TOOLS = new Set(["agent_message", "contact_supervisor"]);

const VALID_THINKING: ReadonlySet<string> = new Set([
  "off",
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
]);

export interface DurableChildLink {
  readonly childId: string;
  readonly runId: string;
  readonly name: string;
}

export interface DurableSessionFactoryDeps {
  readonly getHarness: () => OpenHarness | undefined;
  readonly getMainConversationKey: () => ConversationKey | undefined;
  readonly registerChildConversation: (convId: ConversationId, link: DurableChildLink) => void;
  readonly unregisterChildConversation: (convId: ConversationId) => void;
}

function extractText(content: unknown): string {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  const parts: string[] = [];
  for (const item of content) {
    if (item && typeof item === "object" && (item as { type?: string }).type === "text") {
      const t = (item as { text?: unknown }).text;
      if (typeof t === "string") parts.push(t);
    }
  }
  return parts.join("\n").trim();
}

function resolveModelSpec(
  spec: string | undefined,
  fallbackModel: ModelRef | undefined,
  fallbackThinking: ModelThinkingLevel,
  agentThinking: string | undefined,
): { model?: ModelRef; thinkingLevel: ModelThinkingLevel; warning?: string } {
  let thinkingLevel: ModelThinkingLevel = fallbackThinking;
  if (agentThinking && VALID_THINKING.has(agentThinking)) {
    thinkingLevel = agentThinking as ModelThinkingLevel;
  }
  if (!spec || !spec.trim()) {
    return { ...(fallbackModel ? { model: fallbackModel } : {}), thinkingLevel };
  }
  const { base, thinking } = splitThinkingSuffix(spec.trim());
  if (thinking && VALID_THINKING.has(thinking)) {
    thinkingLevel = thinking as ModelThinkingLevel;
  }
  const rawModel = base.trim();
  if (!rawModel) {
    return { ...(fallbackModel ? { model: fallbackModel } : {}), thinkingLevel };
  }
  const sep = rawModel.includes("/") ? "/" : rawModel.includes(":") ? ":" : null;
  if (sep) {
    const idx = rawModel.indexOf(sep);
    const provider = rawModel.slice(0, idx).trim();
    const modelId = rawModel.slice(idx + 1).trim();
    if (provider && modelId) {
      return { model: { provider, modelId }, thinkingLevel };
    }
  }
  if (fallbackModel) {
    return { model: { provider: fallbackModel.provider, modelId: rawModel }, thinkingLevel };
  }
  return {
    ...(fallbackModel ? { model: fallbackModel } : {}),
    thinkingLevel,
    warning: `Could not resolve provider for model "${spec}"; using session default.`,
  };
}

function selectChildTools(
  parentTools: readonly ToolRegistration[],
  requested: readonly string[] | undefined,
): ToolRegistration[] {
  const byName = new Map<string, ToolRegistration>();
  for (const t of parentTools) {
    if (!byName.has(t.name)) byName.set(t.name, t);
  }
  const commsTools: ToolRegistration[] = [];
  for (const name of CHILD_COMMS_TOOLS) {
    const found = byName.get(name);
    if (found) commsTools.push(found);
  }
  if (requested !== undefined) {
    const wanted = new Set(requested);
    const out: ToolRegistration[] = [];
    for (const t of byName.values()) {
      if (CHILD_EXCLUDED_TOOLS.has(t.name)) continue;
      if (wanted.has(t.name) || CHILD_COMMS_TOOLS.has(t.name)) out.push(t);
    }
    return out;
  }
  const out: ToolRegistration[] = [];
  for (const t of byName.values()) {
    if (CHILD_EXCLUDED_TOOLS.has(t.name)) continue;
    out.push(t);
  }
  for (const t of commsTools) {
    if (!out.some((x) => x.name === t.name)) out.push(t);
  }
  return out;
}

export function createDurableSessionFn(deps: DurableSessionFactoryDeps): CreateSessionFn {
  return async (req: ChildRunRequest): Promise<ChildSessionAdapter> => {
    const open = deps.getHarness();
    if (!open || open.closing) {
      throw new Error("Pi Roam harness is not ready for subagent creation.");
    }
    const mainKey = deps.getMainConversationKey();
    const parentConv = mainKey
      ? await open.durable.conversation(conversationId(mainKey), BACKGROUND_CONTEXT)
      : await open.durable.root(BACKGROUND_CONTEXT);
    if (!parentConv) {
      throw new Error("Could not locate parent conversation in Durable harness.");
    }
    const parentAgent = await parentConv.agent(BACKGROUND_CONTEXT);
    const requestedSpec = req.model ?? req.agent.model;
    const { model, thinkingLevel, warning } = resolveModelSpec(
      requestedSpec,
      parentAgent.model,
      parentAgent.thinkingLevel,
      req.agent.thinking,
    );
    const allParentTools = [...parentAgent.tools, ...parentAgent.callable];
    const childTools = selectChildTools(allParentTools, req.agent.tools);
    const instructions = [req.agent.systemPrompt, PROMPTS["guidelines.child"]]
      .filter((s) => s && s.trim().length > 0)
      .join("\n\n");

    const agentChange: AgentChange = {
      ...(model ? { model } : {}),
      thinkingLevel,
      tools: childTools,
      instructions,
      ...(parentAgent.cwd ? { cwd: parentAgent.cwd } : {}),
    };

    const anchorTaskId: TaskId<null> = await parentConv.commit(
      (tx) =>
        tx.createTask(FamulusAnchor, null, {
          ownership: { kind: "conversation" },
          conversationId: parentConv.id,
          background: true,
        }),
      BACKGROUND_CONTEXT,
    );

    const childConv: Conversation = await open.durable.createConversation(
      {
        ownership: { kind: "task", taskId: anchorTaskId },
        agent: agentChange,
      },
      BACKGROUND_CONTEXT,
    );

    deps.registerChildConversation(childConv.id, {
      childId: req.childId,
      runId: req.runId,
      name: req.name,
    });

    const listeners = new Set<(event: ChildSessionEvent) => void>();
    const emit = (event: ChildSessionEvent) => {
      for (const fn of [...listeners]) {
        try {
          fn(event);
        } catch {
          // ignore listener errors
        }
      }
    };

    let streaming = false;
    let lastAssistantText: string | undefined;
    let lastFailure: { stopReason: "error" | "aborted"; errorMessage?: string } | undefined;
    let lastConversation: ConversationTurn[] = [];
    let lastUsage: ChildTokenUsage = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 };
    const activeToolCalls = new Set<string>();
    let disposed = false;

    const refreshSnapshot = async (ctx: Context) => {
      try {
        const view = await childConv.context(ctx);
        const turns: ConversationTurn[] = [];
        for (const entry of view.entries) {
          const msg = (entry.model?.[0] ?? undefined) as
            | { content?: unknown; stopReason?: string; errorMessage?: string }
            | undefined;
          if (entry.kind === UserEntry.kind) {
            const t = extractText(msg?.content);
            if (t) turns.push({ role: "user", text: t });
          } else if (entry.kind === AssistantEntry.kind) {
            const t = extractText(msg?.content);
            if (t) {
              turns.push({ role: "assistant", text: t });
              lastAssistantText = t;
            }
            const stop = msg?.stopReason;
            if (stop === "error" || stop === "aborted") {
              lastFailure = {
                stopReason: stop,
                ...(msg?.errorMessage ? { errorMessage: msg.errorMessage } : {}),
              };
            } else if (stop) {
              lastFailure = undefined;
            }
          }
        }
        lastConversation = turns;
        const usage = await open.durable.snapshot(UsageDoc, childConv.id, ctx);
        if (usage?.models) {
          let input = 0;
          let output = 0;
          let cacheRead = 0;
          let cacheWrite = 0;
          for (const entry of Object.values(usage.models)) {
            input += entry.input ?? 0;
            output += entry.output ?? 0;
            cacheRead += entry.cacheRead ?? 0;
            cacheWrite += entry.cacheWrite ?? 0;
          }
          lastUsage = { input, output, cacheRead, cacheWrite };
        }
      } catch {
        // best-effort snapshot refresh
      }
    };

    // Watch live state so InProcessRunner's stall watchdog sees tool starts/ends and turn progress.
    const watch = await childConv.watch(BACKGROUND_CONTEXT).catch(() => undefined);
    watch?.start(async (call) => {
      if (disposed || call.kind !== "value") return;
      const live = call.value.docs?.["pi.live"] as
        | {
            run?: unknown;
            tools?: Record<string, { name?: string; status?: string }>;
          }
        | undefined;
      streaming = live?.run !== undefined;
      emit({ type: "message_update" });
      const liveTools = live?.tools ?? {};
      for (const [id, info] of Object.entries(liveTools)) {
        if (!activeToolCalls.has(id)) {
          activeToolCalls.add(id);
          emit({ type: "tool_execution_start", toolCallId: id, toolName: info?.name ?? "tool" });
        }
      }
      for (const id of [...activeToolCalls]) {
        if (!(id in liveTools)) {
          activeToolCalls.delete(id);
          emit({ type: "tool_execution_end", toolCallId: id });
        }
      }
    });

    const resolvedModelLabel = model ? `${model.provider}/${model.modelId}` : undefined;

    const adapter: ChildSessionAdapter = {
      ...(warning ? { warning } : {}),
      ...(resolvedModelLabel ? { resolvedModel: resolvedModelLabel } : {}),
      effectiveThinkingLevel: thinkingLevel,
      async prompt(text: string, _conversation: FamulusConversationMode) {
        if (disposed) throw new Error(`subagent ${req.childId} is disposed`);
        streaming = true;
        lastFailure = undefined;
        emit({ type: "agent_start" });
        try {
          const submission = await childConv.submit({ type: "input", content: text }, BACKGROUND_CONTEXT);
          const settled = await submission.wait(BACKGROUND_CONTEXT);
          await refreshSnapshot(BACKGROUND_CONTEXT);
          if (settled.status === "done" && settled.type === "input") {
            const answerEntry = await childConv.commit(
              (tx) => tx.entry(AssistantEntry, settled.answer),
              BACKGROUND_CONTEXT,
            );
            const msg = (answerEntry?.model?.[0] ?? undefined) as
              | { content?: unknown; stopReason?: string; errorMessage?: string }
              | undefined;
            const textOut = extractText(msg?.content);
            if (textOut) lastAssistantText = textOut;
            if (msg?.stopReason === "error" || msg?.stopReason === "aborted") {
              lastFailure = {
                stopReason: msg.stopReason,
                ...(msg.errorMessage ? { errorMessage: msg.errorMessage } : {}),
              };
            }
          } else if (settled.status === "unanswered") {
            lastFailure = {
              stopReason: settled.reason === "aborted" ? "aborted" : "error",
              errorMessage: `Subagent run ended unanswered (${settled.reason})`,
            };
          }
        } finally {
          streaming = false;
          for (const id of [...activeToolCalls]) {
            activeToolCalls.delete(id);
            emit({ type: "tool_execution_end", toolCallId: id });
          }
          emit({ type: "agent_end" });
        }
      },
      async steer(text: string) {
        if (disposed) throw new Error(`subagent ${req.childId} is disposed`);
        await childConv.submit({ type: "input", content: text, whenBusy: "steer" }, BACKGROUND_CONTEXT);
      },
      async followUp(text: string) {
        if (disposed) throw new Error(`subagent ${req.childId} is disposed`);
        await childConv.submit({ type: "input", content: text, whenBusy: "followUp" }, BACKGROUND_CONTEXT);
      },
      async abort() {
        await childConv.abort(BACKGROUND_CONTEXT).catch(() => {});
      },
      async waitForIdle() {
        await childConv.waitForIdle(BACKGROUND_CONTEXT).catch(() => {});
      },
      getLastAssistantText() {
        return lastAssistantText;
      },
      getLastAssistantFailure() {
        return lastFailure;
      },
      getConversation() {
        return lastConversation;
      },
      tokenUsage() {
        return { ...lastUsage };
      },
      getActiveToolNames() {
        return childTools.map((t) => t.name);
      },
      getSystemPrompt() {
        return instructions;
      },
      isStreaming() {
        return streaming;
      },
      getSteeringMode() {
        return "all";
      },
      subscribe(listener) {
        listeners.add(listener);
        return () => listeners.delete(listener);
      },
      async dispose() {
        if (disposed) return;
        disposed = true;
        await watch?.stop().catch(() => {});
        deps.unregisterChildConversation(childConv.id);
        await open.durable.abortTask(anchorTaskId, BACKGROUND_CONTEXT).catch(() => {});
      },
    };

    return adapter;
  };
}
