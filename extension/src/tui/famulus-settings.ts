/**
 * The settings pages of /famulus: every documented config.json key, grouped
 * by who reads it, edited one value at a time (docs/config.md).
 */
import { mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { hostname } from "node:os";
import { dirname } from "node:path";
import type { PiTuiInteractive, PiTuiModule, PiTuiSettingItem, PiTuiSettingsListTheme } from "./pi-tui-load";

type Kind = "int" | "text" | "secret" | "bool" | "enum" | "duration";

export interface SettingSpec {
  /** Key path inside config.json. */
  path: string[];
  kind: Kind;
  /** What an unset key means, as shown in the list. */
  default: string;
  description: string;
  values?: string[];
  /** The shortest duration the daemon takes. */
  minSeconds?: number;
}

export interface SettingsSection {
  id: string;
  label: string;
  /** When a change takes effect, unless a key says otherwise. */
  applies: string;
  specs: Array<SettingSpec & { applies?: string }>;
}

const RELOAD = "reload the extension to apply";
const LIVE = "applies immediately";
const RESTART = "restart the manager daemon to apply";

const int = (path: string[], def: string, description: string, applies?: string) => ({
  path,
  kind: "int" as const,
  default: def,
  description,
  ...(applies ? { applies } : {}),
});

export const SETTINGS_SECTIONS: SettingsSection[] = [
  {
    id: "extension",
    label: "Extension",
    applies: RELOAD,
    specs: [
      int(["foregroundBudgetMs"], "20000", "How long bash waits before moving a command to the background (ms)."),
      { path: ["session", "detachOnShutdown"], kind: "bool", default: "false", description: "On shutdown, close the manager socket without aborting hosted children or stopping shells and monitors. Also PI_FAMULUS_DETACH_ON_SHUTDOWN=1." },
      int(["subagentBudgetMs"], "45000", "Default wait before a subagent call runs in the background (ms); subagent.budgetMs overrides it."),
      { path: ["managerPath"], kind: "text", default: "auto", description: "Explicit pi-famulus executable; empty resolves it automatically." },
      { path: ["logLevel"], kind: "enum", values: ["debug", "info", "warn", "error"], default: "info", description: "Log level." },
      {
        path: ["peerApproval"],
        kind: "bool",
        default: "false",
        description: "Require local user confirmation for consequential steps requested by cross-session peers (off by default).",
        applies: LIVE,
      },
    ],
  },
  {
    id: "subagent",
    label: "Subagents",
    applies: RELOAD,
    specs: [
      int(["subagent", "budgetMs"], "45000", "Per-call backgrounding budget (ms)."),
      int(["subagent", "timeoutMs"], "1800000", "Soft per-turn budget (ms); reaching it does not stop the child."),
      int(["subagent", "overrunRepeatMs"], "600000", "Interval between repeated overrun notifications (ms)."),
      int(["subagent", "hardTimeoutMs"], "0", "Per-turn abort limit (ms); 0 disables it."),
      int(["subagent", "stallMs"], "300000", "Abort a child with no events for this long (ms)."),
      int(["subagent", "stallRetries"], "1", "Automatic retries after a stall."),
      int(["subagent", "stallRetryDelayMs"], "5000", "Delay before retrying a stalled child (ms)."),
      int(["subagent", "decisionTimeoutMs"], "600000", "Maximum wait for the parent to answer a decision request (ms)."),
      { path: ["subagent", "piCommand"], kind: "text", default: "pi", description: "Pi executable, shell command, or JSON argv array for hosted children." },
      int(["subagent", "idleMinMs"], "120000", "Minimum warm idle lifetime before parking (ms). Read by the daemon.", LIVE),
      int(["subagent", "idleGraceMs"], "15000", "Grace period after the estimated prompt-cache expiry (ms). Read by the daemon.", LIVE),
      int(["subagent", "idleMaxMs"], "3600000", "Maximum warm idle lifetime (ms). Read by the daemon.", LIVE),
    ],
  },
  {
    id: "daemon",
    label: "Manager daemon",
    applies: LIVE,
    specs: [
      { path: ["maxLoad"], kind: "text", default: "auto", description: "Host/managed load cap for shell queueing: positive number, auto (CPU count), or off.", applies: LIVE },
      { path: ["loadPolicy"], kind: "enum", values: ["hybrid", "managed", "host"], default: "hybrid", description: "Shell load scheduling policy: hybrid (managed + host with floor), managed (own tasks only), or host.", applies: LIVE },
      int(["maxWarmAgents"], "4", "Maximum warm hosted agents."),
      { path: ["goneSessionRetention"], kind: "duration", default: "24h", description: "How long files of disconnected sessions are kept (30m, 24h, 7d, 0s).", applies: RESTART },
      { path: ["emptySessionRetention"], kind: "duration", default: "5m", description: "How long files of a disconnected session with no task and no agent record are kept.", applies: RESTART },
      { path: ["finishedTaskRetention"], kind: "duration", default: "24h", description: "How long finished task records and output are kept.", applies: RESTART },
      { path: ["parkedAgentRetention"], kind: "duration", default: "24h", description: "How long a parked hosted child's control record is kept.", applies: RESTART },
      { path: ["finishedAgentRetention"], kind: "duration", default: "24h", description: "How long finished subagent records and transcripts are kept. Read by the extension.", applies: LIVE },
      { path: ["subagentSessionRetention"], kind: "duration", default: "60d", minSeconds: 86_400, description: "How long a hosted child's conversation file is kept in the archive after its last write (at least 1d).", applies: RESTART },
      int(["hosted", "parentDisconnectGraceMs"], "0", "How long a crashed parent may stay gone before running hosted children are aborted (ms). 0 aborts immediately."),
      int(["logMaxBytes"], "16777216", "Rotate manager.log and events.jsonl when a file reaches this many bytes. 0 disables rotation."),
      int(["logMaxFiles"], "4", "How many log files to keep, including the current one."),
    ],
  },
  {
    id: "messaging",
    label: "Network (Mesh & Relay)",
    applies: "hot-reload or restart daemon",
    specs: [
      { path: ["messaging", "name"], kind: "text", default: hostname(), description: "Device name shown to peers; the hostname when unset." },
      { path: ["messaging", "localOnly"], kind: "bool", default: "false", description: "Only local sessions; no mesh dial or listen." },
      { path: ["messaging", "mesh", "listen"], kind: "text", default: "0.0.0.0:7447", description: "Mesh TCP listen address (host:port)." },
      { path: ["messaging", "mesh", "lanDiscovery"], kind: "bool", default: "true", description: "Broadcast/listen for LAN peers on UDP 239.255.74.47:7447." },
      { path: ["messaging", "relay", "url"], kind: "text", default: "unset", description: "Relay WebSocket URL (wss://.../relay/v1)." },
      { path: ["messaging", "relay", "key"], kind: "secret", default: "unset", description: "Relay 64-hex SPKI pin." },
      { path: ["messaging", "remoteMessages"], kind: "enum", values: ["allow", "refuse"], default: "allow", description: "Whether messages from other machines are accepted." },
    ],
  },
  {
    id: "advanced-messaging",
    label: "Advanced messaging",
    applies: RESTART,
    specs: [
      { path: ["messaging", "mcpListen"], kind: "text", default: "off", description: "MCP listener address; empty disables it." },
      { path: ["messaging", "mcpToken"], kind: "secret", default: "generated", description: "MCP bearer token; generated and stored privately when unset." },
      { path: ["messaging", "mcpAllowNonLoopback"], kind: "bool", default: "false", description: "Permit a non-loopback MCP listener (needs mcpToken)." },
      { path: ["messaging", "sock"], kind: "text", default: "default", description: "Local bridge socket path." },
      { path: ["messaging", "stateDir"], kind: "text", default: "~/.pi/agent/pi-famulus/messaging", description: "Device identity and bridge state directory." },
    ],
  },
];

type Json = Record<string, unknown>;

export function readConfigText(path: string): string {
  try {
    return readFileSync(path, "utf8");
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return "{}\n";
    throw error;
  }
}

function parseConfig(text: string): Json {
  const parsed: unknown = JSON.parse(text);
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new Error("config.json must contain a JSON object");
  }
  return parsed as Json;
}

