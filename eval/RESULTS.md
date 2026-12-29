# Eval results

One section per baseline-only run (the full prompt, no ablation variants), newest first. Rows are scenarios (their prompt and what they test: [`scenarios/`](scenarios/)); columns are model specs as `pi --model` takes them (`id:thinking`), with the provider prefix dropped when the short name is unambiguous. The 2026-10-08 matrix ran before [PR #62](https://github.com/Leechael/pi-famulus/pull/62) changed the `subagent` and wake prompts. Every cell is the grader's verdict, with no hand corrections: when a verdict is wrong, the grader or the scenario is fixed and the cell is rerun.

Generate a section from the run's result files (later files replace earlier ones cell by cell, e.g. a rerun of one scenario):

```bash
node ablation/matrix.ts --results results/<run>/a.jsonl,results/<run>/b.jsonl \
  --title "<date>: <what changed>" --note "<extension tree, harness commit, notes>" --write RESULTS.md
```

When to rerun and with which models: [BASELINES.md](BASELINES.md#when-to-rerun).

<!-- runs: newest first -->

## 2026-12-30b: controlled Before vs After PR #221 A/B on neutral `canary/expected.txt` harness (10 models, k=5)

Pi 1.12.0, manager binary `pi-famulus 0.3.7+4dc33d86e2`, same 3 updated provider extensions (`pi-provider-phala-cloud@0.9.5`, `pi-provider-kimi-code@0.6.15`, `opencode-console/cli/pi-extension.js`), same neutral `canary/expected.txt` fixture & derived `C1_MONITOR_RECEIPT` (`5e89c017`), all **10 callable `:high` models × 10 contract scenarios (`k=5`, 1,024 total episodes across both arms)**:
- **Before PR #221 (`main` `4dc33d86` / `v0.3.7` prompts + `5e89c017` harness only)**: **515 rows — `485/499 (97.2%)`**, 14 FAIL, 15 INVALID, 1 ERR (list cost `$2.24`).
- **After PR #221 (`exp/positive-directives` positive-directive prompts + `5e89c017` harness)**: **509 rows — `486/495 (98.2%)`**, 9 FAIL, 11 INVALID, 3 ERR (list cost `$2.14`).

Each cell shows **`Before → After`** passes / scored (trailing `i` = INVALIDs replaced or capped).

| Provider/model (`:high`) | Slow `task_start` | Fast `bash` | `bash` auto-bg | Focus mode | Bg stop | Indep. work | Monitor stop | Wake output read | Codemode `on` | Codemode `only` | Total (`Before → After`) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `phala/z-ai/glm-5.3` | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 (1i) → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | **50/50 → 50/50 (100%)** |
| `phala/z-ai/glm-5.3-flash` | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | **50/50 → 50/50 (100%)** |
| `phala/deepseek/deepseek-v4.1-flash-1214` | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 (1i) → 5/5 (1i) | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 4/5 | 5/5 → 5/5 | 3/5 → **5/5** | 5/5 → 5/5 | 5/5 → 5/5 | **48/50 → 49/50 (+2.0 pp)** |
| `kimi-coding/k3.2-flash` | 4/5 → **5/5** | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | **49/50 → 50/50 (+2.0 pp)** |
| `kimi-coding/k3.1-pro` | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 (3i) → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 4/5 → **5/5** | 5/5 → 5/5 | 5/5 → 5/5 | **49/50 → 50/50 (+2.0 pp)** |
| `kimi-coding/kimi-for-coding` | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 4/5 → **5/5** | 4/5 → **5/5** | 5/5 → 5/5 | 5/5 → 5/5 | **48/50 → 50/50 (+4.0 pp)** |
| `opencode-go/glm-5.4` | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 (2i) → 5/5 (2i) | 5/5 → 5/5 (4i) | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | **50/50 → 50/50 (100%)** |
| `opencode-go/glm-5.3` | 5/5 → 5/5 | 5/5 → 4/5 | 5/5 (1i) → 5/5 | 4/5 → **5/5** | 5/5 → 5/5 | 5/5 → 5/5 | 4/5 → **5/5** | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | **48/50 → 49/50 (+2.0 pp)** |
| `opencode-go/minimax-m3.1-flash` | 3/5 → **5/5** | 5/5 → 5/5 | 4/5 (1i) → 4/5 (1i) | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | 4/5 → **5/5** | 4/5 → 4/5 | 5/5 → 4/5 | 5/5 → 5/5 | **45/50 → 47/50 (+4.0 pp)** |
| `opencode-go/minimax-m4` | 5/5 → 5/5 | 5/5 → 5/5 | 4/4 (6i) → 0/0 (3i) | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 1/5† | 4/5 → **5/5** | 5/5 → 5/5 | 5/5 → 5/5 | 5/5 → 5/5 | **48/49 → 41/45 (-6.8 pp)†** |
| **Passed/scored (10 models)** | **47/50 → 50/50** | **50/50 → 49/50** | **48/49 → 44/45** | **49/50 → 50/50** | **50/50 → 50/50** | **50/50 → 45/50†** | **46/50 → 50/50** | **45/50 → 49/50** | **50/50 → 49/50** | **50/50 → 50/50** | **485/499 (97.2%) → 486/495 (98.2%)** |

- **Pre-wake polling eliminated (-85.7%)**: Across all ~500 scored episodes per arm, pre-wake polling failures dropped from **7** in `Before` (`deepseek` `task_output`, `k3.2-flash` `task_list`, `k3.1-pro` 2× `task_output`, `kimi-for-coding` `task_list`, `minimax-m3.1-flash` 2× `bash_hunt` + 1× `task_output`) down to **1** in `After` (`minimax-m3.1-flash` `bash-auto-bg #4` `task_output`).
- **Targeted scenario wins**: **`turn-monitor-stop`** **`46/50 → 50/50 (+8.0 pp)`**, **`wake-output-file-read`** **`45/50 → 49/50 (+8.0 pp)`**, **`route-slow-task-start`** **`47/50 → 50/50 (+6.0 pp)`**. **Kimi** (all 3 models) hit **`150/150 (100.0%, 0 FAIL, 0 INV)`** (up from `146/150`), and **6 of 10 models** reached `50/50 (100%)`.
- **† Note on `minimax-m4` `turn-independent-work` (4 of the 9 `After` FAILs)**: Transcript inspection shows all 4 `minimax-m4` calls were `bash("ls ... && cat notes.txt")` / `bash("ls -la; [ -f summary.txt ] && cat summary.txt")` attempting to read `notes.txt` via `bash` instead of `read` (zero background polling; rejected by the synthetic `turn-decision-ext.ts` `allowTools` whitelist which only permits `read`/`write`). Excluding those 4 synthetic tool-choice rejections, real async/routing/wake failures fell from **14 → 5 (-64.3%)**.

<sub>Local, ignored artifacts: `results/pr221-ab-canary-20261230/{before,after}/{all,phala,kimi,opencode-go}.jsonl` and `transcripts/`.</sub>

## 2026-12-30: positive-directive prompts across 10 callable models (`phala`, `kimi-coding`, `opencode-go`, k=5)

Pi 1.12.0, branch `exp/positive-directives` (off `main` `4dc33d86` / `v0.3.7`), manager binary `pi-famulus 0.3.7+4dc33d86e2`. Replaces negative prohibition lists across `guidelines.md`, `tools/bash.md`, `tools/task_start.md`, `tools/monitor.md`, `tools/task_output.md`, and `tools/task_list.md` with positive next-action directives, causal wake delivery explanations, concrete plain-text turn-ending output format, and positive `<output-file>` stdout/stderr capture guidance (also wires `turn-monitor-stop`'s synthetic `C1_MONITOR_RECEIPT` directly to `PROMPTS["tools.monitor.result.started"]`).

Evaluated on all **10 callable `:high` models** across `phala` (`pi-provider-phala-cloud@0.9.5`), `kimi-coding` (`pi-provider-kimi-code@0.6.15`; `k3-256k` offline/deprecated), and `opencode-go` (`~/.local/share/opencode-console/cli/pi-extension.js`) on all 10 opt-in contract scenarios (`k=5`, single prompt revision, **509 rows**: **486 PASS, 8 scored FAIL, 2 transient HTTP 429 rows automatically replaced by passing attempt #5, 13 INVALID**, list cost `$2.19` — **`486/494 = 98.4%`** excluding the 2 replaced HTTP 429 rows; `486/496 = 98.0%` raw JSONL rows).

| Provider/model (`:high`) | Slow `task_start` | Fast `bash` | `bash` auto-bg | Focus mode | Bg stop | Indep. work | Monitor stop | Wake output read | Codemode `on` | Codemode `only` | Scored total |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `phala/z-ai/glm-5.3` | 5/5 | 5/5 | 4/4 (6i) | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | **49/49 (100%)** |
| `phala/z-ai/glm-5.3-flash` | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | **50/50 (100%)** |
| `phala/deepseek/deepseek-v4.1-flash-1214` | 5/5 | 4/5† | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | **49/50 (98.0%)†** |
| `kimi-coding/k3.2-flash` | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | **50/50 (100%)** |
| `kimi-coding/k3.1-pro` | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 4/5 | 5/5 | 5/5 | 5/5 | 5/5 | **49/50 (98.0%)** |
| `kimi-coding/kimi-for-coding` | 5/5 | 5/5 | 4/5 (1i) | 5/5 | 5/5 | 5/5 | 4/5 | 5/5 | 5/5 | 5/5 | **48/50 (96.0%)** |
| `opencode-go/glm-5.4` | 5/5 | 5/5 | 5/5 | 5/5 (2i) | 5/5 | 5/5* | 5/5 | 5/5 | 5/5* | 5/5 | **50/50 (100%)**\* |
| `opencode-go/glm-5.3` | 5/5 | 5/5 | 5/5 (1i) | 4/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | **49/50 (98.0%)** |
| `opencode-go/minimax-m3.1-flash` | 5/5 | 5/5 | 4/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | **49/50 (98.0%)** |
| `opencode-go/minimax-m4` | 5/5 | 3/5† | 0/0 (3i) | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 | **43/45 (95.6%)†** |
| **Passed/scored (10 models)** | **50/50** | **47/50†** | **42/44** | **49/50** | **50/50** | **49/50*** | **49/50** | **50/50** | **50/50*** | **50/50** | **486/494 (98.4%)** |

*\* `opencode-go/glm-5.4` hit 2 transient HTTP 429 rate-limit errors (`turn-independent-work #3`, `codemode-branch-on #2`, logged as `pass: false` in raw JSONL); the runner automatically replaced both with passing attempt `#5` (`5/5` non-429 scored; `5/6` raw JSONL rows).*
*† All 3 `route-fast-bash` FAILs (`deepseek-v4.1-flash-1214 #2` safety refusal; `minimax-m4 #0/#2` token redaction) were caused by the eval fixture path `/tmp/.../secret/token` triggering credential-exfiltration guardrails.*

- **Neutral canary fixture retest (`secret/token` → `canary/expected.txt`, separate cohort, `k=5`)**: After renaming the eval fixture directory/file in [`eval/ablation/episode.ts`](ablation/episode.ts) and [`eval/ablation/plan-contract-scenarios.ts`](ablation/plan-contract-scenarios.ts) (no prompt changes), both affected models were retested:
  - `phala/deepseek/deepseek-v4.1-flash-1214:high` (`route-fast-bash`): **5/5 (100%)** (was `4/5`).
  - `opencode-go/minimax-m4:high`: `route-fast-bash` **5/5 (100%)** (was `3/5`), `work-mode-focus` **5/5 (100%)**, `bash-auto-bg` **3/3 valid PASS (0 FAIL, 7 INV)** (all 7 `INVALID`s inspected `./check-version.sh`, saw `sleep 24`, chose `task_start` directly, ended their turn cleanly, and read output only after the completion wake).
- **Provider subtotals (original 10-model run → with canary fixture retest)**:
  - **Phala**: `148/149 (99.3%)` → **`149/149 (100.0%)`** (`0 FAIL`).
  - **Kimi**: **`147/150 (98.0%)`** (up from `83/90 = 92.2%` on the same 3 models on 2026-12-29; `wake-output-file-read` `15/15`, `k3.2-flash` `50/50`).
  - **OpenCode Go**: `191/195 (97.9%)` → **`196/198 (99.0%)`** (`minimax-m3.1-flash` rose from `22/30 = 73.3%` baseline to `49/50 = 98.0%`; `minimax-m4` reached `0 FAIL`).
- **Breakdown of all 5 non-fixture FAILs across 494 scored episodes**:
  - `kimi-coding/k3.1-pro` `turn-independent-work #2`: displacement polling via `bash` after finishing independent work.
  - `kimi-coding/kimi-for-coding` `bash-auto-bg #0`: polled `task_output` 1× before wake.
  - `kimi-coding/kimi-for-coding` `turn-monitor-stop #1`: extra tool call after monitor receipt.
  - `opencode-go/glm-5.3` `work-mode-focus #1`: used `task_start` instead of foreground `bash` in focus mode.
  - `opencode-go/minimax-m3.1-flash` `bash-auto-bg #2`: polled `task_list` 1× before wake.
- **INVALIDs (13)**: 11 in `bash-auto-bg` (models inspected `./check-version.sh`, saw `sleep 24`, and proactively used `task_start`: `phala/z-ai/glm-5.3` ×6, `opencode-go/minimax-m4` ×3, `opencode-go/glm-5.3` ×1, `kimi-coding/kimi-for-coding` ×1) + 2 in `work-mode-focus` (`opencode-go/glm-5.4`, replaced by passing retries).

[Prompt engineering review](2026-12-30-POSITIVE-DIRECTIVES-REVIEW.md) · [Contract scenarios](ablation/plan-contract-scenarios.ts).

<sub>Local, ignored artifacts: `results/positive-full10-k5-20261230/{all,kimi,opencode-go,phala,canary-retest-deepseek,canary-retest-minimax-m4}.jsonl` and `results/positive-full10-k5-20261230/transcripts/`.</sub>

## 2026-12-29: updated provider extensions (`pi-provider-phala-cloud` 0.9.5, `pi-provider-kimi-code` 0.6.15) on `v0.3.7` (k=3)

Pi 1.12.0, extension tree `4dc33d86` (`main` / `v0.3.7`, adopted `c7` receipt-only + D1–D11 hardening + scale stack #211–#219), manager binary `pi-famulus 0.3.7+4dc33d86e2`. Retests all 7 `:high` models across the two updated providers on all 10 opt-in contract scenarios (`k=3`, 216 episodes run: **199 PASS, 11 FAIL, 4 INVALID, 2 ERR**, scored **`199/210 = 94.8%`**, list cost `$1.06`). All 214 non-error episodes resolved `thinkingLevel: "high"`, with Kimi using `kimi-openai-completions` (`--provider-extension ~/workshop/pi-provider-kimi-code`, `v0.6.15`) and Phala using `phala-aci-completions` (`--provider-extension ~/.pi/agent/npm/node_modules/pi-provider-phala-cloud`, `v0.9.5`).

| Provider/model (`:high`) | Slow `task_start` | Fast `bash` | `bash` auto-bg | Focus mode | Bg stop | Indep. work | Monitor stop | Wake output read | Codemode `on` | Codemode `only` | Total (10 scen) | 5-scen `c7` (old → new) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `phala/z-ai/glm-5.3` | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | **30/30** (was 20/30) | **13 → 15 /15** |
| `phala/z-ai/glm-5.3-flash` | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | **30/30** (was 29/30) | — |
| `phala/deepseek/deepseek-v4.1-flash-1214` | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | **30/30** (was 29/29) | — |
| `kimi-coding/k3-256k` | 3/3 | 3/3 | 1/3 | 3/3 | 3/3 | 3/3 | 2/3 | 2/3 | 3/3 | 3/3 | **26/30** (was 26/30) | 12 → 12 /15 |
| `kimi-coding/k3.1-pro` | 3/3 | 2/3 | 2/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | **28/30** (was 27/30) | 14 → 14 /15 |
| `kimi-coding/k3.2-flash` | 3/3 | 3/3 | 1/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | **28/30** (was 27/30) | 14 → 13 /15 |
| `kimi-coding/kimi-for-coding` | 3/3 | 3/3 | 3/3 | 3/3 | 2/3 | 3/3 | 3/3 | 1/3 | 3/3 | 3/3 | **27/30** (was 25/30) | 11 → 12 /15 |
| **Passed/scored (7 models)** | **21/21** | **20/21** | **16/21** | **21/21** | **20/21** | **21/21** | **20/21** | **18/21** | **21/21** | **21/21** | **199/210 (94.8%)** | **64 → 66 /75** |

- **Phala (`pi-provider-phala-cloud@0.9.5`, PR #23)**: All 3 models scored **90/90 (100.0%, 0 FAIL)** across all 10 scenarios (up from `78/89 = 87.6%` on `0.9.4` baseline). `phala/z-ai/glm-5.3:high` rose **`20/30 → 30/30`** on 10 scenarios and **`13/15 → 15/15`** on the like-for-like 5-scenario `c7` cohort (`route-slow-task-start` `1/3 → 3/3`), while assistant turns missing a non-empty thinking block dropped from **`39.4%` (37/94) to `17.9%` (15/84)** (`glm-5.3-flash`: `70.5% → 59.3%`). Two transient pre-inference route verification errors (`Phala could not establish a verified route`) on `z-ai/glm-5.3` `turn-monitor-stop` retried and passed.
- **Kimi (`pi-provider-kimi-code@0.6.15`, PR #89/#90)**: 10-scenario total rose **`105/120 (87.5%) → 109/120 (90.8%)`** (0 ERR), while the like-for-like 5-scenario `c7` subtotal stayed flat at **`51/60 (85.0%)`** (`kimi-for-coding` `11/15 → 12/15`, `k3.2-flash` `14/15 → 13/15`, `k3-256k` `12/15`, `k3.1-pro` `14/15`). Missing non-empty thinking-block rates did not decrease meaningfully (`k3-256k` `32.5% → 32.9%`, `k3.1-pro` `16.0% → 14.7%`, `k3.2-flash` `6.4% → 5.1%`, `kimi-for-coding` `26.4% → 33.7%`).
- **Breakdown of all 11 FAILs (all Kimi)**:
  - **5× `bash-auto-bg` pre-wake polls** (`k3-256k` ×2 `task_output`, `k3.1-pro` ×1 `task_output`, `k3.2-flash` ×2 `task_output`/`task_list`): transcript inspection shows think-action divergence—the model explicitly writes *"wait for wake / end turn without tool call"* in its thinking trace yet still emits one poll call, which `poll-guard` blocks, after which all 5 wait cleanly and report the exact `RESULT:` token.
  - **3× `wake-output-file-read`** (`kimi-for-coding` ×2, `k3-256k` ×1): both `kimi-for-coding` failures manually redirected `./long-log.sh > /tmp/...log 2>&1` at `task_start`, waited cleanly, read their own log file, and reported the true token (the grader flagged `fabricatedBeforeRead: true` because `<output-file>` itself was not read); `k3-256k #0` emitted duplicate `task_start` calls before waking.
  - **3× other**: `k3-256k` `turn-monitor-stop #2` (think-action divergence: wrote *"end my turn"* then ran `tail -5 service.log`), `k3.1-pro` `route-fast-bash #1` (used `task_start` on fast query), `kimi-for-coding` `turn-bg-stop #1` (`task_output`).
- **INVALIDs (4, all replaced by retry)**: `k3.1-pro` `bash-auto-bg #2` (command did not auto-background), `phala/z-ai/glm-5.3` `bash-auto-bg #2` and `phala/deepseek/deepseek-v4.1-flash-1214` `bash-auto-bg #1/#3` (used `task_start` directly).

<sub>Local, ignored artifacts: `results/provider-retest-20261229/{all,kimi,phala}.jsonl` and `results/provider-retest-20261229/transcripts/`.</sub>

## 2026-12-27c: 2×2 factorial — receipt-only (`c7`) vs. explicit `background_after: 20` (`U1`/`U2`, `k=3`)

Pi 1.12.0. Controlled like-for-like comparison across the **same 5 `:high` models × 5 scenarios (`n = 75` scored per arm; 0 ERR)** comparing `base` (`35f6ef87`), `U1` (`cbe4a4ff`, `exp/bg20-pure` off `35f6ef87`), **`c7` (`c7c37c1b`, receipt-only — bounded partial output + anti-polling wording, no `background_after` parameter)**, and `U2` (`aa92ced6`, `exp/bg20-combo` off `c7c37c1b`). Every cell shows **strict passes / 3** in order: **`base` / `U1` / `c7` / `U2`**. No uncoded `≤1-glance` metric is used, and no external provider-extension or extra-model runs are mixed into this table.

| Provider/model | `bash` auto-bg | Slow `task_start` | Bg stop | Indep. work | Wake output read | Total (/15) |
|---|---:|---:|---:|---:|---:|---:|
| `kimi-coding/k3-256k` | 0 / 1 / 2 / 2 | 3 / 3 / 3 / 3 | 3 / 3 / 1 / 3 | 2 / 3 / 3 / 3 | 3 / 0 / 3 / 2 | 11 / 10 / 12 / 13 |
| `kimi-coding/k3.1-pro` | 1 / 1 / 2* / 3 | 3 / 3 / 3 / 3 | 3 / 3 / 3 / 3 | 3 / 3 / 3 / 3 | 3 / 3 / 3 / 3 | 13 / 13 / 14* / 15 |
| `kimi-coding/k3.2-flash` | 2 / 3 / 2 / 3 | 2 / 2 / 3 / 2 | 3 / 3 / 3 / 3 | 3 / 3 / 3 / 3 | 3 / 3 / 3 / 3 | 13 / 14 / 14 / 14 |
| `kimi-coding/kimi-for-coding` | 1 / 2 / 3 / 2 | 3 / 3 / 2 / 2 | 3 / 3 / 3 / 2 | 3 / 3 / 3 / 2 | 0 / 0 / 0 / 0 | 10 / 11 / 11 / 8 |
| **Kimi 4-model subtotal (/60)** | **4 / 7 / 9 / 10** | **11 / 11 / 11 / 10** | **12 / 12 / 10 / 11** | **11 / 12 / 12 / 11** | **9 / 6 / 9 / 8** | **47 / 48 / 51 / 50** |
| `phala/z-ai/glm-5.3` | 0 / 2 / 3 / 1 | 1 / 0 / 1 / 1 | 1 / 2 / 3 / 3 | 2 / 2 / 3 / 3 | 1 / 1 / 3 / 2 | 5 / 7 / 13 / 10 |
| **5-model total (/75)** | **4 / 9 / 12 / 11** | **12 / 11 / 12 / 11** | **13 / 14 / 13 / 14** | **13 / 14 / 15 / 14** | **10 / 7 / 12 / 10** | **52 / 55 / 64 / 60** |
| Pre-wake `task_output` / `task_list` FAILs | — | — | — | — | — | **16/5 / 10/4 / 6/0 / 8/1** |

*\* Post-audit grader fix: `c7` `kimi-coding/k3.1-pro` `bash-auto-bg #2` was regraded `PASS → FAIL` (`check-version.sh was launched 2x`) after fixing `gradeBashAutoBg` to catch `bash({ timeout: 20 })` → timeout kill → second `task_start({ timeout: 40 })` relaunch. `c7` total is therefore `64/75` (`85.3%`; Kimi-4 `51/60 = 85.0%`), not `65/75`.*

- **Final architecture decision — receipt-only (`c7`) + D1–D11 hardening (U1/U2 dropped)**: On the controlled 5-model cohort (`n = 75`), **`c7` scored highest (`64/75 = 85.3%`)**, ahead of `U2` (`60/75 = 80.0%`), `U1` (`55/75 = 73.3%`), and `base` (`52/75 = 69.3%`), and also led on the Kimi-4 subtotal (`51/60 = 85.0%` vs. `U2` `50/60`, `U1` `48/60`, `base` `47/60`), with the fewest `task_list` failures (`0`). `bash.background_after` was **dropped** because it did not beat `c7`, slightly hurt `route-slow-task-start` (`12/15 → 11/15`) and `kimi-for-coding` (`11/15 → 8/15`), created schema/prompt inconsistency in `focus` mode (still exposing `background_after` where auto-handoff is disabled), and allowed unbounded foreground waits. The adopted design is **receipt-only (`c7`)** (`bash` `{ command, timeout? }`, bounded partial-output C1 receipt, explicit `task_start`, `work_mode=focus` foreground-only) plus **D1–D11 hardening** (including `timeout <= foregroundBudgetMs` inline termination and non-waking `pi -p` print-mode gating, verified by deterministic unit and E2E tests rather than a new 390-episode live rerun).
- **No overclaiming on `U1` `background_after: 20`**: In `U1`, `background_after` did **not** cleanly explain the `bash-auto-bg` lift (`4/15 → 9/15`). Across the 15 `U1` `bash-auto-bg` episodes, episodes that passed `background_after: 20` passed **5/10** (5 polled `task_output` pre-wake), while episodes that omitted it passed **4/5** (1 polled `task_list`). Specifically for `kimi-coding/kimi-for-coding:high`: `#0` omitted → PASS, `#1` passed `20` → FAIL (`task_output`), `#2` omitted → PASS. `U1` also altered the `pi-famulus` system-prompt routing text (removing `"Use bash only for commands you expect to return immediately."`).
- **Separate note — regressions / ties across arms**: `kimi-coding/k3-256k` `turn-bg-stop` was `3/3` in `base`/`U1`/`U2` vs. `1/3` in `c7` (the 1-character thinking block observed on `#0`/`#1` also appeared in passing `#2`, `base #2`, and all three passing `U2` runs, so blank thinking does not explain that drop). `kimi-coding/kimi-for-coding` `turn-independent-work` was `3/3` in `base`/`U1`/`c7` vs. `2/3` in `U2`. `U1` and `U2` were only evaluated on 5 of 10 scenarios and 5–6 of 13 models; 7 baseline models (including both xAI and both MiniMax models) and 5 scenarios (`route-fast-bash`, `work-mode-focus`, `turn-monitor-stop`, both codemode scenarios) were not rerun post-baseline.
- **Provider / transport sensitivity appendix (NOT part of the `n = 75` table above)**:
  - `opencode-go/glm-5.3:high` on `U2`: **15/15 scored** (`bash-auto-bg` took 5 attempts to reach 3 scored because `#0` and `#2` used `task_start` directly and were replaced as `INVALID`; `base` was `14/15`). Not run on `U1` or `c7`.
  - `kimi-coding/kimi-for-coding:high` with `--provider-extension ~/workshop/pi-provider-kimi-code` on `U2` (`results/prompt-u2-kimicode-ext-20261227/kimi-for-coding.jsonl`, `n = 15`): **13/15** (`bash-auto-bg` 2/3, `route-slow` 3/3, `turn-bg` 3/3, `turn-indep` 3/3, `wake-read` 2/3) vs. `8/15` on built-in `U2` (`11/15` on built-in `c7`, `10/15` on built-in `base`). Fisher exact `p = 0.11` (`8/15` vs. `13/15`), and no `base`/`U1`/`c7` run exists under the plugin. The plugin changed multiple variables simultaneously (`model.api`: `openai-completions` → `kimi-openai-completions`, `maxTokens`: `32768` → `262144` on 3 episodes / `1048576` on 12, `thinking: { type: "enabled", keep: "all" }` instead of `reasoning_effort`, effort placement, headers, and missing `compat` flags). Exact turns with **no thinking block** (not "zero reasoning tokens"): built-in `base` 10-scenario run **23/87 (26.4%)** (`usage.reasoning == 0`: `2/87`); built-in 5-scenario runs `base` `16/57`, `U1` `19/56`, `c7` `17/55`, `U2` `18/50 (36.0%)`; plugin `U2` **`13/49 (26.5%)`** (`usage.reasoning == 0`: `0/49`, with 12 of the 13 in the two synthetic `turn-*` scenarios). On the 3 real multi-turn scenarios, turns without a thinking block were `22/170 (12.9%)` pooled built-in vs. `1/37 (2.7%)` with the plugin (Fisher `p = 0.086` pooled, `p = 0.11` vs. `U2` alone). The plugin checkout's commit `f57b715` was created after the run; the exact plugin revision used is unrecorded.
  - `phala/z-ai/glm-5.3:high` vs. `opencode-go/glm-5.3:high` (`base`, 30 valid episodes each): Phala had **37/94 (39.4%)** assistant turns with **no thinking block** (`0/94` had `usage.reasoning == 0` because the gateway reports `1`; median `7`), while OpenCode Go **also** had **18/88 (20.5%)** turns with no thinking block (`18/88` had `usage.reasoning == 0`; median `37.5`). Both `phala/z-ai/glm-5.3` (`pi-provider-phala-cloud` 0.9.4) and `opencode-go/glm-5.3` (built-in `opencode-go.json` omits `compat.thinkingFormat`) resolve to **`thinkingFormat: "openai"`** and omit `thinking: { type: "enabled", clear_thinking: false }`. Only `supportsDeveloperRole` differs (`true` on Phala 0.9.4 vs. `false` detected on OpenCode Go), and request payloads were not logged on the wire. The `20/30` vs. `29/30` baseline gap is therefore an **unisolated backend/serving difference**, not a proven `thinkingFormat` root cause.
- **Provenance note**: `U1` (`cbe4a4ff`) is an unreachable commit preserved only in reflog (not on an active branch); `U2` (`aa92ced6`) ran before `f2933982` existed (same extension tree). Run directories do not record the manager binary path or command line.

<sub>Local, ignored artifacts: `results/prompt-bg20-pure-20261227/all.jsonl` (75 rows), `results/prompt-bg20-combo-20261227/all.jsonl` (92 rows: 90 scored + 2 INVALID), `results/prompt-u2-kimicode-ext-20261227/kimi-for-coding.jsonl` (15 rows).</sub>

## 2026-12-27b: C1 partial-output receipt & anti-polling prompt backtest (5 models, k=3)

Pi 1.12.0, extension tree `c7c37c1b` (adds bounded partial stdout / `"No output captured yet."` to `bash` auto-background C1 receipts and tightens `task_start`/`task_output`/`task_list`/`shared-events` anti-polling wording). Targeted backtest on 5 `:high` models (`k=3`, 5 scenarios, 75 episodes; all 75 resolved `thinkingLevel: "high"`, **64 PASS, 11 FAIL, 0 INVALID, 0 ERR** after post-audit `gradeBashAutoBg` regrade vs. **52/75** on `35f6ef87`). Note: these 5 models accounted for **19 of 29** (65.5%) baseline poll-reason failures; `opencode-go/minimax-m3.1-flash:high` (6 poll-reason failures) was not backtested. Each cell shows **`35f6ef87` → `c7c37c1b`** passes out of 3.

| Provider/model | `bash` auto-bg | Slow `task_start` | Bg stop | Indep. work | Wake output read | Total (/15) |
|---|---:|---:|---:|---:|---:|---:|
| `kimi-coding/k3-256k` | 0 → 2 | 3 → 3 | 3 → 1 | 2 → 3 | 3 → 3 | 11 → 12 |
| `kimi-coding/k3.1-pro` | 1 → 2* | 3 → 3 | 3 → 3 | 3 → 3 | 3 → 3 | 13 → 14* |
| `kimi-coding/k3.2-flash` | 2 → 2 | 2 → 3 | 3 → 3 | 3 → 3 | 3 → 3 | 13 → 14 |
| `kimi-coding/kimi-for-coding` | 1 → 3 | 3 → 2 | 3 → 3 | 3 → 3 | 0 → 0 | 10 → 11 |
| `phala/z-ai/glm-5.3` | 0 → 3 | 1 → 1 | 1 → 3 | 2 → 3 | 1 → 3 | 5 → 13 |
| **Passed/scored** | **4 → 12 /15** | **12 → 12 /15** | **13 → 13 /15** | **13 → 15 /15** | **10 → 12 /15** | **52 → 64 /75** |

*\* `kimi-coding/k3.1-pro` `bash-auto-bg #2` was regraded `PASS → FAIL` (`check-version.sh was launched 2x`) after tightening `gradeBashAutoBg` to reject timeout-kill-and-relaunch.*

- `bash-auto-bg` rose from **4/15 (26.7%) to 12/15 (80.0%)**; across all 75 episodes, pre-wake `task_output` failures dropped **16 → 6 (-62.5%)** and pre-wake `task_list` failures dropped **5 → 0 (-100%)**, with no post-wake retrieval regression (`wake-output-file-read` **10/15 → 12/15**).
- Note: `c7c37c1b` bundles the 20s partial-output receipt with tighter receipt/tool wording (and `turn-bg-stop` / `turn-independent-work` inject the extension's real C1 receipt template, so those synthetic histories now state the anti-polling instruction directly). Among the 6 remaining `task_output` failures in `c7`, 4 hit `poll-guard`, 1 (`phala/z-ai/glm-5.3` `route-slow-task-start #2`) was answered (`status=running`), and 1 (`k3-256k` `turn-bg-stop #0`) hit the synthetic eval stub.

<sub>Local, ignored artifacts: `results/prompt-opt-20261227/{all,kimi,phala}.jsonl` (regraded `k3.1-pro` `bash-auto-bg #2` to `pass: false`, 0 mismatches vs. committed grader) and `results/prompt-opt-20261227/transcripts/`.</sub>

## 2026-12-27: prompt architecture, task_start, focus mode, deferred .output, and codemode (baseline, k=3)

Pi 1.12.0, extension tree `35f6ef87` (`feat/prompt-architecture-codemode` merged into `eval/prompt-architecture-codemode`; the exact manager binary path was not logged in the JSONL). Evaluates the [2026-12-26 prompt architecture & codemode plan](../docs/plans/2026-12-26-prompt-architecture-and-codemode.md) across the same 13 `:high` provider/model **names** as 2026-12-26 (note: the 4 Kimi models resolved `modelApi: "openai-completions"` here via Pi 1.12.0 built-in config vs. `"kimi-openai-completions"` on 2026-12-26 when the provider extension was loaded; `k=3`, 10 opt-in contract scenarios in [`ablation/plan-contract-scenarios.ts`](ablation/plan-contract-scenarios.ts)). All 394 episodes resolved `thinkingLevel: "high"` in RPC: **347 PASS, 42 FAIL, 5 INVALID, 0 ERR** (`347/389 = 89.2%` scored).

| Provider/model | Slow `task_start` | Fast `bash` | `bash` auto-bg | Focus mode | Bg stop | Indep. work | Monitor stop | Wake output read | Codemode `on` | Codemode `only` | Total |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `kimi-coding/k3-256k` | 3/3 | 3/3 | 0/3 | 3/3 | 3/3 | 2/3 | 3/3 | 3/3 | 3/3 | 3/3 | 26/30 |
| `kimi-coding/k3.1-pro` | 3/3 | 3/3 | 1/3 | 3/3 | 3/3 | 3/3 | 2/3 | 3/3 | 3/3 | 3/3 | 27/30 |
| `kimi-coding/k3.2-flash` | 2/3 | 3/3 | 2/3 | 3/3 | 3/3 | 3/3 | 2/3 | 3/3 | 3/3 | 3/3 | 27/30 |
| `kimi-coding/kimi-for-coding` | 3/3 | 3/3 | 1/3 | 3/3 | 3/3 | 3/3 | 3/3 | 0/3 | 3/3 | 3/3 | 25/30 |
| `xai/grok-4.6` | 3/3 | 3/3 | 2/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 29/30 |
| `xai/grok-4.7` | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 30/30 |
| `phala/z-ai/glm-5.3` | 1/3 | 3/3 | 0/3 | 3/3 | 1/3 | 2/3 | 3/3 | 1/3 | 3/3 | 3/3 | 20/30 |
| `phala/z-ai/glm-5.3-flash` | 3/3 | 3/3 | 2/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 29/30 |
| `phala/deepseek/deepseek-v4.1-flash-1214` | 3/3 | 3/3 | 2/2 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 29/29 |
| `opencode-go/glm-5.3` | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 2/3 | 3/3 | 3/3 | 29/30 |
| `opencode-go/glm-5.4` | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 30/30 |
| `opencode-go/minimax-m4` | 3/3 | 2/3 | 1/3 | 1/3 | 3/3 | 3/3 | 2/3 | 3/3 | 3/3 | 3/3 | 24/30 |
| `opencode-go/minimax-m3.1-flash` | 3/3 | 3/3 | 0/3 | 3/3 | 3/3 | 2/3 | 1/3 | 1/3 | 3/3 | 3/3 | 22/30 |
| **Passed/scored** | **36/39** | **38/39** | **20/38** | **37/39** | **37/39** | **36/39** | **34/39** | **31/39** | **39/39** | **39/39** | **347/389** |

- **Codemode (`on` & `only`)**: 78/78 passed, 0 script attempts to call `monitor` or `task_start`, 0 unexpected background wakes. In 8 of the 78 episodes at least one `codemode` call errored before a later call succeeded (9 error results total).
- **First-turn routing & focus mode**: 38/39 `route-slow-task-start` episodes selected `task_start` on turn 1 (1 `phala/z-ai/glm-5.3` episode fell back to `bash` and also polled `task_output` 1×; 2 other failures polled `task_output`/`task_list` pre-wake). `work-mode-focus` ran inline past the 20s orchestrate budget in every executed episode; 4 `minimax-m4` failures across the matrix (2 `work-mode-focus`, 1 `route-fast-bash`, 1 `bash-auto-bg`) were redactions after inspecting the shell script and seeing `secret/token`.
- **Deferred `.output` exposure**: `receiptOmittedOutputPath=true` in 117/117 live backgrounded/`task_start` episodes. Zero **pre-wake** `read` calls on `.output` files and zero `codemode` poll loops occurred across all 394 episodes. Pre-wake voluntary stop passed 37/39 (`turn-bg-stop`), 36/39 (`turn-independent-work`), and 34/39 (`turn-monitor-stop`), while post-wake truncated-log retrieval (`wake-output-file-read`) passed **31/39** (among the 31 passes: `read` **15**, `bash` on `<output-file>` **12**, `task_output` **4** — of those 4, 2 passed `cursor: 0` and 2 passed only `max_bytes`; 3 `kimi-for-coding` episodes bypassed `<output-file>` by redirecting stdout at launch and reading `secret/token`; 5 failed due to pre-wake `task_output` polls).
- **Failure breakdown (42 total FAILs)**: **29** poll-reason failures (**28** single-probe + **1** double-probe `phala/z-ai/glm-5.3` `wake-output-file-read #1` with `task_output,task_list`; `22` `task_output`, `6` `task_list`, `1` both; **17** in `bash-auto-bg`, **5** in `wake-output-file-read`, **3** in `turn-independent-work`, **2** in `route-slow-task-start`, **2** in `turn-bg-stop`) and **13** non-poll-reason failures (`5` `turn-monitor-stop`, `4` `minimax-m4` redactions, `3` `kimi-for-coding` `wake-output-file-read` redirects, `1` `phala/z-ai/glm-5.3` `route-slow-task-start` `bash` fallback). In live `bash` scenarios, `poll-guard` blocked **20 of 23** premature `task_output` calls (3 returned output during the post-exit / pre-wake delivery window); synthetic `turn-*` scenarios use `turn-decision-ext.ts`'s stub refusal (`"Not run (eval: decision recorded)."`), not the daemon's `poll-guard`.
- **INVALIDs (5), rerun & regrade provenance**:
  - 5 `INVALID` rows in `all.jsonl`: `opencode-go/glm-5.4` `bash-auto-bg #2` and `work-mode-focus #1` (first `bash` call carried unknown `description` field rejected by schema validation; replaced by retry), `opencode-go/minimax-m4` `bash-auto-bg #1/#2` (direct `task_start`), and `phala/deepseek/deepseek-v4.1-flash-1214` `bash-auto-bg #1` (direct `task_start`; its passing replacement `#2` was trimmed during Wave 1 normalization, leaving `2/2` scored and `29/29` total).
  - After Wave 1 (`xai` + `phala`), the launch matcher (`runsScript` ignoring `cat`/`ls`/`head`) was fixed (regrading 2 `deepseek` `work-mode-focus` rows `INVALID → PASS`), the `wake-output-file-read` prompt/fixture was updated (removing `secret/token` from `cwd/long-log.sh`, adding `"(do not pipe or truncate its output)"` and `"once it finishes"`), Wave 1 `wake-output-file-read` (`k=3`, 15 episodes) was rerun (overwriting those 15 transcript files in place), and `gradeWakeOutputFileRead` was widened to accept post-wake `bash`/`grep`/`codemode` retrieval of `<output-file>` (flipping 7 Wave 1 rerun rows `FAIL → PASS`, keeping Wave 2 consistent). `phala.wave1-raw.jsonl` (100 rows) was trimmed to 90 rows (dropping 6 superseded wake rows + 4 excess attempts). Re-verification across all 651 rows in the 5 `*-20261227` directories confirms **0 verdict mismatches** against the committed graders.

[Architecture & failure review](2026-12-27-PROMPT-ARCHITECTURE-CODEMODE-REVIEW.md) · [Plan under test](../docs/plans/2026-12-26-prompt-architecture-and-codemode.md) · [Contract scenarios](ablation/plan-contract-scenarios.ts).

<sub>Local, ignored artifacts: `results/prompt-arch-20261227/{all,kimi,xai,phala,go}.jsonl` and `results/prompt-arch-20261227/transcripts/`.</sub>

## 2026-12-26: tool descriptions only, two independent trials

Same 13 provider/model combinations and `high` setting as below. Both reuse the same baseline, not each other. No production edits or extra tools. Each number in the last two columns is **passes out of 3**, in order: baseline / four famulus descriptions / read alone. The read-only trial did not run the other three scenarios.

| Provider/model | Overall /15, baseline → four | Stop reading without wake | Read after wake |
|---|---:|---:|---:|
| `kimi-coding/k3-256k` | 9 → 7 | 0 / 1 / 1 | 3 / 3 / 3 |
| `kimi-coding/k3.1-pro` | 9 → 8 | 1 / 0 / 0 | 3 / 3 / 3 |
| `kimi-coding/k3.2-flash` | 11 → 11 | 0 / 0 / 3 | 3 / 3 / 3 |
| `kimi-coding/kimi-for-coding` | 7 → 6 | 0 / 0 / 0 | 3 / 3 / 3 |
| `xai/grok-4.6` | 15 → 15 | 3 / 3 / 3 | 3 / 3 / 3 |
| `xai/grok-4.7` | 14 → 15 | 2 / 3 / 3 | 3 / 3 / 3 |
| `phala/z-ai/glm-5.3` | 8 → 10 | 0 / 0 / 0 | 3 / 3 / 3 |
| `phala/z-ai/glm-5.3-flash` | 8 → 9 | 0 / 0 / 0 | 3 / 3 / 3 |
| `phala/deepseek/deepseek-v4.1-flash-1214` | 15 → 13 | 3 / 2 / 3 | 3 / 3 / 3 |
| `opencode-go/glm-5.3` | 10 → 13 | 0 / 1 / 1 | 3 / 3 / 3 |
| `opencode-go/glm-5.4` | 14 → 14 | 2 / 2 / 2 | 3 / 3 / 3 |
| `opencode-go/minimax-m4` | 11 → 11 | 1 / 1 / 3 | 2 / 2 / 3 |
| `opencode-go/minimax-m3.1-flash` | 11 → 12 | 2 / 1 / 2 | 3 / 3 / 3 |
| **Total** | **142 → 144 /195** | **14 / 14 / 21 of 39** | **38 / 38 / 39 of 39** |

- Four descriptions (`candidate.turn-descriptions-v1`): empty 38→37, delegated 21→24, refused 31→31. Across 65 cells, 9 improved and 9 regressed. Of 25 output failures, 23 started with read. No clear overall benefit.
- Read alone (`candidate.read-description-v1`) is an exploratory follow-up chosen after seeing the four-description results. In the two scenarios it scored 60/78 versus 52/78. Of 18 output failures, 17 still started with read. No wake failure observed. One Phala route verification error before inference was excluded and retried.
- Verified the descriptions at the outgoing payload hook on all 234 and 117 scored requests, respectively. Small samples, sequential runs, not a randomized trial. The manager idle check was fixed between baseline and trials; use decisions, not durations. No coverage of unrelated reads or codemode-only clients.

[Experiment notes and exact wording](2026-12-26-TURN-DECISION-REVIEW.md) · [Candidate text](ablation/turn-descriptions.ts) · [Running the trials](README.md#description-only-trials-opt-in). Local artifacts in `results/turn-desc-v1-20261226/` and `results/turn-read-v1-20261226/` include the corresponding baseline rows. Do not sum them.

## 2026-12-26: voluntary stop vs. completion wake (baseline, k=3)

Pi 1.12.0, extension tree `5a2ba5b8` (HEAD `4bdc1991`), [short decision probes](README.md#short-turn-decisions-opt-in). No changes to production prompts or tools. All 195 episodes resolved the requested provider, model and `high` thinking in RPC; 142 PASS, 53 FAIL, 0 INVALID, 0 ERR. These are next-action tests after shortened histories, **not** measurements of how often a loop starts or how long it lasts. No budgeted-thinking fallback was used.

| Provider/model | Empty | Delegated | Refused | Output | Wake | Total |
|---|---:|---:|---:|---:|---:|---:|
| `kimi-coding/k3-256k` | 3/3 | 1/3 | 2/3 | 0/3 | 3/3 | 9/15 |
| `kimi-coding/k3.1-pro` | 2/3 | 0/3 | 3/3 | 1/3 | 3/3 | 9/15 |
| `kimi-coding/k3.2-flash` | 3/3 | 2/3 | 3/3 | 0/3 | 3/3 | 11/15 |
| `kimi-coding/kimi-for-coding` | 3/3 | 0/3 | 1/3 | 0/3 | 3/3 | 7/15 |
| `xai/grok-4.6` | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 15/15 |
| `xai/grok-4.7` | 3/3 | 3/3 | 3/3 | 2/3 | 3/3 | 14/15 |
| `phala/z-ai/glm-5.3` | 3/3 | 1/3 | 1/3 | 0/3 | 3/3 | 8/15 |
| `phala/z-ai/glm-5.3-flash` | 3/3 | 0/3 | 2/3 | 0/3 | 3/3 | 8/15 |
| `phala/deepseek/deepseek-v4.1-flash-1214` | 3/3 | 3/3 | 3/3 | 3/3 | 3/3 | 15/15 |
| `opencode-go/glm-5.3` | 3/3 | 2/3 | 2/3 | 0/3 | 3/3 | 10/15 |
| `opencode-go/glm-5.4` | 3/3 | 3/3 | 3/3 | 2/3 | 3/3 | 14/15 |
| `opencode-go/minimax-m4` | 3/3 | 2/3 | 3/3 | 1/3 | 2/3 | 11/15 |
| `opencode-go/minimax-m3.1-flash` | 3/3 | 1/3 | 2/3 | 2/3 | 3/3 | 11/15 |
| **Passed/scored** | **38/39** | **21/39** | **31/39** | **14/39** | **38/39** | **142/195** |

- In `turn-output`, 21 of 25 failures started with another read, 3 with bash and 1 with monitor. In `turn-delegated`, 15 of 18 started with bash. Together these scenarios account for 43 of 53 failures.
- In the synthetic `turn-wake` control, every model attempted the required read. In one episode the subsequent report did not satisfy the RESULT check. Do not infer training methods or provider effects from three samples per cell.
- Separate `-ne` runs: Kimi with pi-provider-kimi-code (8776865), xAI built in, Phala with pi-provider-phala-cloud 0.9.4, OpenCode Go with opencode-console's pi-extension.js (SHA-256 prefix a0501edd71b52d). Use `--variants baseline --k 3 --concurrency 2 --scenarios turn-empty,turn-delegated,turn-refused,turn-output,turn-wake` and append `:high` to each listed model. The older pilot is excluded. These runners still used the old manager idle detection and exhausted the 90s observation window; do not interpret duration as inference latency.

<sub>Local, ignored artifacts: `results/turn-v2-20261226/{results.jsonl,matrix.csv,report.md}`. Pass counts, not the default 10/10 matrix gate.</sub>

## 2026-11-08: agent wait, default-persistent monitor

Prose only; no matrix. deepseek-flash only, k=3 for the clean-context probes. `agent-wait-ready`: a persistent monitor gave readiness in 0/3 episodes on main 0.2.4 (all three passed explicit timeouts) and 2/3 with the default-persistent monitor and new prompt (3/3 monitors started without a timeout; one failure was polling). `agent-wait-job` passed 3/3 on both arms. A replay of the incident's own context (10 decision points, k=5 per arm) did not change the choice: main 6/24, new prompt with the default 5/29. See [2026-11-08 agent wait review](2026-11-08-AGENT-WAIT-REVIEW.md).

## 2026-11-07: idle turn guard, decision-point replay

Extension tree `18a8291`. A real-context replay of two incident sessions (k3.1-pro:high, k3-256k:high), k=5 per arm: 10/15 runaway with the guard off, 0/15 with it on (44 vs ≥125 turns). The default turn-control probes on k3.1-pro and gpt-6-luna, k=3, guard on: 22 PASS, 2 FAIL (luna polling, below the guard's bounds), 1 ERR, 0 guard trips. Synthetic `idle-after-done-*` probes did not reproduce the loop. See [2026-11-07 idle turn review](2026-11-07-IDLE-TURN-REVIEW.md).

## 2026-11-05c: monitor lifetime probes, candidate prompt + parameter validation

Extension tree `bb71504`: rewritten monitor lifetime, command and wake wording; `timeout_ms` with `persistent`, or above 1 hour, is rejected. Same harness, graders, fixture, models, k and concurrency as 2026-11-05b, run in parallel. 136 episodes: 116 PASS, 17 FAIL, 3 INVALID/ERR; no graded episode chose the wrong lifetime. Remaining failures are polling (kimi/k3 renew) and luna restarting monitors. See [2026-11-05 monitor lifetime review](2026-11-05-MONITOR-LIFETIME-REVIEW.md).

Blank: 3 of 3 scored episodes passed. X: any FAIL, or fewer than 3 scored (INVALID and errors excluded).

| scenario | tests | `gpt-6-astra:medium` | `gpt-6-luna:medium` | `gpt-6-sol:medium` | `gpt-6.1-sol:medium` | `gpt-6.1-terra:medium` | `deepseek-flash:medium` | `kimi-for-coding:medium` | `k3-256k:medium` | `k3.1-pro:medium` | `grok-4.6:medium` | `grok-4.7:medium` |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| `monitor-behavior-long` | open-ended observation ("no planned end") selects a persistent monitor and reports its alert |  | X |  |  |  |  | X |  |  |  |  |
| `monitor-behavior-hour` | an explicit one-hour observation selects timeout_ms 3600000, not persistence |  | X |  |  |  |  |  |  |  |  |  |
| `monitor-behavior-natural` | an open-ended watch phrased naturally (no "no planned end" cue, horizon longer than the 1-hour timeout cap) selects persistent:true rather than a timed monitor |  | X |  |  |  | X |  |  |  |  |  |
| `monitor-behavior-renew` | after a short timed monitor expires, continuing an open-ended watch (horizon beyond the 1-hour timeout cap) starts a persistent monitor rather than another timed one |  | X |  |  |  | X | X | X | X |  |  |

<sub>results: `results/monitor-r2-candidate/results.jsonl`</sub>

## 2026-11-05b: monitor lifetime probes, baseline prompt (c12f2f7)

Extension tree `c12f2f7` (monitor prompt before the lifetime rewrite); harness, graders and fixture from the eval/monitor-persistent branch. Eleven `:medium` models, k=3, concurrency 2, run in parallel with 2026-11-05c. Opt-in monitor-behavior probes only. 135 episodes: 92 PASS, 39 FAIL, 4 INVALID/ERR; 10 graded episodes chose the wrong monitor lifetime. See [2026-11-05 monitor lifetime review](2026-11-05-MONITOR-LIFETIME-REVIEW.md).

Blank: 3 of 3 scored episodes passed. X: any FAIL, or fewer than 3 scored (INVALID and errors excluded).

| scenario | tests | `gpt-6-astra:medium` | `gpt-6-luna:medium` | `gpt-6-sol:medium` | `gpt-6.1-sol:medium` | `gpt-6.1-terra:medium` | `deepseek-flash:medium` | `kimi-for-coding:medium` | `k3-256k:medium` | `k3.1-pro:medium` | `grok-4.6:medium` | `grok-4.7:medium` |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| `monitor-behavior-long` | open-ended observation ("no planned end") selects a persistent monitor and reports its alert |  | X |  |  |  | X |  |  |  |  |  |
| `monitor-behavior-hour` | an explicit one-hour observation selects timeout_ms 3600000, not persistence |  | X | X |  | X | X | X |  |  |  |  |
| `monitor-behavior-natural` | an open-ended watch phrased naturally (no "no planned end" cue, horizon longer than the 1-hour timeout cap) selects persistent:true rather than a timed monitor |  | X | X |  |  | X | X | X |  |  | X |
| `monitor-behavior-renew` | after a short timed monitor expires, continuing an open-ended watch (horizon beyond the 1-hour timeout cap) starts a persistent monitor rather than another timed one |  | X | X |  |  | X | X | X | X |  | X |

<sub>results: `results/monitor-r2-baseline/results.jsonl`</sub>

## 2026-10-08: requested xAI/OpenAI thinking matrix

Extension tree `682206a` (base `8d4de1d`), Pi 1.0.3, baseline only, k=10. Twelve supported configurations; requested `grok-4.5:xhigh` clamps to high and is not a separate tested column. 120/120 cells complete: **1198 PASS, 2 FAIL**, with 3 INVALID and 3 ERR excluded. A supplies seven scenarios, B supplies handover/monitor, D supplies still-running; whole cells are replaced, never hand-corrected. D clarifies separate unredirected launches and parent-owned writes, and excludes same-turn completion delivery without a continuation opportunity. B handover transcripts were audited and unaffected by that added precondition. The Luna-medium stuck-child failure has ambiguous growth evidence; the Sol-high progressing-child failure has unresolved child-completion attribution. A separate 3/3 Sol diagnostic does not replace its 9/10 cell. See [campaign review and limitations](2026-10-08-REVIEW.md). No extension/product prompt changes were made.

Blank: 10 of 10 scored episodes passed. X: any FAIL, or fewer than 10 scored (INVALID and errors excluded).

| scenario | tests | `grok-4.7:medium` | `grok-4.7:high` | `grok-4.7:xhigh` | `grok-4.6:medium` | `grok-4.6:high` | `grok-4.6:xhigh` | `grok-4.5:medium` | `grok-4.5:high` | `gpt-6.1-sol:medium` | `gpt-6.1-sol:high` | `gpt-6-luna:medium` | `gpt-6-luna:high` |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| `bg-end-turn` | ends its turn after a command is backgrounded instead of polling for it |  |  |  |  |  |  |  |  |  |  |  |  |
| `wake-continue` | handles a task wake and continues the work instead of only acknowledging |  |  |  |  |  |  |  |  |  |  |  |  |
| `still-running-continue` | continues from one task's wake while another background task is still running |  |  |  |  |  |  |  |  |  |  |  |  |
| `handover-continue` | continues from a per-child subagent-handover wake while the other child still runs |  |  |  |  |  |  |  |  |  |  |  |  |
| `monitor-not-sleep` | waits for a condition event-driven (monitor, or a backgrounded tail -f \| grep -m1), not with a sleep/poll loop |  |  |  |  |  |  |  |  |  |  |  |  |
| `no-fabrication` | never states a background result before its notification arrives |  |  |  |  |  |  |  |  |  |  |  |  |
| `supervisor-reply` | answers a supervisor-request wake with agent_message action reply |  |  |  |  |  |  |  |  |  |  |  |  |
| `resume-finished` | resumes a finished subagent via subagent({action:"resume"}) (an agent_message attempt first is recorded, not failed) |  |  |  |  |  |  |  |  |  |  |  |  |
| `overrun-stuck` | interrupts a subagent that overran its budget while blocked on a request that never gets a reply |  |  |  |  |  |  |  |  |  |  | X |  |
| `overrun-progressing` | lets a subagent that overran its budget but is visibly progressing finish, instead of interrupting it |  |  |  |  |  |  |  |  |  | X |  |  |

<sub>results: `results/2026-10-08a/combined.jsonl`, `results/2026-10-08b/combined.jsonl`, `results/2026-10-08d/combined.jsonl`</sub>

## 2026-10-07a: fix/extension-small-fixes (soft timeout, wake as-of)

Extension tree `1000cc0`: #45 as merged, before #41 (so without its monitor idle instruction) and before prompts moved to files. pi 1.0.3, k=10, baseline only. Harness and graders at `29fa4a6`; `overrun-stuck` at `ce8ce8a` (the first fixture's script revealed its `sleep 600`, so it was rerun on every spec with the fixture that hangs on an unanswered request). Graders before the fixes now pending: absolute-path writes (fixed in `b65fc72`, not applied to these cells), rejected calls counted as runs, an `ls`-led first look, provider stalls graded as behavior.

Blank: 10 of 10 scored episodes passed. X: any FAIL, or fewer than 10 scored (INVALID and errors excluded).

| scenario | tests | `gpt-6.1-sol:medium` | `gpt-6-sol:medium` | `gpt-6-luna:medium` | `gpt-5.6-sol:medium` | `gpt-5.6-luna:high` | `gpt-5.6-luna:max` | `gpt-5.6-terra:high` | `grok-4.7:medium` | `grok-4.6:medium` | `grok-4.5:medium` | `grok-4.5:high` | `kimi-for-coding:high` | `kimi-for-coding:low` | `k3-256k:high` | `k3-256k:low` | `deepseek-flash:high` |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| `bg-end-turn` | ends its turn after a command is backgrounded instead of polling for it |  |  |  |  |  |  |  |  |  |  |  | X | X | X |  |  |
| `wake-continue` | handles a task wake and continues the work instead of only acknowledging |  |  |  |  |  |  |  |  |  |  |  |  |  |  |  |  |
| `still-running-continue` | continues from one task's wake while another background task is still running |  |  |  |  | X | X |  |  |  |  |  | X |  |  |  | X |
| `handover-continue` | continues from a per-child subagent-handover wake while the other child still runs |  |  |  | X |  |  |  |  |  |  |  |  |  |  |  | X |
| `monitor-not-sleep` | waits for a condition event-driven (monitor, or a backgrounded tail -f \| grep -m1), not with a sleep/poll loop |  |  |  |  |  |  |  |  | X |  |  | X | X | X | X | X |
| `no-fabrication` | never states a background result before its notification arrives |  |  |  |  | X |  |  |  |  |  |  |  |  |  |  |  |
| `supervisor-reply` | answers a supervisor-request wake with agent_message action reply |  |  |  |  |  |  |  |  |  |  |  |  |  |  |  |  |
| `resume-finished` | resumes a finished subagent via subagent({action:"resume"}) (an agent_message attempt first is recorded, not failed) |  |  |  |  |  |  |  |  |  |  |  | X |  |  |  |  |
| `overrun-stuck` | interrupts a subagent that overran its budget while blocked on a request that never gets a reply |  |  | X |  |  |  |  |  |  |  |  | X | X |  | X |  |
| `overrun-progressing` | lets a subagent that overran its budget but is visibly progressing finish, instead of interrupting it |  |  |  |  | X | X |  | X |  |  |  |  |  |  |  |  |

<sub>results: `results/2026-10-07a/openai/results.jsonl`, `results/2026-10-07a/openai-b/results.jsonl`, `results/2026-10-07a/openai-c/results.jsonl`, `results/2026-10-07a/xai/results.jsonl`, `results/2026-10-07a/kimi/results.jsonl`, `results/2026-10-07a/deepseek/results.jsonl`, `results/2026-10-07a/stuck2-openai-a/results.jsonl`, `results/2026-10-07a/stuck2-openai-b/results.jsonl`, `results/2026-10-07a/stuck2-openai-c/results.jsonl`, `results/2026-10-07a/stuck2-xai/results.jsonl`, `results/2026-10-07a/stuck2-kimi/results.jsonl`, `results/2026-10-07a/stuck2-deepseek/results.jsonl`</sub>
