/**
 * Track 2 E2E: codemode=on structured tools.bash waits past foregroundBudgetMs,
 * resolves non-zero exit_code normally, and blocks monitor/task_start inside scripts.
 */
import { call, type FauxScript, say } from "../faux-dsl.ts";

const CODE = `
const res = await tools.bash({ command: "echo cm-start; sleep 1.0; echo from-script; exit 7" });
let blockedMonitor = false;
try { await tools.monitor({ command: "echo hi", description: "nope" }); } catch { blockedMonitor = true; }
let blockedTaskStart = false;
try { await tools.task_start({ command: "echo hi" }); } catch { blockedTaskStart = true; }
return \`EXIT_WAS=\${res.exit_code} BLOCKED_MONITOR=\${blockedMonitor} BLOCKED_TASK_START=\${blockedTaskStart}\`;
`;

const script: FauxScript = {
  steps: [
    call("codemode", { code: CODE }),
    say("Codemode=on check finished."),
  ],
};
export default script;