export function readConfig(path: string): Json {
  return parseConfig(readConfigText(path));
}

function writeConfigObject(path: string, config: Json): void {
  mkdirSync(dirname(path), { recursive: true });
  const temporary = `${path}.${process.pid}.tmp`;
  try {
    writeFileSync(temporary, `${JSON.stringify(config, null, 2)}\n`, "utf8");
    renameSync(temporary, path);
  } finally {
    rmSync(temporary, { force: true });
  }
}

/** Validate a whole edited file and write it. */
export function writeConfigText(path: string, text: string): void {
  writeConfigObject(path, parseConfig(text));
}

function lookup(config: Json, path: string[]): unknown {
  let node: unknown = config;
  for (const key of path) {
    if (typeof node !== "object" || node === null || Array.isArray(node)) return undefined;
    node = (node as Json)[key];
  }
  return node;
}

/**
 * Set one key (undefined removes it), re-reading the file first so edits
 * made elsewhere since the page opened survive.
 */
export function setConfigValue(path: string, keyPath: string[], value: unknown): void {
  const config = readConfig(path);
  let node = config;
  const parents: { node: Json; key: string }[] = [];
  for (const key of keyPath.slice(0, -1)) {
    const next = node[key];
    if (next === undefined && value === undefined) return;
    if (next === undefined) node[key] = {};
    else if (typeof next !== "object" || next === null || Array.isArray(next)) {
      throw new Error(`${key} in config.json is not an object`);
    }
    parents.push({ node, key });
    node = node[key] as Json;
  }
  const leaf = keyPath[keyPath.length - 1];
  if (value === undefined) {
    if (!Object.hasOwn(node, leaf)) return;
    delete node[leaf];
    for (const parent of parents.reverse()) {
      if (Object.keys(node).length !== 0) break;
      delete parent.node[parent.key];
      node = parent.node;
    }
  } else node[leaf] = value;
  writeConfigObject(path, config);
}

