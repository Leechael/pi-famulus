<!-- Model-visible texts of the task_start tool (Candidate B explicit background entry). Built into src/prompts.generated.ts by npm run prompts. -->

# description

Hand off a finite command in {{shell}}. Returns a task ID on acceptance, not the command result. This session receives a notification when the task ends.

# snippet

Hand off a finite shell command.

# param: command

Command to run in the current working directory.

# param: timeout

Execution limit in seconds, excluding queue time. Expiry stops the command.

# param: description

Optional short description of this command.

# result: queued

Task {{taskId}} accepted; queued for capacity. This session will be notified when it ends; do not call task_output or task_list to wait.

# result: running

Task {{taskId}} started in the background. This session will be notified when it ends; do not call task_output or task_list to check progress—if no independent work remains, end this turn with no tool call.
