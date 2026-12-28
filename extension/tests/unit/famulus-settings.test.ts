import { join } from "node:path";
import { expect, it } from "vitest";
import { readConfig, SETTINGS_SECTIONS, setConfigValue, writeConfigText } from "../../src/tui/famulus-settings";
import { makeTempDir } from "./intercom-harness";

it("prunes an empty mesh when clearing the listen address, but keeps configured peers", () => {
  const { dir, cleanup } = makeTempDir("fam-settings-");
  try {
    const path = join(dir, "config.json");
    const listen = ["messaging", "mesh", "listen"];
    writeConfigText(path, JSON.stringify({ messaging: { name: "castle" }, unrelated: {} }));
    setConfigValue(path, listen, "localhost:7443");
    expect(readConfig(path)).toEqual({
      messaging: { name: "castle", mesh: { listen: "localhost:7443" } }, unrelated: {},
    });
    setConfigValue(path, listen, undefined);
    expect(readConfig(path)).toEqual({ messaging: { name: "castle" }, unrelated: {} });

    const peers = [{ address: "remote.lan:7443" }];
    setConfigValue(path, ["messaging", "mesh", "peers"], peers);
    setConfigValue(path, listen, "localhost:7443");
    setConfigValue(path, listen, undefined);
    expect(readConfig(path)).toEqual({ messaging: { name: "castle", mesh: { peers } }, unrelated: {} });
  } finally {
    cleanup();
  }
});

it("exposes peerApproval as a boolean toggle defaulting to false under extension settings", () => {
  const extensionSection = SETTINGS_SECTIONS.find((s) => s.id === "extension");
  expect(extensionSection).toBeDefined();
  expect(extensionSection!.specs[0].path).toEqual(["foregroundBudgetMs"]);
  const spec = extensionSection!.specs.find((s) => s.path.length === 1 && s.path[0] === "peerApproval");
  expect(spec).toMatchObject({
    path: ["peerApproval"],
    kind: "bool",
    default: "false",
  });
});

it("lists every retention key the daemon reads, with its default", () => {
  const daemon = SETTINGS_SECTIONS.find((section) => section.id === "daemon")!;
  const retention = Object.fromEntries(
    daemon.specs.filter((spec) => spec.path[0].endsWith("Retention")).map((spec) => [spec.path[0], [spec.kind, spec.default]]),
  );
  expect(retention).toEqual({
    goneSessionRetention: ["duration", "24h"],
    emptySessionRetention: ["duration", "5m"],
    parkedAgentRetention: ["duration", "24h"],
    subagentSessionRetention: ["duration", "60d"],
    finishedTaskRetention: ["duration", "24h"],
  });
});

it("shows finishedAgentRetention as the extension's, taking effect without a restart", () => {
  const section = SETTINGS_SECTIONS.find((s) => s.specs.some((spec) => spec.path[0] === "finishedAgentRetention"))!;
  const spec = section.specs.find((spec) => spec.path[0] === "finishedAgentRetention")!;
  expect(section.label).not.toBe("Manager daemon");
  expect(spec.applies ?? section.applies).toBe("applies immediately");
  expect(spec.description).toContain("Read by the extension");
});
