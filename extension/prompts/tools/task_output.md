<!-- Model-visible texts of the task_output tool. Built into src/prompts.generated.ts by npm run prompts. -->

# description

Inspect a byte range of a task's captured log after a wake or event delivers a truncated preview. Omit cursor for the tail; pass next_cursor to read forward.

# snippet

Read a specific range of captured output.

# param: task_id

ID returned for this session's task.

# param: cursor

Byte offset. Omit for the tail.

# param: max_bytes

Bytes to read. Default 65536, maximum 1048576.

# hint: still-running

The task is still running. Read another byte range only if details are needed; otherwise end your turn without a tool call.

# error: no-new-output

No new output from {{taskId}} since your last read. {{hint}}
