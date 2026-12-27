/**
 * Track 2 E2E (D1): bash with timeout <= foregroundBudgetMs terminates inline
 * with a timeout error and never emits an auto-background receipt or wake.
 */
import { call, type FauxScript, say } from "../faux-dsl.ts";

const script: FauxScript = {
  steps: [
    call("bash", { command: "echo d1-start; sleep 3", timeout: 1 }),
    say("D1 timeout check finished."),
  ],
};
export default script;
