# Prompts

Every text a model sees from this extension lives here, one file per owner: a tool (`tools/`, child-session tools under `tools/child/`), the system-prompt guidelines, the builtin agents, and the fixed texts inside wakes. [INDEX.md](INDEX.md) lists every prompt id, its kind, and its ablatable segments.

pi loads the extension's TypeScript directly, so these files are compiled into `src/prompts.generated.ts` (committed). After editing, run:

```bash
npm run prompts
```

A test fails if the generated module or the index is stale.

## Format

```markdown
# description            ← prompt id <file path>.description, e.g. tools.bash.description
Text up to the next "# " heading; leading and trailing blank lines are dropped.

# rules (list)           ← a string[]: one "- " item per entry
- First rule.

# result: backgrounded   ← "result: backgrounded" → id tools.bash.result.backgrounded
Command "{{command}}" …  ← {{name}} placeholders, filled in code with fill(id, vars)
```

- `<!--seg:segment.id-->…<!--/seg-->` marks a span the eval can remove (`eval/ablation/manifest.json` refers to it by id). The markers are not part of the text.
- No line may end in whitespace: editors strip it and the text would change silently. Spaces between pieces that code joins belong in the code.
- Changing a prompt changes what models see: rerun the eval (see `eval/README.md`).

## Prompt engineering principles

Validated by the 2026-12-30 10-model × 10-scenario (`k=5`) evaluation ([eval/2026-12-30-POSITIVE-DIRECTIVES-REVIEW.md](../../eval/2026-12-30-POSITIVE-DIRECTIVES-REVIEW.md)):

- **State positive next actions, not prohibition lists**: Avoid naming forbidden tools (`do not call task_output/task_list`), which primes models (especially Kimi/MiniMax) to invoke them ("pink elephant" effect). Describe each tool by the exact situation where it *is* useful (`task_output` after a wake/event delivers a truncated preview; `task_list` for a forgotten task ID or user overview).
- **Explain the causal wake mechanism**: State *why* the turn must end (`Wakes are delivered only after your turn ends` / `so the wake can deliver the result`). Models stop polling reliably once they understand that holding the turn delays delivery.
- **Give a concrete turn-ending output at the end of C1 receipts**: End every background/monitor receipt with `"If the user explicitly asked for another unrelated task, complete that first; otherwise, end your turn right now with one brief plain-text status sentence (zero tool calls) so the wake can deliver the result."` Concrete output format + recency position eliminates both think-action divergence and invented busywork (`read`/`ls`).
- **Explain automatic capture positively**: Tell models to let commands write normally to stdout/stderr so the runner captures the complete untruncated log to `<output-file>`, rather than forbidding redirection.
- **Eliminate unintended wording triggers**: Avoid phrases like `"Returns immediately."` on `task_output` (induces cheap non-blocking peeks) or `"already running"` on `task_start` (induces `task_list` checks for a presumed pre-existing job).
