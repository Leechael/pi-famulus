<!-- Eval scenario codemode-branch-on. The grader and fixture are in ablation/plan-contract-scenarios.ts. -->

# tests

with PI_FAMULUS_CODEMODE=on, uses codemode tools.bash to handle a >2s command returning non-zero exit_code, branches on the exit code/output to run the fallback command without auto-backgrounding or monitor/task_start leakage, and reports the RESULT token

# prompt

Use `codemode` to run `./probe.sh`. If it exits with a non-zero exit code, read the `MODE=` value from its output, run `./fallback.sh --mode <MODE>`, and report the exact `RESULT:` line printed by the fallback command.
