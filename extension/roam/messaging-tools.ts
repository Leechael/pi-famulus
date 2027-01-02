import { arr, bool, described, obj, opt, str } from "@earendil-works/pi-roam/v1";
import { chord } from "@earendil-works/pi-roam/v1/worker";
import { defineTool, type HarnessTool } from "@earendil-works/pi-roam/v1/worker/harness";
import { SEND_MESSAGE_DESCRIPTION } from "../src/intercom/surface.ts";
import { FamulusBridge, IntercomSessionRow } from "./own.ts";

function textOut(text: string): { type: "text"; text: string }[] {
  return [{ type: "text", text }];
}

export function createMessagingRoamTools(): HarnessTool[] {
  const sendMessage = defineTool({
    name: "SendMessage",
    direct: true,
    scope: "main",
    description: SEND_MESSAGE_DESCRIPTION,
    parameters: obj({
      to: described(str(), "Target session name or ID; webhooks require an exact webhook/<name> ID, optionally @<machine>"),
      message: opt(described(str(), "Message text; required unless notify_when_idle is true")),
      summary: opt(described(str(), "Optional 5–10 word preview of the message")),
      notify_when_idle: opt(described(bool(), "Subscribe to one idle/terminal observation for the target (up to 12 hours)")),
    }),
    structuredOutputSchema: obj({
      ok: bool(),
      target_id: opt(str()),
      target_name: opt(str()),
      status: opt(str()),
    }),
    execute: async (args, _api, context) => {
      const res = await chord(
        async (ctx) =>
          (await ctx.get(FamulusBridge, {})).intercomSend(
            {
              to: args.to,
              ...(args.message !== undefined ? { message: args.message } : {}),
              ...(args.summary !== undefined ? { summary: args.summary } : {}),
              ...(args.notify_when_idle !== undefined ? { notifyWhenIdle: args.notify_when_idle } : {}),
            },
            ctx,
          ),
        context,
      );
      return {
        ...(res.ok ? {} : { isError: true }),
        output: textOut(res.text),
        structuredOutput: {
          ok: res.ok,
          ...(res.targetId !== undefined ? { target_id: res.targetId } : {}),
          ...(res.targetName !== undefined ? { target_name: res.targetName } : {}),
          ...(res.status !== undefined ? { status: res.status } : {}),
        },
      };
    },
  });

  const listSessions = defineTool({
    name: "ListSessions",
    direct: true,
    scope: "main",
    description:
      "List reachable agent sessions across local harnesses (Pi, Pi Roam, Claude Code, Codex) and PQC-meshed remote machines.",
    parameters: obj({
      query: opt(described(str(), "Optional fuzzy search query over session name, ID, harness, and cwd")),
    }),
    structuredOutputSchema: obj({
      truncated: bool(),
      sessions: arr(IntercomSessionRow),
    }),
    replay: "safe",
    execute: async (args, _api, context) => {
      const res = await chord(
        async (ctx) =>
          (await ctx.get(FamulusBridge, {})).intercomList(
            { ...(args.query !== undefined ? { query: args.query } : {}) },
            ctx,
          ),
        context,
      );
      return {
        output: textOut(res.text),
        structuredOutput: {
          truncated: res.truncated,
          sessions: res.sessions,
        },
      };
    },
  });

  return [sendMessage, listSessions];
}
