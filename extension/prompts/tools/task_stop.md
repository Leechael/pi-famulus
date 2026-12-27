<!-- Model-visible texts of the task_stop tool. Built into src/prompts.generated.ts by npm run prompts. -->

# description

Cancel a queued task or request a stop for a running task by ID. An already finished task is unchanged.

# snippet

Stop a task by ID.

# param: task_id

ID returned for this session's task.

# result: cancelled-queued

Task {{taskId}} cancelled before it started.

# result: stopped

Stop requested for task {{taskId}}. Exit not yet confirmed.

# result: already-ended

Task {{taskId}} had already completed ({{outcome}}). Nothing was stopped.
