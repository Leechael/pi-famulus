/**
 * Track 2 E2E: task_start hands off immediately with pathless C1 receipt,
 * then delivers <output-file> in the C4 completion wake.
 */
import { call, type FauxScript, lastInputText, say } from "../faux-dsl.ts";

const script: FauxScript = {
  steps: [
    call("task_start", { command: "echo ts-start; sleep 1.2; echo ts-canary-9012" }),
    say("Started via task_start; ending my turn."),
    (ctx) => say(`TASK-START-WAKE ${lastInputText(ctx).includes("ts-canary-9012") ? "saw-canary" : "no-canary"}`),
  ],
};
export default script;
