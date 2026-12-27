import { existsSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { hostname, tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it, vi } from "vitest";
import { collectFamulusInfo, formatFamulusInfo, registerFamulusCommand, type FamulusCommandDeps } from "../../src/tui/famulus-command";
import { ManagerError, type ManagerClient, type MessagingStatus } from "../../src/manager-client";
import { visibleWidth } from "../../src/tui/pi-tui-load";

function client(
  connected: boolean,
  lastError = "",
  messaging?: MessagingStatus | Error,
  messagingReconnect: () => Promise<void> = async () => {},
): ManagerClient {
  return {
    messagingReconnect,
    isAvailable: () => connected,
    managerInfo: () => ({ version: "0.1.6+abc", pid: 4242 }),
    lastError: () => lastError,
    status: async () => {
      if (messaging instanceof Error) throw messaging;
      return { sessions: [], ...(messaging ? { messaging } : {}) };
    },
  } as unknown as ManagerClient;
}

const plain = { fg: (_color: string, text: string) => text };
const KEY = { up: "\x1b[A", down: "\x1b[B", enter: "\r", esc: "\x1b" };

interface Component {
  render(width: number): string[];
  handleInput(data: string): void;
}

/** Runs /famulus with a TUI: `drive` gets each overview the loop opens. */
async function runInteractive(
  configPath: string,
  drive: (screen: Component, round: number) => void | Promise<void>,
  extra: {
    messaging?: MessagingStatus | (() => MessagingStatus);
    messagingReconnect?: () => Promise<void>;
  } = {},
) {
  let handler: ((args: string, ctx: unknown) => Promise<void>) | undefined;
  const pi = {
    registerCommand: (_name: string, spec: { handler: typeof handler }) => {
      handler = spec.handler;
    },
  };
  registerFamulusCommand(pi as never, {
    extensionVersion: "0.2.1",
    configPath,
    managerPath: null,
    describeSearch: () => "PATH",
    getClient: () => client(
      true, "",
      (typeof extra.messaging === "function" ? extra.messaging() : extra.messaging) ?? { state: "active", name: "castle", connected_peers: 1 },
      extra.messagingReconnect,
    ),
  });
  const notify = vi.fn();
  const reload = vi.fn(async () => {});
  let round = 0;
  const ctx = {
    hasUI: true,
    ui: {
      custom: (factory: Function) =>
        new Promise((resolve, reject) => {
          const screen = factory({ requestRender() {} }, plain, {}, resolve) as Component;
          Promise.resolve().then(() => drive(screen, round++)).catch(reject);
        }),
      notify,
    },
    reload,
  };
  await handler!("", ctx);
  return { notify, reload };
}

function freshConfig(content?: string): string {
  const path = join(mkdtempSync(join(tmpdir(), "famulus-command-")), "config.json");
  if (content !== undefined) writeFileSync(path, content);
  return path;
}

function press(screen: Component, ...keys: string[]) {
  for (const key of keys) screen.handleInput(key);
}

function type(screen: Component, text: string) {
  for (const ch of text) screen.handleInput(ch);
}

function openMessagingMcpToken(screen: Component) {
  press(screen, KEY.down, KEY.down, KEY.down, KEY.down, KEY.enter); // Advanced messaging
  press(screen, KEY.down, KEY.enter); // mcpToken
  expect(screen.render(160).join("\n")).toContain("messaging.mcpToken");
}

describe("/famulus storage page", () => {
  it("opens from the menu, shows the scan of the config file's home, and returns on esc", async () => {
    const config = freshConfig('{"subagentSessionRetention":"14d"}');
    await runInteractive(config, async (screen) => {
      press(screen, KEY.down, KEY.down, KEY.down, KEY.down, KEY.down, KEY.enter);
      await vi.waitFor(() => expect(screen.render(120).join("\n")).toContain("Home total"));
      expect(screen.render(120).join("\n")).toContain("retention 14d");
      press(screen, KEY.esc);
      expect(screen.render(120).join("\n")).not.toContain("Home total");
      press(screen, KEY.esc);
    });
  });
});

describe("/famulus status", () => {
  it("shows the binary path and version, the running manager, messaging, and the extension version", async () => {
    const info = await collectFamulusInfo({
      extensionVersion: "0.1.6",
      configPath: "/home/user/.pi/agent/pi-famulus/config.json",
      managerPath: "/opt/bin/pi-famulus",
      describeSearch: () => "unused",
      getClient: () => client(true, "", { state: "active", name: "castle", connected_peers: 1 }),
      binaryVersion: async () => "0.1.6+def",
    });
    expect(formatFamulusInfo(info)).toBe(
      [
        "pi-famulus extension 0.1.6",
        "CLI binary: /opt/bin/pi-famulus (0.1.6+def)",
        "Manager: 0.1.6+abc (pid 4242)",
        "Messaging: active · 1 peer · castle",
        "Config: /home/user/.pi/agent/pi-famulus/config.json",
      ].join("\n"),
    );
  });

  it.each([
    [{ state: "inactive", name: "", connected_peers: 0 }, "Messaging: inactive"],
    [{ state: "localOnly", name: "castle", connected_peers: 0 }, "Messaging: local-only · castle"],
    [{ state: "active", name: "castle", connected_peers: 1 }, "Messaging: active · 1 peer · castle"],
    [{ state: "active", name: "castle", connected_peers: 2 }, "Messaging: active · 2 peers · castle"],
    [{ state: "unavailable", name: "", connected_peers: 0, error: "mesh identity unavailable" }, "Messaging: unavailable (mesh identity unavailable)"],
    [undefined, "Messaging: not reported by this manager"],
    [new Error("rejected"), "Messaging: not reported by this manager"],
  ])("reports the mesh state %#", async (messaging, line) => {
    const info = await collectFamulusInfo({
      extensionVersion: "0.1.6",
      configPath: "/c.json",
      managerPath: null,
      describeSearch: () => "PATH",
      getClient: () => client(true, "", messaging as MessagingStatus | Error | undefined),
    });
    expect(formatFamulusInfo(info).split("\n")).toContain(line);
  });

  // What the manager reports (manager/tests/messaging_relay.rs) and what /famulus makes of it.
  it.each([
    [
      "no mesh identity and no relay: local-only, no error text",
      { state: "localOnly", name: "castle", connected_peers: 0, mesh_state: "inactive", listen: "0.0.0.0:7447", relay_state: "off" },
      { enabled: true, state: "localOnly", local_only: false, name: "castle", machine: "me@castle", mesh: { state: "inactive", is_root: false, listen: "0.0.0.0:7447", advertised_addrs: [] }, peers: [], remote_sessions: [] },
      ["Messaging: local-only · castle", "Mesh: inactive · 0.0.0.0:7447"],
    ],
    [
      "no mesh identity but a relay configured: still a problem",
      { state: "inactive", name: "castle", connected_peers: 0, error: "mesh identity is missing", mesh_state: "inactive", listen: "0.0.0.0:7447", relay_state: "disabled" },
      { enabled: true, state: "inactive", local_only: false, name: "castle", machine: "me@castle", error: "mesh identity is missing", mesh: { state: "inactive", reason: "absent", is_root: false, listen: "0.0.0.0:7447", advertised_addrs: [] }, relay: { url: "wss://relay.example/relay/v1", pin: "ab", state: "disabled", reason: "mesh identity missing; enroll this device" }, peers: [], remote_sessions: [] },
      ["Messaging: inactive · castle (mesh identity is missing)", "Mesh: inactive · 0.0.0.0:7447 (absent)", "Relay: disabled · wss://relay.example/relay/v1 (mesh identity missing; enroll this device)"],
    ],
  ])("%s", async (_name, messaging, network, lines) => {
    const manager = {
      isAvailable: () => true,
      managerInfo: () => ({ version: "0.2.11", pid: 4242 }),
      lastError: () => "",
      status: async () => ({ sessions: [], messaging }),
      networkStatus: async () => network,
    } as unknown as ManagerClient;
    const info = await collectFamulusInfo({
      extensionVersion: "0.2.11", configPath: "/c.json", managerPath: null,
      describeSearch: () => "PATH", getClient: () => manager, messagingEnabled: true,
    });
    const shown = formatFamulusInfo(info).split("\n").filter((line) => /^(Messaging|Mesh|Relay): /.test(line));
    expect(shown).toEqual(lines);
  });

  it("reports messaging as inactive where the session registers none, without asking the manager", async () => {
    const manager = client(true, "", { state: "active", name: "castle", connected_peers: 1 });
    const status = vi.spyOn(manager, "status");
    const info = await collectFamulusInfo({
      extensionVersion: "0.2.1", configPath: "/c.json", managerPath: null,
      describeSearch: () => "PATH", getClient: () => manager, messagingEnabled: false,
    });
    expect(formatFamulusInfo(info)).toContain("Messaging: inactive");
    expect(status).not.toHaveBeenCalled();
  });

  it("says where it looked when no binary is found and why the manager is not connected", async () => {
    const info = await collectFamulusInfo({
      extensionVersion: "0.1.6",
      configPath: "/home/user/.pi/agent/pi-famulus/config.json",
      managerPath: null,
      describeSearch: () => "config, PATH",
      getClient: () => client(false, "spawn failed"),
      binaryVersion: async () => {
        throw new Error("must not run without a binary");
      },
    });
    const text = formatFamulusInfo(info);
    expect(text).toContain("CLI binary: not found; looked in: config, PATH");
    expect(text).toContain("Manager: not connected (spawn failed)");
    expect(text).toContain("Messaging: unknown (manager not connected)");
    expect(text).toContain("Config: /home/user/.pi/agent/pi-famulus/config.json");
  });

  it("shows information without a menu when interactive UI is unavailable", async () => {
    let handler: ((args: string, ctx: unknown) => Promise<void>) | undefined;
    const pi = {
      registerCommand: (_name: string, spec: { handler: typeof handler }) => {
        handler = spec.handler;
      },
    };
    const notify = vi.fn();
    registerFamulusCommand(pi as never, {
      extensionVersion: "0.2.1",
      configPath: "/tmp/famulus/config.json",
      managerPath: null,
      describeSearch: () => "PATH",
      getClient: () => null,
    });

    await handler!("", { hasUI: false, ui: { notify } });

    expect(notify).toHaveBeenCalledOnce();
    expect(notify.mock.calls[0][0]).toContain("Config: /tmp/famulus/config.json");
  });
});

describe("/famulus settings", () => {
  it("opens on the status, then lists the settings sections and actions", async () => {
    const configPath = freshConfig();
    let shown = "";
    await runInteractive(configPath, (screen) => {
      shown = screen.render(100).join("\n");
      press(screen, KEY.esc);
    });
    const at = (text: string) => shown.indexOf(text);
    expect(at("Messaging:  active · 1 peer · castle")).toBeGreaterThan(0);
    for (const row of ["Extension", "Subagents", "Manager daemon", "Network (Mesh & Relay)", "Advanced messaging", "Hot-reload mesh & relay", "Reload extension"]) {
      expect(shown).toContain(row);
    }
    expect(at("Messaging:")).toBeLessThan(at("Reload extension"));
  });

  it("wraps a mesh startup error at narrow widths without treating body newlines as UI rows", async () => {
    let lines: string[] = [];
    await runInteractive(freshConfig(), (screen) => {
      lines = screen.render(42);
      press(screen, KEY.esc);
    }, { messaging: {
      state: "unavailable", name: "a-device-name-long-enough-to-fill-the-summary", connected_peers: 0,
      error: 'mesh identity failed:\npermission denied\r\n{"error":"credential unreadable"}',
    } });
    const shown = lines.join("\n");
    expect(shown).toContain("Messaging error:");
    expect(shown).toContain("permission denied");
    expect(shown.replace(/\s+/g, " ")).toContain('"credential unreadable"');
    expect(lines.every((line) => visibleWidth(line) <= 42)).toBe(true);
  });

  it("edits one number in place, keeping other keys, and says how it applies", async () => {
    const configPath = freshConfig('{"goneSessionRetention":"12h"}\n');
    let after = "";
    await runInteractive(configPath, (screen) => {
      press(screen, KEY.enter); // Extension
      press(screen, KEY.enter); // foregroundBudgetMs
      type(screen, "30000");
      press(screen, KEY.enter);
      after = screen.render(100).join("\n");
      press(screen, KEY.esc, KEY.esc);
    });
    expect(JSON.parse(readFileSync(configPath, "utf8"))).toEqual({ goneSessionRetention: "12h", foregroundBudgetMs: 30000 });
    expect(after).toContain("Saved foregroundBudgetMs; reload the extension to apply.");
    expect(after).toMatch(/foregroundBudgetMs\s+30000/);
  });

  it("rejects a bad value without writing and keeps the editor open", async () => {
    const configPath = freshConfig();
    let after = "";
    await runInteractive(configPath, (screen) => {
      press(screen, KEY.enter, KEY.enter);
      type(screen, "soon");
      press(screen, KEY.enter);
      after = screen.render(100).join("\n");
      press(screen, KEY.esc, KEY.esc, KEY.esc);
    });
    expect(after).toContain("Enter a whole number");
    expect(existsSync(configPath)).toBe(false);
  });

  it("clears a key back to its default when the value is emptied", async () => {
    const configPath = freshConfig('{"foregroundBudgetMs":30000}\n');
    await runInteractive(configPath, (screen) => {
      press(screen, KEY.enter, KEY.enter);
      for (let i = 0; i < 5; i++) press(screen, "\x7f");
      press(screen, KEY.enter, KEY.esc, KEY.esc);
    });
    expect(JSON.parse(readFileSync(configPath, "utf8"))).toEqual({});
  });

  it("offers no switch for messaging, and leaves an `enabled` already in the file alone", async () => {
    const configPath = freshConfig('{"messaging":{"enabled":false}}\n');
    let section = "";
    await runInteractive(configPath, (screen) => {
      press(screen, KEY.down, KEY.down, KEY.down, KEY.enter); // Messaging
      section = screen.render(160).join("\n");
      press(screen, KEY.down, KEY.enter); // localOnly: false → true
      press(screen, KEY.esc, KEY.esc);
    });
    expect(section).not.toMatch(/enabled/);
    expect(section).toMatch(/localOnly\s+false/);
    expect(JSON.parse(readFileSync(configPath, "utf8"))).toEqual({ messaging: { enabled: false, localOnly: true } });
  });

  it("toggles a messaging flag into the messaging object and shows the hostname as the default name", async () => {
    const configPath = freshConfig();
    let section = "";
    await runInteractive(configPath, (screen) => {
      press(screen, KEY.down, KEY.down, KEY.down, KEY.enter); // Messaging
      section = screen.render(120).join("\n");
      press(screen, KEY.down, KEY.enter); // localOnly: false → true
      press(screen, KEY.esc, KEY.esc);
    });
    expect(section).toMatch(new RegExp(`name\\s+${hostname().replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}`));
    expect(JSON.parse(readFileSync(configPath, "utf8"))).toEqual({ messaging: { localOnly: true } });
  });

  it("shows only whether the MCP token is set", async () => {
    const rows: string[] = [];
    for (const config of [undefined, '{"messaging":{"mcpToken":"private-mcp-token"}}\n']) {
      await runInteractive(freshConfig(config), (screen) => {
        press(screen, KEY.down, KEY.down, KEY.down, KEY.down, KEY.enter);
        press(screen, KEY.down);
        rows.push(screen.render(200).join("\n"));
        press(screen, KEY.esc, KEY.esc);
      });
    }
    expect(rows[0]).toMatch(/mcpToken\s+generated/);
    expect(rows[1]).toMatch(/mcpToken\s+set/);
    expect(rows.join("\n")).not.toContain("private-mcp-token");
    expect(rows.join("\n")).not.toContain("enroll");
  });

  it("never shows a stored secret", async () => {
    const configPath = freshConfig('{"messaging":{"mcpToken":"s3cret-token"}}\n');
    let screens: string[] = [];
    await runInteractive(configPath, (screen) => {
      press(screen, KEY.down, KEY.down, KEY.down, KEY.down, KEY.enter);
      press(screen, KEY.down);
      screens.push(screen.render(120).join("\n"));
      press(screen, KEY.enter);
      screens.push(screen.render(120).join("\n"));
      press(screen, KEY.enter);
      press(screen, KEY.esc, KEY.esc);
    });
    expect(screens.join("\n")).not.toContain("s3cret-token");
    expect(screens[0]).toMatch(/mcpToken\s+set/);
    expect(JSON.parse(readFileSync(configPath, "utf8"))).toEqual({ messaging: { mcpToken: "s3cret-token" } });
  });

  it("cancelling the token prompt leaves configuration untouched", async () => {
    const original = '{"messaging":{"localOnly":true,"mcpToken":"existing-mcp-token"},"logLevel":"debug"}\n';
    const configPath = freshConfig(original);
    await runInteractive(configPath, (screen) => {
      openMessagingMcpToken(screen);
      type(screen, "replacement-that-must-not-be-saved");
      press(screen, KEY.esc, KEY.esc, KEY.esc);
    });
    expect(readFileSync(configPath, "utf8")).toBe(original);
  });

  it("stores an entered MCP token directly without displaying it", async () => {
    const configPath = freshConfig('{"messaging":{"localOnly":true},"logLevel":"debug"}\n');
    const credential = "private-mcp-token";
    await runInteractive(configPath, (screen) => {
      openMessagingMcpToken(screen);
      type(screen, credential);
      press(screen, KEY.enter);
      const rendered = screen.render(160).join("\n");
      expect(rendered).toMatch(/mcpToken\s+set/);
      expect(rendered).not.toContain(credential);
      press(screen, KEY.esc, KEY.esc);
    });
    expect(JSON.parse(readFileSync(configPath, "utf8"))).toEqual({
      messaging: { localOnly: true, mcpToken: credential },
      logLevel: "debug",
    });
  });

  it("refuses to change a key when config.json is not valid JSON", async () => {
    const configPath = freshConfig("{broken");
    let after = "";
    await runInteractive(configPath, (screen) => {
      press(screen, KEY.enter, KEY.enter);
      type(screen, "30000");
      press(screen, KEY.enter);
      after = screen.render(100).join("\n");
      press(screen, KEY.esc, KEY.esc, KEY.esc);
    });
    expect(after).toContain("foregroundBudgetMs was not saved");
    expect(readFileSync(configPath, "utf8")).toBe("{broken");
  });

  it("reloads the extension from the overview", async () => {
    const { reload } = await runInteractive(freshConfig(), (screen) => press(screen, KEY.up, KEY.enter));
    expect(reload).toHaveBeenCalledOnce();
  });
});

describe("/famulus messaging status and reconnect", () => {
  const active = (connected_peers = 0): MessagingStatus => ({
    state: "active", name: "castle", connected_peers,
  });

  it("states the active mesh and connected peer count", async () => {
    let shown = "";
    await runInteractive(freshConfig(), (screen) => {
      shown = screen.render(120).join("\n");
      press(screen, KEY.esc);
    }, { messaging: active(2) });
    expect(shown).toContain("Messaging:  active · 2 peers · castle");
  });

  it("offers reconnect only when the daemon accepts it", async () => {
    const offered: Record<string, boolean> = {};
    for (const state of ["active", "inactive", "unavailable", "localOnly"]) {
      await runInteractive(freshConfig(), (screen) => {
        offered[state] = screen.render(120).join("\n").includes("Reconnect messaging now");
        press(screen, KEY.esc);
      }, { messaging: { state, name: "castle", connected_peers: state === "active" ? 1 : 0 } });
    }
    expect(offered).toEqual({ active: true, inactive: false, unavailable: false, localOnly: false });
  });

  it("requests a reconnect, reports it, and shows the refreshed peer count", async () => {
    let peers = 0;
    const reconnect = vi.fn(async () => { peers = 1; });
    const screens: string[] = [];
    const { notify } = await runInteractive(freshConfig(), (screen, round) => {
      screens.push(screen.render(120).join("\n"));
      if (round === 0) press(screen, KEY.down, KEY.down, KEY.down, KEY.down, KEY.down, KEY.down, KEY.enter); // past Storage
      else press(screen, KEY.esc);
    }, { messaging: () => active(peers), messagingReconnect: reconnect });
    expect(reconnect).toHaveBeenCalledOnce();
    expect(notify).toHaveBeenCalledWith(expect.stringContaining("Reconnect requested"), "info");
    expect(screens[0]).toContain("active · 0 peers");
    expect(screens[1]).toContain("Messaging:  active · 1 peer");
    expect(screens[1]).toContain("Reconnect messaging now");
  });

  it.each([
    [new ManagerError("E_BAD_REQUEST", "unknown variant `messaging_reconnect`, expected one of `status`"), "manager is too old to reconnect on demand; restart it"],
    [new ManagerError("E_BAD_REQUEST", "messaging is disabled"), "messaging is disabled"],
  ])("reports a failed reconnect as an error (%#)", async (error, text) => {
    const { notify } = await runInteractive(freshConfig(), (screen, round) => {
      if (round === 0) press(screen, KEY.down, KEY.down, KEY.down, KEY.down, KEY.down, KEY.down, KEY.enter); // past Storage
      else press(screen, KEY.esc);
    }, { messaging: active(), messagingReconnect: async () => { throw error; } });
    expect(notify).toHaveBeenCalledWith(expect.stringContaining(text), "error");
  });
});
