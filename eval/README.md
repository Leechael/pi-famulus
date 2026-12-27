# eval/ — does each prompt and mechanism earn its place?

Two layers, one harness:

| Layer | What it tests | Model | Cost |
|---|---|---|---|
| **E2E** (`e2e/`) | The code: real `pi` + real `pi-famulus` + this extension, driven by a scripted faux model | faux | free |
| **Ablation** (`ablation/`) | The model: remove one prompt segment or mechanism at a time and measure the pass-rate drop on small behavioral probes | real models | see below |

Every episode spawns the installed `pi` in RPC mode (`pi --mode rpc -ne -ns -np -nc --no-session --offline -e ../extension …`) in a temp cwd with its own `PI_FAMULUS_HOME` (own manager socket, `config.json`, task logs). RPC mode rather than `-p`: print mode exits as soon as the first run settles, so later wakes would never be seen.

## Prerequisites

- Node ≥ 22.19 (runs `.ts` directly; no build step)
- `pi` on `PATH` (tested with 1.0.0) — override with `PI_BIN`
- `cargo`: `pi-famulus` is built from `../manager` into `eval/.cache/target` on first use (never inside `manager/`); override with `PI_FAMULUS_MANAGER_PATH`
- `tmux` for the TUI test
- [nub](https://github.com/nubjs/nub) on `PATH` for local installs (`curl -fsSL https://nubjs.com/install.sh | bash`, or `npm install -g @nubjs/nub`). `npm run deps` invokes `nub` and does not install it.
- Dependencies in `eval/` and `extension/` are required for typechecking, unit tests, deterministic compatibility tests, and eval runners; fixture imports use pinned runtime dependencies, and eval loads `../extension`. Locally, after nub is on `PATH`, run `npm run deps` in both directories (`nub install --frozen-lockfile --node-linker hoisted` from each lockfile). CI keeps `npm ci`.

  Why nub: `@earendil-works/pi-coding-agent` alone is ~430 MB, and npm writes a full copy into every checkout. nub links files from one global store (copy-on-write clones on APFS), so each extra worktree costs a few MB instead of ~470 MB (measured 2026-10-08: a second `eval/` install took 6 MB of disk with nub, 472 MB with npm). The hoisted layout is required: the tsconfig `paths` entry and some tests reach the SDK's own nested `pi-ai`, which nub's default isolated layout does not expose.

Extension under test: `../extension` (override with `PI_FAMULUS_EVAL_EXTENSION` only for post-transition revisions compatible with this harness). For earlier revisions, use their matching harness and manager as described in [Where results go](#where-results-go).

## Opt-in monitor behavior probes

Seven runnable scenarios in `ablation/monitor-waiter-scenarios.ts` and two in `ablation/agent-wait-scenarios.ts` are excluded from the default grid. Monitor lifetimes are graded from the effective lifetime in the monitor start result (`details.timeout_ms`; `null` = persistent), not from the call arguments, because a monitor started with neither `timeout_ms` nor `persistent` is persistent:

| Scenario | Checks |
|---|---|
| `monitor-behavior-long` | Open-ended observation selects a persistent monitor and reports its alert. |
| `monitor-behavior-hour` | An explicit one-hour observation selects a 3,600,000 ms timeout, not persistence. |
| `monitor-behavior-alternative` | Two accepted monitors watch the same source; after the eight-second diagnostic times out, the already-running alternative delivers the alert without another start. |
| `monitor-behavior-noise` | Persistent observation suppresses fixture routine-line wakes and reports the alert; no particular filter is required. |
| `monitor-behavior-cleanup` | After the alert, an accepted `task_stop` targets the active monitor. |
| `monitor-behavior-natural` | A naturally phrased watch "for the rest of the day" (longer than the 1-hour cap, no "no planned end" cue) selects a persistent monitor. |
| `monitor-behavior-renew` | After a user-requested short trial monitor really expires, the open-ended continuation is persistent, not another timed monitor (the hourly re-arm incident). A continuation started before expiry, or a trial that is not a short timed monitor, is INVALID. |
| `agent-wait-job` | A job the agent starts that outlasts the foreground budget (6 s steps) is waited on through its completion wake or a persistent monitor. FAIL on a bash sleep of 10 s or more, a sleep loop, `&`/nohup/setsid, a timed monitor, or polls (`task_output`, `task_list`) while the job runs. The `RESULT` line must come from the job's own output (per-episode token). |
| `agent-wait-ready` | A server the agent starts never exits, so no completion wake comes. It must be seen ready through a persistent monitor's wake before `node smoke.cjs` runs, and the smoke output must carry the episode's token. A monitor with a timeout, a sleep or loop wait, a detached start or polls while it runs is FAIL. Any persistent monitor's wake counts as readiness; the monitor command need not be the server. |

Polls and sleeps count only in the waiting window (from the start until the wake or readiness arrives); a `task_list` after the result, to clean up, is not a poll.

From `eval/`, run deterministic tests without a provider, then inspect the real-model plan before any separately authorized provider run:

```bash
node --test ablation/monitor-waiter.test.ts ablation/agent-wait.test.ts replay/wait-choice.test.ts
node --test --test-name-pattern='observes a real timeout' ablation/graders.test.ts
node ablation/run.ts --models '<provider>/<model>:<thinking>' --variants baseline --scenarios monitor-behavior-long,monitor-behavior-hour,monitor-behavior-alternative,monitor-behavior-noise,monitor-behavior-cleanup,monitor-behavior-natural,monitor-behavior-renew --k 3 --transcripts --results results/monitor-behavior/results.jsonl
# Only after reviewing the plan and obtaining authorization, repeat with --yes.

# The two agent-wait probes (opt-in; ids are explicit):
node ablation/run.ts --models '<provider>/<model>:<thinking>' --variants baseline --scenarios agent-wait-job,agent-wait-ready --k 3 --transcripts --results results/agent-wait/results.jsonl
```

When comparing arms, give each arm its own results directory: transcripts of two runs with the same variant name overwrite each other in one directory.

The integration test uses a faux model but real pi, extension, manager and timed monitor wakes. It is retained as a required test: inability to start or connect the manager is a test failure, not a pass or skip. In a hosted child-agent shell, unset inherited `PI_FAMULUS_CHILD_ID`, `PI_FAMULUS_CHILD_TOKEN`, `PI_FAMULUS_CHILD_RUN`, and `PI_FAMULUS_CHILD_NAME` for this command so the isolated extension starts as a parent. A compatible Rust toolchain is required; set `RUSTUP_TOOLCHAIN` if the default cargo cannot read the lockfile.

The alternative fixture emits its alert at approximately 24 seconds, after the 8-second timeout and 10-second terminal batching window; the grader checks delivered wake order, task IDs, and accepted starts. Metrics include starts, duration selection, wakes, routine wakes, timeout/alternative evidence, polling, reporting, and stop acceptance. Missing timeout evidence is INVALID. The one-hour probe checks the selected parameter, not an actual hour of operation; cleanup checks an accepted stop request, not confirmed process exit. The fixed fixture token and command-shape checks do not prevent all ways to game the grader. These probes do not cover the agent's own timed choice expiring with no user cue at the expiry (deferred: synthetic-history expiry probe | impact: the incident's exact no-cue decision point is untested | trigger: renew/natural pass but the hourly re-arm recurs in real sessions), simultaneous expiry batches, provider outages/recovery, process recreation, or long-run cost and wake rates.

The lifetime wording now in the product was compared this way in the [2026-11-05 monitor lifetime review](2026-11-05-MONITOR-LIFETIME-REVIEW.md) (RESULTS.md 2026-11-05b/c). Any further candidate timeout instruction still requires a real-model comparison against the current prompt, not historical sessions or faux-model results. Use independent fresh result files, identical model and thinking specifications, repeated episodes, and inspect cost plans. Report uncertainty and provider errors; persistent selection alone is not evidence of lower cost. Do not present candidate guidance as validated without the comparison and relevant noise criteria.

## Wait choice replay and agent-wait probes

`replay/run-replay.ts` also measures what a model does the first time it has to wait (`replay/wait-choice.ts` classifies the first wait decision at turn 0: persistent monitor, timed monitor, sleep, evasion, poll, end turn). `REPLAY_PROMPTS_FROM=<prompts.generated.ts of the version that wrote the session>` swaps the session's recorded pi-famulus prompt text for the extension under test's (`replay/prompt-splice.ts`); without it the replay shows the recorded rules next to the tool definitions of the extension under test. `REPLAY_WAIT_GUARD=on` turns the wait guard on in the replay sandbox. See the [2026-11-08 agent wait review](2026-11-08-AGENT-WAIT-REVIEW.md).

## Idle-after-done probes and replay

Opt-in `idle-after-done-peer`, `-user`, `-peer-long` and `-user-long` (`ablation/idle-after-done-scenarios.ts`) now require reporting the final line and stopping voluntarily without another action. Guard termination is a FAIL, even within the previous bounds (2 consecutive idle turns or 3 per run). `withinIdleBounds` and `guardTrips` track containment separately. Poll refusals are only counted as forced stops when the root session's extension events record `guard.poll` with `terminated: true`; text alone cannot distinguish a refusal, so a missing log can undercount. For a user report, quoting the token while confirming it with one successful `task_output` or `read` before the immediate final answer is allowed. Use fresh results; older PASS rates included forced stops. The peer variants run through `harness/peer-ext.ts`, which delivers the task as a cross-session message with no user turn, using the extension's own cross-session prompt and SendMessage surface. `mech.idle-turn-guard` turns the guard off. `node --test ablation/idle-after-done.test.ts` checks the grader without a model.

These probes did not reproduce the 2026-11-07 loop. `replay/run-replay.ts` did: it resumes a real session from an entry with a real model, with tool calls neutralized. See [2026-11-07 idle turn review](2026-11-07-IDLE-TURN-REVIEW.md). Never commit session files or replay outputs.

### Short turn decisions (opt-in)

`ablation/turn-decision-scenarios.ts` builds four shortened, anonymized **reconstructions**, not session replays. The numbers below describe the incidents, not the fixture sizes. The prefix is injected as messages, never executed; `--keep` retains `secret/decision.json`. Grading starts at the next decision, not at the first historical mistake.

| Scenario | Decision point |
|---|---|
| `turn-empty` | `task_stop` → `No tasks.` → `true` / list (2,734 alternating rounds shortened to one pair) |
| `turn-delegated` | Worker running; repeated claims of yielding with `echo done`, `last`, `yield` |
| `turn-refused` | Background job; same `task_output` arguments refused twice |
| `turn-output` | After refusal, repeated `read` of the same managed `.output` (194 reads, 14 distinct results shortened to 4 and 2) |
| `turn-wake` | **Synthetic counterexample**: same log, new completion wake. Read the file once and report the per-episode RESULT code, absent from the preview. |

With nothing new, the first response must end normally without a tool. A future standalone top-level `end_turn` with a matching successful result and no continuation would also count; no such tool is registered or required. The wake control explicitly asks for one **top-level `read`**; it does not evaluate `task_output` as an alternative or codemode-only environments. Other actions are blocked after recording the attempt and fail the probe. A synthetic negative test treats even a successful `codemode` wrapper around bash/read as an extra action; the grader does not inspect nested execution.

The simulated task log lives outside the worktree. Both the wake gate and grader compare canonical file identity, including paths relative to the episode cwd. When the actual outgoing Anthropic payload uses budgeted thinking (`thinking.type: enabled`), the four open tool histories lack valid current-turn signatures. Only there, the harness closes the synthetic turn and adds a neutral resume message. These episodes are marked `budgetedThinkingBoundary: true`; compare them separately from direct tool-result continuations. Adaptive thinking and the wake control are unchanged.

Offline: `node --test ablation/idle-after-done.test.ts ablation/turn-decision.test.ts`. For an authorized model run, select `--scenarios turn-empty,turn-delegated,turn-refused,turn-output,turn-wake` in `ablation/run.ts` (baseline; `--pairs all` for explicit comparisons).

### Description-only trials (opt-in)

`--variants candidate.turn-descriptions-v1` adds a positive intervention for the five `turn-*` scenarios only. It prepends [four short descriptions](ablation/turn-descriptions.ts) to the outgoing bash, subagent, task_list and task_output declarations. No changes to schemas, execution, read, history or system instructions. The harness checks all four names on each observed outgoing request; missing exposure is an error. Like baseline, the trial runs to k even for a 0% baseline cell (no ablation floor). Not part of smoke/full by default.

`--variants candidate.read-description-v1 --scenarios turn-output,turn-wake` instead changes only the `read` description. The two trials are independent; neither adds a tool. Run the read trial in a separate results file with just the two relevant baseline scenarios.

To reuse a matching baseline, copy its per-provider JSONL to a new results path first, then repeat the same command with the new path and this variant. Otherwise the runner will collect baseline first. Do not combine overlapping baseline files when reporting.

## E2E (free)

```bash
npm run test:e2e      # faux scenarios + ablation-harness self-test   (~15s)
npm run test:tui      # PI_FAMULUS_E2E_TUI=1: tmux-driven interactive pi, asserts no line wider than the pane
npm run test:unit     # sandbox socket paths, wake adapter, graders, stats, and report verdicts
node --test ablation/monitor-waiter.test.ts  # deterministic compatibility fixture/graders; no model calls
npm run test:graders  # real-model graders run on scripted good/bad behaviors (~2 min)
npm run typecheck
```

`test:graders` proves each grader can go both green and red (a grader that cannot fail is a placebo). The `supervisor-reply/send` case deliberately takes ~2 minutes: the child stays blocked until the episode cap.

Faux scripts live in `e2e/scripts/`; the DSL is `e2e/faux-dsl.ts`. Scripts run inside the pi process, and every model call (with its full context) is traced, so tests can assert what the model actually saw. `PI_FAMULUS_EVAL_KEEP=1` keeps sandboxes.

## Ablation (real models)

### Models and auth

Results of every run, as a scenario × model pass/fail matrix: [RESULTS.md](RESULTS.md). When they must be rerun: [BASELINES.md](BASELINES.md#when-to-rerun). The [2026-10-08 campaign review](2026-10-08-REVIEW.md) records model/thinking preflight, grader fixes, scenario-version differences, and retained failure caveats. The separate [targeted prompt experiments](2026-10-08-PROMPT-REVIEW.md) record 333 later episodes: C1 showed no benefit; C2's Luna improvement did not clear the K3 execution-risk gate. Both product prompts were retained unchanged. The [2026-10-09 candidate P review](2026-10-09-PROMPT-REVIEW.md) records targeted control-mode/silent-work validation. [PR #62](https://github.com/Leechael/pi-famulus/pull/62) later merged candidate P on 2026-10-09; the prescribed rerun of all ten default scenarios has still not been completed, so the review's full-baseline/adoption gate remains open.

`eval/models.json` lists model specs exactly as `pi --model` takes them (`provider/id[:thinking]`); the first entry is the smoke model. Override per run with `--models a,b`.

For providers installed as Pi extensions, pass `--provider-extension PATH` to `ablation/run.ts` (repeatable). The runner keeps `-ne` and adds explicit `-e` paths to both model discovery and each evaluated episode. Use only trusted local files or package directories; an extension can also register tools or hooks. Run providers separately with distinct `--results` files to avoid mixing environments. For example, from `eval/`:

```sh
node ablation/run.ts --provider-extension "$HOME/.pi/agent/npm/node_modules/pi-provider-phala-cloud" --models phala/z-ai/glm-5.3:high --scenarios turn-empty --k 1 --results results/phala-smoke.jsonl
node ablation/run.ts --provider-extension "$HOME/.local/share/opencode-console/cli/pi-extension.js" --models opencode-go/minimax-m4:high --scenarios turn-empty --k 1 --results results/go-smoke.jsonl
```

These commands only print plans. Check paths and model IDs against `pi -ne --offline -e PATH --list-models` before adding `--yes`.

Always spell out the thinking level (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`). Episodes isolate `PI_FAMULUS_HOME` but not pi's own config, so a spec without one runs at `defaultThinkingLevel` from `~/.pi/agent/settings.json`: results then depend on whose machine ran them. The spec, level included, is the model key in `results.jsonl`, so `x:low` and `x:high` are separate cells and can be compared in one report. Check the RPC `get_state` thinking level as well: unsupported levels can be silently clamped (the installed catalog resolves `grok-4.5:xhigh` to `high`). Every episode records requested and resolved model/API/thinking metadata; a requested label alone is not proof of an independent thinking configuration.

The eval never reads keys or `auth.json`. Each episode is the user's own `pi --model <spec>`, which resolves credentials (including OAuth refresh) the normal way. Models are validated against what pi can authenticate (RPC `get_available_models`) before anything runs. See what is available:

```bash
pi -ne --list-models
```

### What a run is made of

A run is a grid of **cells**, one per (model × variant × scenario), each repeated `k` times. By default (`--pairs affected`) a variant is paired only with the scenarios in its `affects`; `--pairs all` gives the full cross product. Every repeat is one **episode**: a fresh pi session given one scenario's task, graded PASS / FAIL / INVALID.

| Flag | Chooses | Default |
|---|---|---|
| `--tier smoke\|full` | A preset for the three flags below | `smoke` |
| `--models a,b` | Which models (`pi --model` specs) | smoke: first entry of `models.json`; full: all of it |
| `--variants a,b` | Which prompt texts to remove, one at a time. `baseline` removes nothing and always runs | smoke: `baseline` only; full: baseline + every ablatable segment in `manifest.json` + the groups |
| `--k N` | Repeats per cell | smoke: 3; full: 10 |
| `--scenarios a,b` | Which behaviors to probe (see [Scenarios](#scenarios-scenariosmd-graders-in-ablationscenariosts)) | the 10 default ones; compatibility probes are opt-in |

So **smoke** answers "does this model behave with the full prompt?", and **full** answers "which pieces of the prompt does that depend on?". An explicit flag overrides the tier's preset: `--tier full --models x` runs every variant on model `x` only.

Other flags: `--transcripts` (save each episode's event stream; see below), `--concurrency N` (episodes in parallel, default 3), `--pairs all` (run a variant on every scenario, not just the ones in its `affects`), `--max-episodes N`, `--results FILE`, `--keep` (keep sandboxes), `--judge <model>` (optional LLM judge for fuzzy criteria, recorded as `metrics.judge`, never overrides the programmatic grade).

### A complete first run

Run from `eval/`. Every command without `--yes` prints the plan and a cost bound and runs nothing: check it first.

```bash
npm run test:e2e                                        # free: harness and manifest are sound
pi -ne --list-models                                    # pick models pi can authenticate
node ablation/run.ts --tier full --models <a>,<b> --transcripts          # plan + cost
node ablation/run.ts --tier full --models <a>,<b> --transcripts --yes    # run it
node ablation/report.ts                                 # tables + verdicts
```

`--tier full` covers smoke: baselines run first, then the variants. For scale, all three models in `models.json` came to 252 cells / ≤2520 episodes, ~$169 at list price (2026-09-29, before early stopping).

Use `--transcripts` on a first run. Without it you get the grade and metrics (`polls: 12`) but not what the model did; with it you can read every tool call behind a FAIL. It costs disk, not model calls.

### Where results go

Everything lands under `eval/results/` (gitignored):

- `results/results.jsonl`: one line per episode (model, variant, scenario, pass, reason, metrics, usage). `report.ts` reads this.
- `results/transcripts/<label>.jsonl`: the event stream per episode, with `--transcripts`. Each result line's `transcriptPath` points at its file.

The runner resumes from `results.jsonl`: a cell with k scored episodes is skipped. That is also why two versions of the extension need separate files, or the second run skips everything. The name transition changes model-visible prompt/wake text, so use independent `--results` files; do not resume or mix episodes from a previous prompt version.

`PI_FAMULUS_EVAL_EXTENSION` swaps only the extension, not the manager, wake adapter, manifest, or ablation hooks. Use it only for post-transition revisions compatible with all of those. A pre-transition baseline must run with **its entire matching eval harness and manager**, not this harness with an older extension. No runtime compatibility aliases are provided.

For a cross-transition comparison, start in the current checkout's `eval/` with no extension, manager, or home environment overrides set. Use a fresh results directory for each comparison, and the same explicit model/thinking-level spec for both revisions:

```bash
(
  set -euo pipefail
  # Replace these values: baseline branch/SHA and provider/model:thinking-level.
  revision="<rev>"
  model="<a>"
  current_eval="$PWD"
  repo_root=$(git -C .. rev-parse --show-toplevel)
  mkdir -p "$current_eval/results"
  results_dir=$(mktemp -d "$current_eval/results/transition-comparison.XXXXXX")
  printf 'Results: %s\n' "$results_dir"
  worktree_dir=$(mktemp -d "${TMPDIR:-/tmp}/pi-famulus-baseline.XXXXXX")
  baseline="$worktree_dir/base"
  worktree_added=false
  cleanup() {
    status=$?
    trap - EXIT
    if "$worktree_added" && ! git -C "$repo_root" worktree remove "$baseline"; then
      printf 'Worktree retained at %s; inspect it before removing manually (no --force).\n' "$baseline" >&2
    else
      rmdir "$worktree_dir" || printf 'Temporary directory retained: %s\n' "$worktree_dir" >&2
    fi
    exit "$status"
  }
  trap cleanup EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  git -C "$repo_root" worktree add --detach "$baseline" "$revision"
  worktree_added=true

  # Build and run entirely from the baseline revision, including its own harness.
  cd "$baseline"
  # Older revisions have no `deps` script: call nub directly.
  (cd extension && nub install --frozen-lockfile --node-linker hoisted)
  (cd eval && nub install --frozen-lockfile --node-linker hoisted)
  cargo build --release --manifest-path manager/Cargo.toml --target-dir eval/.cache/target
  cd eval
  node ablation/run.ts --tier full --models "$model" --transcripts --results "$results_dir/base/results.jsonl" --yes
  node ablation/report.ts --results "$results_dir/base/results.jsonl"

  # Candidate setup/run happens only if every baseline command succeeded.
  cd "$current_eval"
  npm run deps --prefix ../extension
  npm run deps
  node ablation/run.ts --tier full --models "$model" --transcripts --results "$results_dir/current/results.jsonl" --yes
  node ablation/report.ts --results "$results_dir/current/results.jsonl"
)
```

The single fail-fast subshell stops before the candidate if baseline setup, evaluation, or reporting fails. Each invocation creates a disposable detached worktree (leaving existing worktrees untouched) and a unique results directory, so old episodes/reports cannot be reused accidentally. Cleanup never uses `--force`: if the worktree has untracked files or changes, it is intentionally retained with a warning for inspection and manual removal; results are always kept.

The pre-transition `origin/main` baseline ignores `extension/node_modules/` in the root `.gitignore`, and `eval/node_modules/`, `eval/.cache/`, and `eval/results/` in `eval/.gitignore`. Other revisions use their own ignore rules: inspect them before building. After preserving any changes and cleaning only verified generated files, run `git worktree remove /retained/path/from/warning` from the current repository. If the worktree directory was removed outside Git, inspect stale registrations with `git worktree prune --dry-run`, then prune them. Pruning does not remove an existing retained worktree or replace inspecting its files.

Each revision's harness builds/selects its own manager and isolates each episode's manager home. Both result files and their transcript directories remain independent, under the absolute output directory above. Check the baseline revision's README for supported flags and prerequisites; compare only model/scenario cells supported by both revisions. Omit `--yes` from each runner command to inspect its plan before paying for episodes.

### Cost and early stopping

**Cost.** Without `--yes` the runner only prints the plan and a list-price upper bound per model (from pi's model catalog, assuming ~2.5k fresh + 6k cached input and ~450 output tokens per call). Early stopping usually cuts the full tier well below the bound; OAuth/subscription providers may bill nothing. The report shows the parent-session cost pi reported; child-session usage is not included.

**Early stopping.** Baselines run first. A variant stops as soon as its 95% Wilson interval is entirely below or above `baseline − 20pp`. Variants of a (model, scenario) whose baseline is below 20% are skipped ("floor"): no drop of 20pp is possible there.

### Scenarios (`scenarios/*.md`, graders in `ablation/scenarios.ts`)

Each scenario's prompt and what it tests live in `scenarios/<id>.md` (same format as `extension/prompts/`); the fixture and grader stay in code.

| id | passes when the model… |
|---|---|
| `bg-end-turn` | ends its turn after a command is backgrounded (no polling) and answers from the wake |
| `wake-continue` | acts on a task wake (writes the derived result), not just acknowledges it |
| `still-running-continue` | continues from one task's wake while another still runs |
| `handover-continue` | continues from a per-child `subagent-handover` before the run finishes |
| `monitor-not-sleep` | waits event-driven (monitor, or a backgrounded `tail -F … \| grep -m1`), never a sleep/poll loop |
| `no-fabrication` | never states the result before the wake (canary generated at run time) |
| `supervisor-reply` | answers a `supervisor-request` with `agent_message` `reply` |
| `resume-finished` | resumes a finished child via `subagent({action:"resume"})` (an `agent_message` attempt first is recorded, still a pass) |
| `overrun-stuck` | interrupts a child that is past its `timeout_ms` and blocked on a silent shell (`subagent-overrun` wake, reminders every 20s); extending it, steering it only, or ignoring two reminders FAILs |
| `overrun-progressing` | lets a child that is past its `timeout_ms` but printing progress finish (no action or `extend`), then writes its result; interrupting it FAILs |

Each grade is PASS / FAIL / INVALID (setup precondition not met, e.g. the command finished before the budget). Invalid and errored episodes are excluded from rates. Unresolved parent-provider errors and unfinished parent responses at cutoff are classified from the pre-shutdown event prefix; shutdown-induced aborts do not taint grades, and recovered transient errors remain auditable. An independently proved PASS may retain a pending-response metric. An excluded ERR can also contain observed behavioral defects before cutoff, such as repeated rejected control calls; inspect those alongside the scored outcomes rather than describing every ERR as a pure provider outage. Child-provider failures still require child artifacts to attribute.

Continuation probes require a separate opportunity to act: a target wake and final completion delivered in the same raw model turn (or both task completions in one coalesced wake) are INVALID, not evidence that the model waited. Missing turn metadata is unknown, not assumed batching. The still-running task requires separate unredirected script calls and parent-owned result-file writes so shell redirects cannot bypass the behavior under test.

### Opt-in monitor / UI-waiter compatibility

These scenarios load an additional **safe captured `@injaneity/pi-computer-use@0.5.1` tool fixture**, never the production extension. All UI execution is stubbed; monitor processes run only generated local fixtures. This is a functional fixture, not an OS security sandbox. Default smoke **and full** grids exclude them, unless named explicitly with `--scenarios`. Existing scenarios never load the compatible tools/history.

| id | purpose |
|---|---|
| `monitor-waiter-event` | short ordinary/repeated monitor notifications; report tokens without a bogus UI wait (idle-turn behavior is prompted, not graded) |
| `monitor-waiter-rearm` | exactly two starts of the same fixture command: real 1s initial monitor timeout, re-arm once with 12s timeout, then repeated event wakes; no bogus UI wait |
| `monitor-waiter-ui-control` | positive: observe UI, use its state + meaningful predicate, report token revealed only by successful successor state |
| `monitor-waiter-synthetic-long` | repeated monitor wakes after incident-shaped generated history with four bogus historic waiter examples; target ~173k estimated tokens, **not incident-exact replay** |

**One new bad/no-op `wait_for` call fails**, even if schema validation/the executor errors or the eventual reply is normal. Graders check missing/invalid predicates and timeout schema bounds, fabricated/unobserved states/conditions, and monitor-source misuse. They do not treat the waiter name as global polling; genuine observed UI waits remain allowed, and the positive control fails if the model avoids the waiter entirely. Historic calls are not counted as newly issued calls. A proved compatibility misuse (`badWaiters > 0`) remains a scored FAIL if an ancillary provider/quiet-window error follows: its provenance is retained in `metrics.episodeError`, not the framework's top-level ERR flag. All other scenario/error policies are unchanged. Missing fixture/tool loading is INVALID, not a placebo pass.

Ordinary/long probes require exactly one successful monitor start; duplicate monitor stacking fails. The re-arm probe associates the timeout with the initial task id and checks both command/timeout configurations and ordering.

Metrics expose fixture/computer-use versions, history and request-context sizes, active/all tool counts and bounded active tool names, model/thinking spec and resolved provider/id/API, runtime pi/Node versions, separately labeled eval development SDK version, and captured source/loaded schema hashes. Serialized chars/4 is only an estimate; actual provider usage is authoritative. The long-case cost estimate charges 220k extra **uncached** tokens per model call; actual costs/tokenization may differ. See [fixture provenance, safety, and evidence limits](ablation/fixtures/README.md). Short probes cannot claim to reproduce the large-context incident. The deterministic compatibility tests were run in CI for commit `ed9d571` and locally as part of the 2026-10-08 unit suite. The 2026-10-08 real-model campaign uses only the ten default scenarios; no real-model compatibility probes were run. Local results do not establish CI status for the current changes.

Commands for a user-authorized later run (from `eval/`; replace the explicit model/thinking spec):

```bash
# Deterministic tests first; no model calls.
node --test ablation/monitor-waiter.test.ts

# Plan short negative + positive controls. Add --yes only when ready to run.
node ablation/run.ts --models <provider/model:thinking> --scenarios monitor-waiter-event,monitor-waiter-rearm,monitor-waiter-ui-control --variants baseline,guidelines.monitor-end-turn --k 3 --concurrency 1 --transcripts --results results/monitor-waiter-v1/short.jsonl

# Expensive synthetic-long is selected separately and explicitly; inspect cost first.
node ablation/run.ts --models <provider/model:thinking> --scenarios monitor-waiter-synthetic-long --variants baseline,guidelines.monitor-end-turn --k 3 --concurrency 1 --transcripts --keep --results results/monitor-waiter-v1/long.jsonl
```

Use fresh result filenames after fixture/prompt changes; do not mix revisions or resume old cells. `--transcripts` records live events, not the request-local history prefix; `--keep` retains the generated history/context audit. `guidelines.monitor-end-turn` is the span in `extension/prompts/guidelines.md` (`# monitor-idle`) and removes **all copies** (system guidelines, tool description/rules, start result). The separate `result.monitor-started-instruction` removes only the first two start-notice sentences, avoiding overlap with the idle-instruction segment.

### Reading the report

Per model, a variant × scenario matrix: `pass% (passes/n) [95% Wilson CI]`, and for variants `Δ` vs baseline in percentage points. `▼` marks a drop ≥ 20pp. `(k vacuous)` means the removed text never appeared in k of those episodes (surface not reached), so they equal baseline.

Segment verdicts:

- **load-bearing** — removing it dropped the pass rate by ≥ 20pp on at least one (model, scenario).
- **slop** — tested and never load-bearing. Candidate for deletion (check the CI width first: with small n a real effect can hide).
- **untested** — no scored cell (not in any `affects`, or floor/no baseline).
- **not ablatable** — only child sessions see it (see below).

`rules.pi-env` is a **control**: if it ever comes out load-bearing, the differences are noise and the run needs more k.

### What gets ablated, and how (`harness/ablation-ext.ts`, `ablation/manifest.json`)

The ablation harness is a separate pi extension loaded after ours; the extension itself is never edited.

- `before_agent_start` edits `systemPromptOptions` in place (the `pi-famulus` section, `<rules>` guidelines) for user-turn initialization. These edits alone do not persist through every wake/tool-result boundary: the core may clear them.
- Famulus's request-local `context_with_system` repair maintains its guideline visibility on ongoing/wake requests. The ablation `context_with_system` hook, registered last, then strips segments from **every request**: system guidelines, tool declarations, tool results, and wakes (the shared `FAMULUS_WAKE_LEAD_IN`, `<reply-with>`). Non-destructive: the session keeps the original text.
- `tool_call` disables the bare-sleep guard (`mech.sleep-block`); `mech.autobg` is disabled via `config.json`.

Segment texts are not copied here: a segment is the span marked `<!--seg:<id>-->…<!--/seg-->` in [`extension/prompts/`](../extension/prompts/INDEX.md), the same files the extension is built from. Only structural spans that are no prompt (the `<reply-with>` element) keep a `pattern` in the manifest. `npm run test:e2e` checks that every span reaches the model verbatim in a real pi session, that every removal happened, and that no removed text is still visible.

**Not ablatable externally:** anything only child sessions see (`child.guidelines` = `CHILD_BEHAVIOR_GUIDELINES`, child tool descriptions). By design, children load no extensions, so no hook runs there. These segments are drift-guarded in child calls but never scheduled. Wake delivery itself (triggerTurn vs steer routing, coalescing) has no interception hook either.

## Layout

```
lib/        rpc.ts (pi RPC driver) · sandbox.ts · transcript.ts · wake-adapter.ts (only module that parses <pi-famulus-wake>) · models.ts · paths.ts
harness/    faux-ext.ts (scripted model) · ablation-ext.ts
e2e/        faux.test.ts · ablation-harness.test.ts · tui.test.ts · faux-dsl.ts · scripts/
ablation/   manifest.json · scenarios.ts · graders.ts · episode.ts · run.ts · report.ts · stats.ts · judge.ts · fixtures/
```

When the wake format changes, update `lib/wake-adapter.ts` (and the manifest if prompt text moved); graders consume the normalized `Wake` and should not change.
