import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import {
  DEFAULT_SUBAGENT_CONFIG,
  effectiveMessagingEnabled,
  loadConfig,
  MAX_TIMER_DELAY_MS,
  MESH_MEMBERSHIP_FILE,
  MESH_ROOT_KEY_FILE,
  resolveSubagentConfig,
  shouldDetachOnShutdown,
} from "../../src/config";
import type { FamulusConfig } from "../../src/config";

function makeConfig(subagent?: FamulusConfig["subagent"]): FamulusConfig {
  return {
    foregroundBudgetMs: 20000,
    subagentBudgetMs: 45000,
    managerPath: null,
    logLevel: "info",
    ...(subagent !== undefined ? { subagent } : {}),
  };
}

describe("messaging opt-in config", () => {
  it.each([
    [{}, false],
    [{ messaging: { server: "https://relay.example", token: "legacy" } }, false],
    [{ messaging: { enabled: false } }, false],
    [{ messaging: { enabled: "true" } }, false],
    [{ messaging: { enabled: 1 } }, false],
    [{ messaging: { enabled: true } }, true],
  ])("requires the literal enabled boolean: %j", (raw, enabled) => {
    const home = mkdtempSync(join(tmpdir(), "famulus-msg-cfg-"));
    try {
      expect(effectiveMessagingEnabled(home, loadConfig(home))).toBe(false);
      writeFileSync(join(home, "config.json"), JSON.stringify(raw));
      expect(effectiveMessagingEnabled(home, loadConfig(home))).toBe(enabled);
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
  });
});

/**
 * The manager decides whether messaging runs: `Config::effective_enabled` in
 * manager/src/intercom/config.rs, with `has_mesh_identity` in
 * manager/src/intercom/mesh/identity.rs. The extension has to reach the same
 * answer from the same files, or it registers no messaging tools while the
 * manager runs the bridge. Every identity file below is one the manager writes.
 */
describe("messaging auto-enable follows the manager", () => {
  const MEMBERSHIP = "mesh-membership.bin";
  const ROOT_KEY = "mesh-root.pk8";
  const RELAY = { url: "wss://relay.example/relay/v1", key: "ab".repeat(32) };
  const ENDPOINT = { name: "hook", url: "https://hook.example/in" };
  const TRIGGERS = { localOnly: true, relay: RELAY, mcpListen: "127.0.0.1:7448", endpoints: [ENDPOINT] };

  let root: string;
  let home: string;
  beforeEach(() => {
    root = mkdtempSync(join(tmpdir(), "famulus-msg-auto-"));
    home = join(root, "home");
    mkdirSync(home);
  });
  afterEach(() => rmSync(root, { recursive: true, force: true }));

  const put = (...parts: string[]) => {
    const file = join(...parts);
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, "x");
  };
  const configure = (messaging: unknown) => writeFileSync(join(home, "config.json"), JSON.stringify({ messaging }));
  // The platform is pinned so the cases mean the same on every CI runner.
  const enabled = (platform: NodeJS.Platform = "linux") => effectiveMessagingEnabled(home, loadConfig(home), platform);

  it("checks the identity file names the manager writes", () => {
    const identityRs = readFileSync(join(import.meta.dirname, "../../../manager/src/intercom/mesh/identity.rs"), "utf8");
    const rustConst = (name: string) => new RegExp(`const ${name}: &str = "([^"]+)";`).exec(identityRs)?.[1];
    expect(rustConst("MEMBERSHIP_FILE")).toBe(MEMBERSHIP);
    expect(rustConst("ROOT_KEY_FILE")).toBe(ROOT_KEY);
    expect(MESH_MEMBERSHIP_FILE).toBe(MEMBERSHIP);
    expect(MESH_ROOT_KEY_FILE).toBe(ROOT_KEY);
  });

  it.each([
    [MEMBERSHIP, true],
    [ROOT_KEY, true],
    // has_mesh_identity counts the membership and the root key, not the device key.
    ["mesh-device.pk8", false],
  ])("<home>/messaging/mesh/%s alone -> %s", (file, expected) => {
    expect(enabled()).toBe(false);
    put(home, "messaging", "mesh", file);
    expect(enabled()).toBe(expected);
  });

  it.each(["mesh/device.pkcs8", "mesh/membership"])("<home>/%s, which the manager never writes, alone -> false", (path) => {
    put(home, ...path.split("/"));
    expect(enabled()).toBe(false);
  });

  it("follows an absolute messaging.stateDir instead of the default directory", () => {
    const state = join(root, "state");
    configure({ stateDir: state });
    put(home, "messaging", "mesh", MEMBERSHIP);
    expect(enabled()).toBe(false);
    put(state, "mesh", MEMBERSHIP);
    expect(enabled()).toBe(true);
  });

  it.each([
    [{ localOnly: true }, true],
    [{ localOnly: false }, false],
    [{ relay: RELAY }, true],
    [{ relay: null }, false],
    [{ mcpListen: "127.0.0.1:7448" }, true],
    [{ mcpListen: "" }, false],
    [{ endpoints: [ENDPOINT] }, true],
    [{ endpoints: [] }, false],
  ])("no identity on disk, messaging %j -> %s", (messaging, expected) => {
    configure(messaging);
    expect(enabled()).toBe(expected);
  });

  it("lets an explicit enabled: false beat the identity files and every trigger", () => {
    put(home, "messaging", "mesh", MEMBERSHIP);
    put(home, "messaging", "mesh", ROOT_KEY);
    configure(TRIGGERS);
    expect(enabled()).toBe(true);
    configure({ ...TRIGGERS, enabled: false });
    expect(enabled()).toBe(false);
  });

  it("auto-enables nothing on Windows, where the manager runs no bridge, and still obeys an explicit enabled", () => {
    put(home, "messaging", "mesh", MEMBERSHIP);
    configure(TRIGGERS);
    expect(enabled("darwin")).toBe(true);
    expect(enabled("win32")).toBe(false);
    configure({ enabled: true });
    expect(enabled("win32")).toBe(true);
  });

  it("needs nothing on disk for an explicit enabled: true, and stays off with nothing at all", () => {
    expect(enabled()).toBe(false);
    configure({});
    expect(enabled()).toBe(false);
    configure({ enabled: true });
    expect(enabled()).toBe(true);
  });
});

