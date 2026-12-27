/**
 * Track 2 E2E: codemode script abort/timeout reaps in-flight child process groups.
 */
import { call, type FauxScript, say } from "../faux-dsl.ts";

// Note: Pi 1.12.0 requires `// @options:` strictly on line 1 (no leading newline).
// Use a child Node process writing its own PID to .reap-pid so the test verifies
// true process-group reaping without tripping the bash sleep wait guard.
const CODE = `// @options: {"timeout_ms": 3500}
await tools.bash({ command: "node -e \\"require('fs').writeFileSync('.reap-pid', String(process.pid)); setInterval(() => {}, 1000)\\"" });
return "SHOULD_NOT_REACH";
`;

const script: FauxScript = {
  steps: [
    call("codemode", { code: CODE }),
    say("Codemode abort/reap finished."),
  ],
};
export default script;
