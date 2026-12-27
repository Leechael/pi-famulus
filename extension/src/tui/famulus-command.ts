/**
 * /famulus — which pi-famulus binary this session uses, which versions run,
 * whether messaging reaches its mesh, and the settings pages.
 */
import { execFile } from "node:child_process";
import { dirname } from "node:path";
import { stripVTControlCharacters } from "node:util";
import { getAgentDir, type ExtensionAPI, type ExtensionCommandContext } from "@earendil-works/pi-coding-agent";
import { ManagerError, type ManagerClient, type MessagingStatus, type NetworkStatusOk } from "../manager-client";
import { SETTINGS_SECTIONS, listTheme, sectionPage } from "./famulus-settings";
import { collectStorageReport } from "../storage-report";
import { defaultSessionRoot } from "../subagent/hosted-session";
import { sessionRetentionText, storagePage, type StorageSource } from "./storage-page";
import { loadPiTui, truncateToWidth, wrapTextWithAnsi } from "./pi-tui-load";

export interface FamulusCommandDeps {
  extensionVersion: string;
  configPath: string;
  managerPath: string | null;
  /** Where the binary was looked for, shown when none was found. */
  describeSearch: () => string;
  getClient: () => ManagerClient | null;
  /** False where this session registers no messaging (PI_FAMULUS_NO_INTERCOM, Windows): shown as inactive without asking the manager. */
  messagingEnabled?: boolean;
  /** `<binary> --version`; null when it cannot be run. */
  binaryVersion?: (path: string) => Promise<string | null>;
  /** pi's agent dir; defaults to pi.getAgentDir(). */
  getAgentDir?: () => string;
}

/** What the Storage page scans. The famulus home is the config file's directory. */
function storageSource(ctx: ExtensionCommandContext, deps: FamulusCommandDeps): StorageSource {
  const home = dirname(deps.configPath);
  const legacyDir = defaultSessionRoot(
    ctx.cwd ?? process.cwd(),
    deps.getAgentDir?.() ?? getAgentDir(),
    process.env.PI_CODING_AGENT_SESSION_DIR,
    ctx.isProjectTrusted?.() === true,
  );
  return {
    home,
    legacyDir,
    retention: sessionRetentionText(deps.configPath),
    collect: (signal) => collectStorageReport(home, legacyDir, { signal }),
  };
}

export interface FamulusInfo {
  extensionVersion: string;
  configPath: string;
  managerPath: string | null;
  searched: string;
  binaryVersion: string | null;
  daemon: { version: string; pid: number } | null;
  daemonError: string;
  /** Null when the manager is not connected or did not report it. */
  messaging: MessagingStatus | null;
  network?: NetworkStatusOk | null;
}

const MESH_STATES: Record<string, string> = {
  inactive: "inactive",
  localOnly: "local-only",
  active: "active",
  unavailable: "unavailable",
};

function singleLine(text: string): string {
  return stripVTControlCharacters(text).replace(/\s+/g, " ").trim();
}

export function formatMessaging(info: FamulusInfo): string {
  const m = info.messaging;
  if (!m) return info.daemon ? "not reported by this manager" : "unknown (manager not connected)";
  const state = MESH_STATES[m.state] ?? "unavailable";
  const peers = m.state === "active" ? ` · ${m.connected_peers ?? 0} peer${m.connected_peers === 1 ? "" : "s"}` : "";
  const name = m.name && MESH_STATES[m.state] ? ` · ${singleLine(m.name)}` : "";
  const error = singleLine(m.error ?? "");
  return `${state}${peers}${name}${error ? ` (${error})` : ""}`;
}

