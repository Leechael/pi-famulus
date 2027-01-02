import { famulusPlugin } from "./plugin.ts";

export const messages = famulusPlugin.messages({
  en: {
    kindTitle: "Famulus tools",
    toolsNote: "Auto-backgrounding bash, persistent monitors, task management, subagents, and cross-session mesh messaging.",
    toolsHidden: "Disabled here: agents here and below do not get Famulus tools.",
    toolBash: "Auto-backgrounding bash",
    toolMonitor: "Persistent command monitors",
    toolTasks: "Background task list, output, and stop",
    toolSubagent: "Famulus subagents and supervisor comms",
    toolMessaging: "Cross-session mesh messaging (SendMessage / ListSessions)",
    peersTitle: "Intercom peers",
    peerMention: "intercom peer",
  },
});