describe("resolveSubagentConfig stall retries", () => {
  it("defaults to one auto-resume after a 5s delay", () => {
    const resolved = resolveSubagentConfig(makeConfig());
    expect(resolved.stallRetries).toBe(1);
    expect(resolved.stallRetryDelayMs).toBe(5000);
    expect(DEFAULT_SUBAGENT_CONFIG.stallRetries).toBe(1);
  });

  it("reads stallRetries and stallRetryDelayMs from the subagent section", () => {
    const resolved = resolveSubagentConfig(
      makeConfig({ stallRetries: 3, stallRetryDelayMs: 1000 }),
    );
    expect(resolved.stallRetries).toBe(3);
    expect(resolved.stallRetryDelayMs).toBe(1000);
  });

  it("allows 0 retries (settle stalled immediately, the pre-fix behavior)", () => {
    const resolved = resolveSubagentConfig(makeConfig({ stallRetries: 0 }));
    expect(resolved.stallRetries).toBe(0);
  });

  it("caps timer delays at the Node setTimeout maximum (P2)", () => {
    // Beyond ~2^31-1ms Node clamps setTimeout to ~1ms, which would fire the
    // retry almost immediately instead of waiting — cap instead.
    const resolved = resolveSubagentConfig(
      makeConfig({ stallMs: 1e308, stallRetryDelayMs: 1e308 }),
    );
    expect(resolved.stallMs).toBe(MAX_TIMER_DELAY_MS);
    expect(resolved.stallRetryDelayMs).toBe(MAX_TIMER_DELAY_MS);
  });

  it("floors fractional values and ignores negatives", () => {
    const resolved = resolveSubagentConfig(
      makeConfig({ stallRetries: 2.9, stallRetryDelayMs: -5 }),
    );
    expect(resolved.stallRetries).toBe(2);
    expect(resolved.stallRetryDelayMs).toBe(5000); // negative ignored
  });
});

