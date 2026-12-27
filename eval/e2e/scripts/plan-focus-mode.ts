/**
 * Track 2 E2E: work_mode=focus disables bash auto-backgrounding past foregroundBudgetMs.
 */
import { call, type FauxScript, say } from "../faux-dsl.ts";

const script: FauxScript = {
  steps: [
    call("bash", { command: "echo focus-start; sleep 1.2; echo focus-inline-ok" }),
    say("Focus bash completed inline."),
  ],
};
export default script;