/** The value shown in the list for a key's current setting. */
export function displayValue(spec: SettingSpec, raw: unknown): string {
  if (raw === undefined || raw === null || raw === "") return spec.default;
  if (spec.kind === "secret") return "set";
  return typeof raw === "string" ? raw : JSON.stringify(raw);
}

/** Parse typed text into the stored value; undefined removes the key. */
export function parseInput(spec: SettingSpec, text: string): { value: unknown } | { error: string } {
  const trimmed = text.trim();
  if (trimmed === "") return { value: undefined };
  switch (spec.kind) {
    case "int":
      return /^\d+$/.test(trimmed) ? { value: Number(trimmed) } : { error: "Enter a whole number, or nothing for the default." };
    case "duration": {
      const match = /^(\d+)([smhd])$/.exec(trimmed);
      if (!match) return { error: "Enter a duration such as 30m, 24h, 7d or 0s." };
      const seconds = Number(match[1]) * { s: 1, m: 60, h: 3600, d: 86_400 }[match[2] as "s" | "m" | "h" | "d"];
      return seconds >= (spec.minSeconds ?? 0) ? { value: trimmed } : { error: "Enter at least 1d." };
    }
    case "bool":
      return trimmed === "true" || trimmed === "false" ? { value: trimmed === "true" } : { error: "Enter true or false." };
    case "enum":
      return spec.values?.includes(trimmed) ? { value: trimmed } : { error: `Enter one of: ${spec.values?.join(", ")}.` };
    default:
      return { value: trimmed };
  }
}

export interface SettingsPageDeps {
  tui: PiTuiModule;
  theme: { fg(color: string, text: string): string };
  configPath: string;
  requestRender(): void;
  /** Report a save or its failure under the list. */
  notice(text: string, error?: boolean): void;
}

export function listTheme(theme: SettingsPageDeps["theme"]): PiTuiSettingsListTheme {
  return {
    label: (text, selected) => (selected ? theme.fg("accent", text) : text),
    value: (text, selected) => (selected ? theme.fg("accent", text) : theme.fg("muted", text)),
    description: (text) => theme.fg("dim", text),
    cursor: theme.fg("accent", "→ "),
    hint: (text) => theme.fg("dim", text),
  };
}

const keyOf = (spec: SettingSpec) => spec.path.join(".");

