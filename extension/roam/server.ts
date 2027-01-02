import { dirname } from "node:path";
import { pluginFile } from "@earendil-works/chord/plugins";
import {
  allow,
  constant,
  defineFacet,
  deny,
  type PiRoamPrincipal,
  type SessionId,
} from "@earendil-works/pi-roam/v1";
import { switchesValue } from "@earendil-works/pi-roam/v1/harness";
import { ServerRuntime } from "@earendil-works/pi-roam/v1/server";
import { serveToolSwitches } from "@earendil-works/pi-roam/v1/server/harness";
import { SessionRemoved } from "@earendil-works/pi-roam/v1/server/sessions";
import { FAMULUS_SWITCHES, FamulusToolsKind } from "./contract.ts";
import { FamulusBridge } from "./own.ts";
import { famulusPlugin } from "./plugin.ts";
import { RoamFamulusSession } from "./server-session.ts";

const FamulusSwitches = famulusPlugin.thingValue(
  FamulusToolsKind,
  "switches",
  switchesValue(FAMULUS_SWITCHES),
);

function workerOnly(_params: object, principal: PiRoamPrincipal) {
  return constant(
    principal.kind === "worker" ? allow({ session: principal.session }) : deny("famulus: a session's agents only"),
  );
}

export default defineFacet((host, self) => {
  serveToolSwitches(host, FamulusToolsKind, FAMULUS_SWITCHES, FamulusSwitches);

  const pluginDir = dirname(pluginFile("plugin.json"));
  const sessions = new Map<SessionId, RoamFamulusSession>();

  const getOrCreate = (session: SessionId, runtimeHost: ServerRuntime["host"]): RoamFamulusSession => {
    let existing = sessions.get(session);
    if (!existing) {
      existing = new RoamFamulusSession(session, { host: runtimeHost, pluginDir });
      sessions.set(session, existing);
    }
    return existing;
  };

  self.contribute(SessionRemoved, async (session) => {
    const existing = sessions.get(session);
    if (!existing) return;
    sessions.delete(session);
    await existing.dispose(true);
  });

  host.serve(
    FamulusBridge,
    (_params, _principal, { session }, objSelf) => {
      const runtime = objSelf.registry(ServerRuntime);
      const getSession = () => getOrCreate(session, runtime.value.host);
      return {
        status: async () => getSession().getStatus(),
        bashRun: async (args, ctx) => getSession().bashRun(args, ctx),
        monitorStart: async (args) => getSession().monitorStart(args),
        taskList: async ({ includeFinished }) => getSession().taskList(includeFinished === true),
        taskOutput: async ({ taskId, cursor, maxBytes }) => getSession().taskOutput(taskId, cursor, maxBytes),
        taskStop: async ({ taskId, reason }) => getSession().taskStop(taskId, reason),
        pollCheck: async ({ toolName, taskId, cursor }) => getSession().pollCheck(toolName, taskId, cursor),
        pollNote: async ({ kind, hasToolCalls, text }) => {
          getSession().pollNote(kind, hasToolCalls, text);
          return { ok: true };
        },
        intercomSync: async (args) => getSession().intercomSync(args),
        intercomSend: async (args) => getSession().intercomSend(args),
        intercomList: async ({ query }) => getSession().intercomList(query),
      };
    },
    { admit: workerOnly },
  );
});
