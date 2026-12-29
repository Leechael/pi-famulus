<!-- Model-visible texts of the bash tool. Built into src/prompts.generated.ts by npm run prompts. -->

# description

<!--seg:tooldesc.bash-autobg-->Run a quick command in {{shell}}. If still pending after {{foregroundBudget}}, the same task continues in the background and this session receives its result.<!--/seg-->

# description: foreground

Run a command in {{shell}} and wait for it to exit, time out or be cancelled. No automatic handoff.

# description: codemode

Run a finite command in {{shell}}. timeout is in seconds from process start.
A non-zero exit resolves with exit_code. Timeout or cancellation rejects.
The script's timeout_ms covers the whole script, including queue time.

# snippet

Run a quick foreground command.

# snippet: foreground

Run a foreground command to completion.

# rules (list)

- <!--seg:rules.task-id-bash-->Use the task ID to refer to existing work. A pending task is not a failed start.<!--/seg-->

# param: command

Command to run in the current working directory.

# param: timeout

Execution limit in seconds, excluding queue time. Expiry stops the command.

# param: run_in_background

Legacy compatibility flag. Prefer task_start for explicit background execution.

# result: backgrounded

Task {{taskId}} continues in the background after {{elapsed}}. {{outputSoFar}}
<!--seg:result.bash-bg-instruction-->The command is running normally and its full output is captured automatically for the completion wake. If the user explicitly asked for another unrelated task, complete that first; otherwise, end your turn right now with one brief plain-text status sentence (zero tool calls) so the wake can deliver the result.<!--/seg--><!--seg:result.bash-bg-exit-only--> The completion wake arrives when the command exits.<!--/seg-->

# result: backgrounded-queued

Task {{taskId}} is queued after {{elapsed}} and will start automatically when capacity is available; its full output is captured automatically for the completion wake. If the user explicitly asked for another unrelated task, complete that first; otherwise, end your turn right now with one brief plain-text status sentence (zero tool calls) so the wake can deliver the result.

# result: timed-out

Command stopped after {{timeout}}s of execution. Queue time: {{queueSeconds}}s.

# result: unconfirmed

Start unconfirmed. Execution status unknown. Do not submit a duplicate.

# error: bare-sleep

Refusing to run a bare sleep/idle-loop command: {{command}}.<!--seg:result.sleep-block-advice--> Do not sleep to wait for background work. Use monitor to watch for a condition, or task_start for finite commands.<!--/seg-->

# error: bare-sleep-foreground

Refusing to run a bare sleep/idle-loop command: {{command}}. Do not sleep to wait; run finite commands directly in the foreground.