export function formatFamulusInfo(info: FamulusInfo): string {
  const binary = info.managerPath
    ? `${info.managerPath}${info.binaryVersion ? ` (${info.binaryVersion})` : ""}`
    : `not found; looked in: ${info.searched}`;
  const manager = info.daemon
    ? `${info.daemon.version} (pid ${info.daemon.pid})`
    : `not connected${info.daemonError ? ` (${info.daemonError})` : ""}`;
  const meshLine = info.network?.mesh
    ? `${info.network.mesh.state}${info.network.mesh.listen ? ` · ${info.network.mesh.listen}` : ""}${info.network.mesh.reason && info.network.mesh.state !== "active" ? ` (${singleLine(info.network.mesh.reason)})` : ""}`
    : null;
  const relayLine = info.network?.relay
    ? `${info.network.relay.state} · ${info.network.relay.url}${info.network.relay.reason ? ` (${singleLine(info.network.relay.reason)})` : ""}`
    : null;
  return [
    `pi-famulus extension ${info.extensionVersion}`,
    `CLI binary: ${binary}`,
    `Manager: ${manager}`,
    `Messaging: ${formatMessaging(info)}`,
    ...(meshLine ? [`Mesh: ${meshLine}`] : []),
    ...(relayLine ? [`Relay: ${relayLine}`] : []),
    `Config: ${info.configPath}`,
  ].join("\n");
}

export function readBinaryVersion(path: string): Promise<string | null> {
  return new Promise((resolve) => {
    execFile(path, ["--version"], { timeout: 2000, windowsHide: true }, (err, stdout) => {
      if (err) return resolve(null);
      // "pi-famulus 0.1.6+<sha>"
      resolve(stdout.trim().replace(/^pi-famulus\s+/, "") || null);
    });
  });
}

const STATUS_TIMEOUT_MS = 2000;

async function readMessaging(client: ManagerClient): Promise<MessagingStatus | null> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<null>((resolve) => {
    timer = setTimeout(() => resolve(null), STATUS_TIMEOUT_MS);
  });
  try {
    const status = client.status({ includeSessions: false }).then((s) => s.messaging ?? null, () => null);
    return await Promise.race([status, timeout]);
  } finally {
    clearTimeout(timer);
  }
}

async function readNetwork(client: ManagerClient): Promise<NetworkStatusOk | null> {
  if (typeof client.networkStatus !== "function") return null;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<null>((resolve) => {
    timer = setTimeout(() => resolve(null), STATUS_TIMEOUT_MS);
  });
  try {
    const net = client.networkStatus().then((n) => n, () => null);
    return await Promise.race([net, timeout]);
  } finally {
    clearTimeout(timer);
  }
}

export async function collectFamulusInfo(deps: FamulusCommandDeps): Promise<FamulusInfo> {
  const client = deps.getClient();
  const connected = client?.isAvailable() ?? false;
  const [messaging, network] = connected && client && deps.messagingEnabled !== false
    ? await Promise.all([readMessaging(client), readNetwork(client)])
    : [deps.messagingEnabled === false ? { state: "inactive", name: "", connected_peers: 0 } : null, null];
  return {
    extensionVersion: deps.extensionVersion,
    configPath: deps.configPath,
    managerPath: deps.managerPath,
    searched: deps.managerPath ? "" : deps.describeSearch(),
    binaryVersion: deps.managerPath ? await (deps.binaryVersion ?? readBinaryVersion)(deps.managerPath) : null,
    daemon: connected ? client?.managerInfo() ?? null : null,
    daemonError: connected ? "" : client?.lastError() ?? "",
    messaging,
    network,
  };
}

type OverviewChoice = "reload" | "reconnect" | "reload_network" | undefined;

/** Whether "Reconnect messaging now" makes sense for what the manager reported. */
const canReconnect = (m: MessagingStatus | null) => m?.state === "active";

/** Ask the manager to wake mesh dialers now; the notice text says how that went. */
export async function requestMessagingReconnect(client: ManagerClient | null): Promise<{ text: string; error: boolean }> {
  if (!client?.isAvailable()) return { text: "The manager is not connected.", error: true };
  try {
    await client.messagingReconnect();
    return { text: "Reconnect requested; the status refreshes below.", error: false };
  } catch (error) {
    const message = (error as Error).message;
    // An older daemon rejects the request type itself.
    if (error instanceof ManagerError && error.code === "E_BAD_REQUEST" && /unknown|unrecognized|unsupported/i.test(message)) {
      return { text: "The manager is too old to reconnect on demand; restart it.", error: true };
    }
    return { text: `Reconnect failed: ${singleLine(message)}`, error: true };
  }
}

