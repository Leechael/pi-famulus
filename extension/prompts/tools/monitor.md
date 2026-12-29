<!-- Model-visible texts of the monitor tool. Built into src/prompts.generated.ts by npm run prompts. -->

# description

<!--seg:tooldesc.monitor-follow-->Watch for readiness or changes before exit. Emit one line per change and report terminal failures.<!--/seg--> <!--seg:tooldesc.monitor-silence-->Silence is not success.<!--/seg--> <!--seg:tooldesc.monitor-wake-on-->Only lines matching wake_on wake you; other lines remain in the log.<!--/seg--> For an exit result alone, use task_start.

# snippet

React to readiness or changes before a command exits.

# rules (list)

- <!--seg:rules.monitor-use-->Use monitor to watch for readiness or condition changes rather than sleeping or polling in bash.<!--/seg-->

# param: command

A line-buffered producer. Emit an event when the condition changes.

# param: description

Short human-readable description of what is being watched.

# param: timeout_ms

Duration in milliseconds for a user-requested time limit (min {{minMs}}, max {{maxMs}}). Without it, runs until exit or stop; persistent:false applies {{defaultMs}}ms. Exclusive with persistent:true.

# param: persistent

Run until exit, stop, or session end. Exclusive with timeout_ms.

# param: dedup_window_ms

Deduplication window for complete lines (default 60000ms; 0 disables; max 3600000).

# param: wake_on

Only matching lines trigger events. Other lines remain in the log.

# param: stall_after_ms

Send one notice when nothing is printed for this long (min {{minMs}}, max {{maxMs}}).

# param: fingerprint_mode

Default exact. ignore-timestamps ignores only leading/trailing ISO timestamps when deduplicating.

# event: stalled

[No output for {{idle}}; the monitor is still running. No further stall notice until output resumes.]

# result: started

<!--seg:result.monitor-started-instruction-->It is now watching; readiness has not occurred yet. Matching lines, errors, and process exit are delivered automatically in a wake after your turn ends. If the user explicitly asked for another unrelated task, complete that first; otherwise, end your turn right now with one brief plain-text status sentence (zero tool calls) so the wake can deliver the event.<!--/seg-->
