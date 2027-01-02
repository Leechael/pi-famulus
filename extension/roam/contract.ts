import type { IdOf } from "@earendil-works/pi-roam/v1";
import { toolSwitches } from "@earendil-works/pi-roam/v1/harness";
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
