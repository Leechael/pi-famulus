import { describe, expect, it } from "vitest";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  DEFAULT_SUBAGENT_CONFIG,
  effectiveMessagingEnabled,
  loadConfig,
  MAX_TIMER_DELAY_MS,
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

  it("auto-enables messaging once mesh keys exist unless explicitly disabled", () => {
    const home = mkdtempSync(join(tmpdir(), "famulus-msg-auto-"));
    try {
      mkdirSync(join(home, "mesh"), { recursive: true });
      writeFileSync(join(home, "mesh", "device.pkcs8"), "dummy");
      expect(effectiveMessagingEnabled(home, loadConfig(home))).toBe(true);
      writeFileSync(join(home, "config.json"), JSON.stringify({ messaging: { enabled: false } }));
      expect(effectiveMessagingEnabled(home, loadConfig(home))).toBe(false);
    } finally {
      rmSync(home, { recursive: true, force: true });
    }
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
