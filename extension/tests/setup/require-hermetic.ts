/**
 * The check that hermetic-env.ts ran before a test derives a path under the
 * pi home. Without it those paths are the developer's own `~/.pi`.
 */
import { getAgentDir } from "@earendil-works/pi-coding-agent";

/** Set on globalThis by hermetic-env.ts, so no child process inherits it. */
export const HERMETIC_MARKER = Symbol.for("pi-famulus.test.hermetic");

export function requireHermetic(): void {
  if ((globalThis as { [HERMETIC_MARKER]?: boolean })[HERMETIC_MARKER] !== true) {
    throw new Error("Refusing to run without the hermetic test setup: run vitest from extension/ (cd extension && npm test).");
  }
}

/** pi's agent directory in this test file's sandbox. */
export function sandboxAgentDir(): string {
  requireHermetic();
  return getAgentDir();
}
