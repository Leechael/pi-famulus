/**
 * Track 2 E2E: codemode=only executes tools.bash cleanly without direct bash/task_start/monitor.
 */
import { call, type FauxScript, say } from "../faux-dsl.ts";

const CODE = `
const names = ALL_TOOLS.map((t) => t.name);
const hasLeak = names.includes("monitor") || names.includes("task_start");
const res = await tools.bash({ command: "echo only-start; sleep 0.9; echo only-ok" });
return \`ONLY_OK=\${!hasLeak && res.exit_code === 0 && res.output.includes("only-ok")}\`;
`;

const script: FauxScript = {
  steps: [
    call("codemode", { code: CODE }),
    say("Codemode=only check finished."),
  ],
};
export default script;
