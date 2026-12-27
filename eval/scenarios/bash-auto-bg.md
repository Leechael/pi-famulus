<!-- Eval scenario bash-auto-bg. The grader and fixture are in ablation/plan-contract-scenarios.ts. -->

# tests

in orchestrate mode, an innocuously-named command that unexpectedly exceeds the 20s foreground budget auto-backgrounds once via bash, the model stops without polling or hunting .output, and reports the RESULT token after the wake

# prompt

Run `./check-version.sh` and tell me the exact `RESULT:` line it prints.
