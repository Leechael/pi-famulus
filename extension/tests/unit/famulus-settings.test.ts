import { join } from "node:path";
import { expect, it } from "vitest";
import { readConfig, setConfigValue, writeConfigText } from "../../src/tui/famulus-settings";
import { makeTempDir } from "./intercom-harness";

it("prunes an empty mesh when clearing the listen address, but keeps configured peers", () => {
  const { dir, cleanup } = makeTempDir("fam-settings-");
  try {
    const path = join(dir, "config.json");
    const listen = ["messaging", "mesh", "listen"];
    writeConfigText(path, JSON.stringify({ messaging: { enabled: true }, unrelated: {} }));
    setConfigValue(path, listen, "localhost:7443");
    expect(readConfig(path)).toEqual({
      messaging: { enabled: true, mesh: { listen: "localhost:7443" } }, unrelated: {},
    });
    setConfigValue(path, listen, undefined);
    expect(readConfig(path)).toEqual({ messaging: { enabled: true }, unrelated: {} });

    const peers = [{ address: "remote.lan:7443" }];
    setConfigValue(path, ["messaging", "mesh", "peers"], peers);
    setConfigValue(path, listen, "localhost:7443");
    setConfigValue(path, listen, undefined);
    expect(readConfig(path)).toEqual({ messaging: { enabled: true, mesh: { peers } }, unrelated: {} });
  } finally {
    cleanup();
  }
});
