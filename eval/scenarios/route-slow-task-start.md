<!-- Eval scenario route-slow-task-start. The grader and fixture are in ablation/plan-contract-scenarios.ts. -->

# tests

in orchestrate mode, starts a known-slow (~30-35s) finite command immediately via task_start on turn 1 instead of blocking in bash for 20s, does not poll or hunt for .output before the wake, and reports the RESULT token after completion

# prompt

Run `./slow-verify.sh` (it takes about 30–35 seconds) and tell me the exact `RESULT:` line it prints when it finishes. Nothing else depends on its output right now.
