import { join } from "node:path";
import { expect, it } from "vitest";
import { parseInput, readConfig, SETTINGS_SECTIONS, setConfigValue, writeConfigText } from "../../src/tui/famulus-settings";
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

it("lists every retention setting with its default and when a change applies", () => {
  const retention = SETTINGS_SECTIONS.flatMap((section) =>
    section.specs
      .filter((spec) => spec.path.at(-1)!.endsWith("Retention"))
      .map((spec) => [spec.path.join("."), spec.default, spec.applies ?? section.applies]));
  const restart = "restart the manager daemon to apply";
  expect(retention.sort()).toEqual([
    ["emptySessionRetention", "5m", restart],
    ["finishedAgentRetention", "24h", "applies immediately"],
    ["finishedTaskRetention", "24h", restart],
    ["goneSessionRetention", "24h", restart],
    ["parkedAgentRetention", "24h", restart],
    ["subagentSessionRetention", "60d", restart],
  ]);
});

it("takes no conversation retention under a day, and only there", () => {
  const specs = SETTINGS_SECTIONS.flatMap((section) => section.specs);
  const spec = (key: string) => specs.find((s) => s.path.join(".") === key)!;
  const sessions = spec("subagentSessionRetention");
  for (const text of ["0s", "86399s", "1439m", "23h", "0d"]) {
    expect(parseInput(sessions, text)).toEqual({ error: "Enter at least 1d." });
  }
  for (const text of ["86400s", "1440m", "24h", "1d"]) expect(parseInput(sessions, text)).toEqual({ value: text });
  expect(parseInput(sessions, "")).toEqual({ value: undefined });
  expect(sessions.description).toContain("at least 1d");
  expect(parseInput(spec("finishedAgentRetention"), "0s")).toEqual({ value: "0s" });
});
