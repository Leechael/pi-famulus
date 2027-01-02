import { type IdOf, obj, opt, type Static, str } from "@earendil-works/pi-roam/v1";
import { toolSwitches } from "@earendil-works/pi-roam/v1/harness";
import { defineMentionType } from "@earendil-works/pi-roam/v1/mentions";
import { famulusPlugin } from "./plugin.ts";

export { messages } from "./messages.ts";

export const FAMULUS_SWITCHES = [
  "bash",
  "monitor",
  "tasks",
  "subagent",
  "messaging",
] as const;

export type FamulusSwitch = (typeof FAMULUS_SWITCHES)[number];

export const FamulusToolsKind = famulusPlugin.thing(
  "tools",
  toolSwitches(FAMULUS_SWITCHES, "Famulus tools"),
);

export type FamulusToolsId = IdOf<typeof FamulusToolsKind>;

export const FamulusPeerSubject = obj({
  id: str({ min: 1, max: 512 }),
  name: opt(str({ max: 512 })),
  host: opt(str({ max: 256 })),
  harness: opt(str({ max: 64 })),
});

export type FamulusPeerSubject = Static<typeof FamulusPeerSubject>;

export const FamulusPeerMention = defineMentionType(
  famulusPlugin.id("peer"),
  FamulusPeerSubject,
);
