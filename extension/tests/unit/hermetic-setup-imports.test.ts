/**
 * hermetic-env.ts runs before the environment is isolated, and imports the
 * marker module: that must not initialise the pi SDK, which reads the
 * developer's home and variables as it loads.
 */
import { expect, it, vi } from "vitest";

const sdk = vi.hoisted(() => ({ loaded: false }));
vi.mock("@earendil-works/pi-coding-agent", () => {
  sdk.loaded = true;
  return { getAgentDir: () => "" };
});

it("loads the hermetic marker without the pi SDK", async () => {
  vi.resetModules();
  const marker = await import("../setup/require-hermetic");
  expect(marker.HERMETIC_MARKER).toBeTypeOf("symbol");
  expect(sdk.loaded).toBe(false);
});
