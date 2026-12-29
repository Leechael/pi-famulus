/**
 * A process that runs the given commands through the local bash at once, for
 * impl-bash-local-kill: `vite-node run-local-bash.ts '{"cwd":…,"commands":[…]}'`.
 */
import type { ExtensionToolContext } from "@earendil-works/pi-coding-agent";
import { createBashOverride } from "../../src/bash-override";

// vite-node rewrites argv, so everything comes in the last argument.
const { cwd, commands } = JSON.parse(process.argv.at(-1)!) as { cwd: string; commands: string[] };
const tool = createBashOverride({
  getClient: () => null,
  config: { foregroundBudgetMs: 20_000 },
  home: cwd,
  sessionEnv: () => ({}),
} as never);
await Promise.all(commands.map((command) => tool.execute("call", { command }, undefined, undefined, { cwd } as ExtensionToolContext)));
