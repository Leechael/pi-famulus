<!-- Model-visible texts of the task_start tool (Candidate B explicit background entry). Built into src/prompts.generated.ts by npm run prompts. -->

# description

Hand off a finite command in {{shell}}. Let the command write normally to stdout and stderr: the runner saves its complete untruncated log to <output-file> and delivers that path in the completion wake on exit. Returns a task ID immediately.

# snippet

Hand off a finite shell command (full stdout/stderr saved to <output-file>).

# param: command

Command to run in the current working directory, printing normally to stdout and stderr so its complete output is saved to <output-file>.

# param: timeout

Execution limit in seconds, excluding queue time. Expiry stops the command.

# param: description

Optional short description of this command.

# result: queued

Task {{taskId}} is accepted and queued for capacity; its full output is captured automatically to <output-file> for the completion wake. If the user explicitly asked for another unrelated task, complete that first; otherwise, end your turn right now with one brief plain-text status sentence (zero tool calls) so the wake can deliver the result.

# result: running

Task {{taskId}} started and is now running in the background; its full output is captured automatically to <output-file> for the completion wake. If the user explicitly asked for another unrelated task, complete that first; otherwise, end your turn right now with one brief plain-text status sentence (zero tool calls) so the wake can deliver the result.