function describe(spec: SettingSpec & { applies?: string }, section: SettingsSection, raw: unknown): string {
  const state = raw === undefined ? `not set (default ${spec.default})` : `default ${spec.default}`;
  return `${spec.description} · ${state} · ${spec.applies ?? section.applies}`;
}

/** One-line text editor for a single key. */
function valueEditor(
  deps: SettingsPageDeps,
  spec: SettingSpec,
  raw: unknown,
  save: (value: unknown) => boolean,
  done: (shown?: string) => void,
): PiTuiInteractive {
  const input = new deps.tui.Input();
  input.focused = true;
  if (spec.kind !== "secret" && raw !== undefined && raw !== null) {
    // A paste leaves the cursor after the text; setValue would leave it at 0.
    input.handleInput(`\x1b[200~${typeof raw === "string" ? raw : JSON.stringify(raw)}\x1b[201~`);
  }
  const hint =
    spec.kind === "secret"
      ? "enter save · empty keeps the current value · esc cancel"
      : `enter save · empty resets to ${spec.default} · esc cancel`;
  let error = "";
  input.onSubmit = (text) => {
    if (spec.kind === "secret" && text.trim() === "") return done();
    const parsed = parseInput(spec, text);
    if ("error" in parsed) {
      error = parsed.error;
      deps.requestRender();
      return;
    }
    error = "";
    if (save(parsed.value)) done(displayValue(spec, parsed.value));
  };
  input.onEscape = () => done();
  return {
    render: (width) => [
      deps.theme.fg("accent", keyOf(spec)),
      deps.theme.fg("dim", spec.description),
      "",
      ...input.render(width),
      "",
      error ? deps.theme.fg("error", error) : deps.theme.fg("dim", hint),
    ],
    invalidate: () => input.invalidate(),
    handleInput: (data) => input.handleInput(data),
  };
}

/** The list of one section's keys; esc returns to the overview. */
export function sectionPage(deps: SettingsPageDeps, section: SettingsSection, close: () => void): PiTuiInteractive {
  let config: Json;
  try {
    config = readConfig(deps.configPath);
  } catch (error) {
    deps.notice(`Cannot read ${deps.configPath}: ${(error as Error).message}`, true);
    config = {};
  }
  const specs = new Map(section.specs.map((spec) => [keyOf(spec), spec]));
  const save = (spec: SettingSpec & { applies?: string }, value: unknown): boolean => {
    try {
      setConfigValue(deps.configPath, spec.path, value);
    } catch (error) {
      deps.notice(`${keyOf(spec)} was not saved: ${(error as Error).message}`, true);
      return false;
    }
    deps.notice(`Saved ${keyOf(spec)}; ${spec.applies ?? section.applies}.`);
    return true;
  };
  const items: PiTuiSettingItem[] = section.specs.map((spec) => {
    const raw = lookup(config, spec.path);
    const item: PiTuiSettingItem = {
      id: keyOf(spec),
      label: section.id === "messaging" ? spec.path.slice(1).join(".") : spec.path[spec.path.length - 1],
      description: describe(spec, section, raw),
      currentValue: displayValue(spec, raw),
    };
    if (spec.kind === "bool") item.values = ["true", "false"];
    else if (spec.kind === "enum") item.values = spec.values;
    else {
      item.submenu = (_current, done) =>
        valueEditor(deps, spec, lookup(readConfigOrEmpty(deps.configPath), spec.path), (value) => save(spec, value), done);
    }
    return item;
  });
  const list = new deps.tui.SettingsList(
    items,
    12,
    listTheme(deps.theme),
    (id, value) => {
      const spec = specs.get(id);
      if (!spec || (!spec.values && spec.kind !== "bool")) return;
      const parsed = parseInput(spec, value);
      if ("value" in parsed && !save(spec, parsed.value)) {
        list.updateValue(id, displayValue(spec, lookup(readConfigOrEmpty(deps.configPath), spec.path)));
      }
    },
    close,
  );
  return {
    render: (width) => [deps.theme.fg("accent", section.label), "", ...list.render(width)],
    invalidate: () => list.invalidate(),
    handleInput: (data) => list.handleInput(data),
  };
}

function readConfigOrEmpty(path: string): Json {
  try {
    return readConfig(path);
  } catch {
    return {};
  }
}
