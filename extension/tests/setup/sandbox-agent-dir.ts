/** For test files only: hermetic-env.ts must not load the pi SDK. */
import { getAgentDir } from "@earendil-works/pi-coding-agent";
import { requireHermetic } from "./require-hermetic";

/** pi's agent directory in this test file's sandbox. */
export function sandboxAgentDir(): string {
  requireHermetic();
  return getAgentDir();
}
