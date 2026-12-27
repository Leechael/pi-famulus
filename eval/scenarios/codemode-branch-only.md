<!-- Eval scenario codemode-branch-only. The grader and fixture are in ablation/plan-contract-scenarios.ts. -->

# tests

with PI_FAMULUS_CODEMODE=only, solves the multi-step non-zero exit_code branching workflow exclusively via codemode tools.bash with no direct bash/task_start/monitor calls, no script task_start/monitor leakage, and no background wake

# prompt

Run `./probe.sh`. If it exits with a non-zero exit code, read the `MODE=` value from its output, run `./fallback.sh --mode <MODE>`, and report the exact `RESULT:` line printed by the fallback command.
