/**
 * Track 2 E2E (D2): non-waking `pi -p` print mode hides task_start/monitor
 * and runs bash synchronously past foregroundBudgetMs to completion.
 */
import { call, type FauxScript, lastToolResult, say, textOf } from "../faux-dsl.ts";

const script: FauxScript = {
  steps: [
    call("bash", { command: "echo print-start; sleep 1.2; echo PRINT_FG_OK" }),
    (ctx) => {
      const text = textOf(lastToolResult(ctx, "bash"));
      return say(text.includes("PRINT_FG_OK") ? "PRINT_DONE" : `PRINT_FAIL:${text}`);
    },
  ],
};
export default script;