/** Status first, then one row per settings section and the two actions. */
function showOverview(
  ctx: ExtensionCommandContext,
  info: FamulusInfo,
  configPath: string,
  storage: () => StorageSource,
): Promise<OverviewChoice> {
  const piTui = loadPiTui();
  if (!piTui) {
    ctx.ui.notify(formatFamulusInfo(info), "info");
    return Promise.resolve(undefined);
  }
  return ctx.ui.custom<OverviewChoice>((tui, theme, _kb, done) => {
    let notice = "";
    const deps = {
      tui: piTui,
      theme,
      configPath,
      requestRender: () => tui.requestRender(),
      notice: (text: string, error = false) => {
        notice = theme.fg(error ? "error" : "success", text);
      },
    };
    const items = [
      ...SETTINGS_SECTIONS.map((section) => ({
        id: `section:${section.id}`,
        label: section.label,
        description: `${section.specs.length} settings · ${section.applies}`,
        currentValue: "›",
        submenu: (_current: string, close: (value?: string) => void) => sectionPage(deps, section, () => close()),
      })),
      {
        id: "storage",
        label: "Storage",
        description: "Size of the stores under the famulus home",
        currentValue: "›",
        submenu: (_current: string, close: (value?: string) => void) => storagePage(deps, storage(), () => close()),
      },
      ...(canReconnect(info.messaging) ? [{
        id: "reconnect",
        label: "Reconnect messaging now",
        description: "Wake mesh dialers and relay immediately instead of waiting for backoff",
        currentValue: "",
        values: [""],
      }] : []),
      { id: "reload_network", label: "Hot-reload mesh & relay", description: "Apply config.json network changes in the running daemon", currentValue: "", values: [""] },
      { id: "reload", label: "Reload extension", description: "Apply extension settings now", currentValue: "", values: [""] },
    ];
    const list = new piTui.SettingsList(
      items,
      10,
      listTheme(theme),
      (id) => {
        if (id === "reload" || id === "reconnect" || id === "reload_network") done(id);
      },
      () => done(undefined),
    );
    return {
      render(width: number) {
        const status = formatFamulusInfo({
          ...info,
          messaging: info.messaging ? { ...info.messaging, error: "" } : null,
        }).split("\n");
        const lines = [theme.fg("accent", status[0]), ...status.slice(1).map((line) => {
          const at = line.indexOf(": ");
          return `  ${theme.fg("dim", line.slice(0, at + 1).padEnd(12))}${line.slice(at + 2)}`;
        })];
        const error = singleLine(info.messaging?.error ?? "");
        if (error) lines.push(...wrapTextWithAnsi(theme.fg("error", `Messaging error: ${error}`), width));
        lines.push("", ...list.render(width));
        if (notice) lines.push("", ...wrapTextWithAnsi(notice, width));
        return lines.map((line) => truncateToWidth(line, width));
      },
      invalidate: () => list.invalidate(),
      handleInput(data: string) {
        notice = "";
        list.handleInput(data);
        tui.requestRender();
      },
    };
  });
}

export function registerFamulusCommand(pi: ExtensionAPI, deps: FamulusCommandDeps): void {
  pi.registerCommand("famulus", {
    description: "Show pi-famulus status and manage its configuration",
    handler: async (_args, ctx) => {
      if (!ctx.hasUI) {
        ctx.ui.notify(formatFamulusInfo(await collectFamulusInfo(deps)), "info");
        return;
      }
      while (true) {
        const action = await showOverview(ctx, await collectFamulusInfo(deps), deps.configPath, () => storageSource(ctx, deps));
        if (action === "reconnect") {
          const outcome = await requestMessagingReconnect(deps.getClient());
          ctx.ui.notify(outcome.text, outcome.error ? "error" : "info");
          continue;
        }
        if (action === "reload_network") {
          const client = deps.getClient();
          if (!client?.isAvailable()) {
            ctx.ui.notify("The manager is not connected.", "error");
          } else {
            try {
              const res = await client.reloadMessaging();
              ctx.ui.notify(
                res.error ? `Network reload error: ${res.error}` : `Network reloaded (${res.state})`,
                res.error ? "error" : "info",
              );
            } catch (err) {
              ctx.ui.notify(`Network reload failed: ${(err as Error).message}`, "error");
            }
          }
          continue;
        }
        if (action === "reload") {
          await ctx.reload();
          return;
        }
        return;
      }
    },
  });
}