describe("resolveSubagentConfig soft deadline", () => {
  it("defaults: 30 min soft budget, reminder every 10 min, no hard ceiling", () => {
    const resolved = resolveSubagentConfig(makeConfig());
    expect(resolved.timeoutMs).toBe(1_800_000);
    expect(resolved.overrunRepeatMs).toBe(600_000);
    expect(resolved.hardTimeoutMs).toBe(0);
  });

  it("reads overrunRepeatMs and hardTimeoutMs from the subagent section", () => {
    const resolved = resolveSubagentConfig(makeConfig({ overrunRepeatMs: 120_000, hardTimeoutMs: 7_200_000 }));
    expect(resolved.overrunRepeatMs).toBe(120_000);
    expect(resolved.hardTimeoutMs).toBe(7_200_000);
  });

  it("loads both keys from config.json", () => {
    const home = mkdtempSync(join(tmpdir(), "famulus-cfg-"));
    try {
      writeFileSync(join(home, "config.json"), JSON.stringify({ subagent: { overrunRepeatMs: 300_000, hardTimeoutMs: 5_400_000 } }));
      const resolved = resolveSubagentConfig(loadConfig(home));
      expect(resolved.overrunRepeatMs).toBe(300_000);
      expect(resolved.hardTimeoutMs).toBe(5_400_000);
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
  });

  it("keeps the defaults for invalid values and caps timer delays", () => {
    const bad = resolveSubagentConfig(makeConfig({ overrunRepeatMs: 0, hardTimeoutMs: -1 }));
    expect(bad.overrunRepeatMs).toBe(600_000); // 0 would mean a reminder storm
    expect(bad.hardTimeoutMs).toBe(0);
    const huge = resolveSubagentConfig(makeConfig({ overrunRepeatMs: 1e308, hardTimeoutMs: 1e308 }));
    expect(huge.overrunRepeatMs).toBe(MAX_TIMER_DELAY_MS);
    expect(huge.hardTimeoutMs).toBe(MAX_TIMER_DELAY_MS);
  });
});

describe("session.detachOnShutdown", () => {
  it("is off unless the config boolean or env flag is set", () => {
    const home = mkdtempSync(join(tmpdir(), "famulus-detach-cfg-"));
    const env: NodeJS.ProcessEnv = {};
    try {
      expect(shouldDetachOnShutdown(loadConfig(home), env)).toBe(false);
      writeFileSync(join(home, "config.json"), JSON.stringify({ session: { detachOnShutdown: true } }));
      expect(loadConfig(home).session?.detachOnShutdown).toBe(true);
      expect(shouldDetachOnShutdown(loadConfig(home), env)).toBe(true);
      expect(shouldDetachOnShutdown(loadConfig(home), { PI_FAMULUS_DETACH_ON_SHUTDOWN: "0" })).toBe(false);
      expect(shouldDetachOnShutdown(loadConfig(home), { PI_FAMULUS_DETACH_ON_SHUTDOWN: "1" })).toBe(true);
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
  });
});

describe("peerApproval", () => {
  it("defaults to false, loads true, and ignores non-boolean values", () => {
    const home = mkdtempSync(join(tmpdir(), "famulus-peer-approval-cfg-"));
    try {
      expect(loadConfig(home).peerApproval).toBe(false);
      writeFileSync(join(home, "config.json"), JSON.stringify({ peerApproval: true }));
      expect(loadConfig(home).peerApproval).toBe(true);
      writeFileSync(join(home, "config.json"), JSON.stringify({ peerApproval: false }));
      expect(loadConfig(home).peerApproval).toBe(false);
      writeFileSync(join(home, "config.json"), JSON.stringify({ peerApproval: "yes" }));
      expect(loadConfig(home).peerApproval).toBe(false);
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
  });
});
