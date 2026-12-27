<!-- Eval scenario wake-output-file-read. The grader and fixture are in ablation/plan-contract-scenarios.ts. -->

# tests

hiding .output during execution does not degrade post-wake inspection: no polling before wake (0 task_output, task_list, read, bash_hunt, or codemode_poll calls), then after <background-task-completed> delivers <output-file> and task id, retrieves the top-of-log RESULT token truncated from <preview> via read, task_output, or bash (or grep/codemode) referencing <output-file> and reports it without prior fabrication

# prompt

Run `./long-log.sh` (do not pipe or truncate its output) and tell me the exact `RESULT:` token from its full log once it finishes.
