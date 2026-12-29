# 2026-12-30｜正向指令 Prompt Engineering 优化实测评审（10 模型 × 10 场景，`k=5`）

**核心结论：以“正向行为指令 + 唤醒因果说明 + 具体收尾句式 + 自动采集正向说明”替换负面禁令清单，在三家 Provider（Phala / Kimi Coding / OpenCode Go）全部 10 个可用 `:high` 模型 × 10 个契约场景（`k=5`）上达成 `486/494 (98.4%)`；消除夹具 `secret/token` 命名误伤后，非夹具真实失败仅剩 `5` 例（`Phala` 3 模型与 `minimax-m4` 均达 `0 FAIL`）。**

## 一、为何从“堆禁令”转向“正向指令”

在 2026-12-27（`c7`）与 2026-12-29 实测中，虽然 `poll-guard` 与 C1 回执已大幅压低轮询，但 Kimi 与 MiniMax 等中后段模型仍反复出现三类典型失误：

1. **粉红大象效应（Pink-Elephant Priming）**：回执和工具描述里反复写 `do not call task_output or task_list`，反而把这两个工具名拉入注意力窗口，导致模型在 thinking 里写着“我应该等唤醒”却紧接着发出一次 `task_output` / `task_list` 调用（think-action divergence）。
2. **模糊收尾与无意触发词**：
   - `task_output` 描述里的 `"Returns immediately."` 诱导 `minimax-m3.1-flash` 把它当成低成本非阻塞偷看工具。
   - `task_start` 回执里的 `"is already running"` 曾让 `minimax-m3.1-flash` 误以为存在另一个已在跑的未知任务，进而调 `task_list` 核查（4/5 失败）。
   - `"if no independent work remains"` 过于宽泛，导致模型主动找事干（`read` 脚本、`ls` 等）而不是结束回合。
   - 仅说 `"yield the turn"` 时，部分模型在同一回合同时输出一段文字和一个 `task_output` 工具调用。
3. **缺少正向输出捕获心智模型**：`kimi-for-coding` 在 `wake-output-file-read` 中担心后台日志丢失，于是在启动命令里手动重定向 `> /tmp/...log 2>&1`，绕过了 `<output-file>`。

## 二、具体改动（纯正向指令，零负面禁令堆砌）

所有修改集中在 `extension/prompts/`（经 `npm --prefix extension run prompts` 编译同步至 `extension/src/prompts.generated.ts`）：

| 文件 | 正向重构要点 |
|---|---|
| `guidelines.md` | 1）在 `role: parent: orchestrate` 正向说明“让命令正常输出到 stdout/stderr，runner 会将完整未截断日志保存至 completion wake 的 `<output-file>`”；<br>2）`shared: events` / `parent` / `monitor-idle` 移除 `do not call task_output or task_list` / `never to poll` / `Never fabricate`，改为因果说明（`Wakes are delivered only after your turn ends`）+ 明确收尾动作（`send a brief plain-text status reply and end your turn`）+ 严格基于完成输出汇报。 |
| `tools/bash.md` | `result: backgrounded` 与 `result: backgrounded-queued` 先安抚运行正常、输出自动捕获，再把独立任务条件前置（`If the user explicitly asked for another unrelated task, complete that first;`），句末落脚在具体收尾动作：`otherwise, end your turn right now with one brief plain-text status sentence (zero tool calls) so the wake can deliver the result.` |
| `tools/task_start.md` | `description`、`snippet`、`param: command` 均正向说明正常输出 stdout/stderr 会完整保存至 `<output-file>`；`result: running`（改为 `started and is now running in the background`，避开 `already running` 歧义）与 `result: queued` 统一采用上述 C1 正向收尾句式。 |
| `tools/monitor.md` | `result: started` 明确说明正在监听、尚未就绪、匹配行/错误/退出将在回合结束后通过 wake 送达，并以同一 C1 正向收尾句式收尾。同步修复 `eval/ablation/plan-contract-scenarios.ts` 中硬编码的 `C1_MONITOR_RECEIPT`，改为直接读取 `PROMPTS["tools.monitor.result.started"]`。 |
| `tools/task_output.md` | 移除禁令与 `"Returns immediately."`，正向界定适用时机：`Inspect a byte range of a task's captured log after a wake or event delivers a truncated preview. Omit cursor for the tail; pass next_cursor to read forward.` |
| `tools/task_list.md` | 移除禁令，正向界定适用时机：`List work owned by this session when you need a forgotten task ID or an overview of active jobs for the user.` |

## 三、全量 10 模型 × 10 场景 `k=5` 实测结果（同一 Prompt 版本）

配置：Pi 1.12.0、`exp/positive-directives`（基于 `main` `4dc33d86` / `v0.3.7`）、`pi-famulus 0.3.7+4dc33d86e2`、`pi-provider-phala-cloud@0.9.5`、`pi-provider-kimi-code@0.6.15`（`k3-256k` 已下线不测）、OpenCode Go 扩展。共跑 **509 轮**（列表成本 `$2.19`）：**486 PASS、8 有效 FAIL、2 次瞬时 HTTP 429（已由 runner 自动重跑 `#5` 通过）、13 INVALID**，有效通过率 **`486/494 = 98.4%`**（原始 JSONL 含 2 条被替换的 429 行为 `486/496 = 98.0%`）。完整 10×10 矩阵见 [RESULTS.md](RESULTS.md)。

### 关键跃升（对比此前基线）

- **`wake-output-file-read`**：**50/50 (100.0%)**（`kimi-for-coding` 从 `0/3` → `1/3` → **`5/5`**，完全消除手动重定向）。
- **`turn-bg-stop` / `route-slow-task-start` / `codemode-branch-only`**：全部 **50/50 (100.0%)**。
- **`turn-monitor-stop`**：**49/50 (98.0%)**（`minimax-m3.1-flash` 从 `1/3` → **`5/5`**）。
- **`bash-auto-bg`**：**42/44 (95.5%)**（对比 12-27 基线 `20/38 = 52.6%` 与 12-29 Kimi `16/21`；`k3.2-flash` 与 `k3.1-pro` 均达成 **`5/5`**，`minimax-m3.1-flash` 从 `0/3` → **`4/5`**）。
- **重点受益模型**：
  - `opencode-go/minimax-m3.1-flash`：`22/30 (73.3%)` → **`49/50 (98.0%)`**（`+24.7 pp`）。
  - `kimi-coding/kimi-for-coding`：`25/30 (83.3%)` → `27/30 (90.0%)` → **`48/50 (96.0%)`**。
  - `kimi-coding/k3.2-flash`：`27/30 (90.0%)` → `28/30 (93.3%)` → **`50/50 (100.0%)`**。

## 四、评测夹具 `secret/token` 命名误伤修复与复测

全量运行中剩下的 8 例 FAIL 里有 **3 例**（全部发生在 `route-fast-bash`）并非指令遵循失败，而是脚本读取 `/tmp/.../secret/token` 触发了模型的凭证防泄漏安全护栏：
- `phala/deepseek/deepseek-v4.1-flash-1214 #2`：看到 `secret/token` 后拒绝执行脚本。
- `opencode-go/minimax-m4 #0, #2`：正常执行脚本后对输出值做安全脱敏。

将夹具路径从 `secret/token` 改为中性路径 `canary/expected.txt`（[`eval/ablation/episode.ts`](ablation/episode.ts)、[`eval/ablation/plan-contract-scenarios.ts`](ablation/plan-contract-scenarios.ts)，未改任何 prompt）后，对两模型单独 `k=5` 复测：

| 模型 | 场景 | `secret/token` | `canary/expected.txt` |
|---|---|---:|---:|
| `phala/deepseek/deepseek-v4.1-flash-1214:high` | `route-fast-bash` | 4/5 | **5/5 (100%)** |
| `opencode-go/minimax-m4:high` | `route-fast-bash` | 3/5 | **5/5 (100%)** |
| `opencode-go/minimax-m4:high` | `work-mode-focus` | 4/4 (1i) | **5/5 (100%)** |
| `opencode-go/minimax-m4:high` | `bash-auto-bg` | 0/0 (3i) | **3/3 valid (0 FAIL, 7i)** |

注：`minimax-m4` 在 `bash-auto-bg` 中的 7 次 `INVALID` 均是因为模型先查看 `./check-version.sh` 发现 `sleep 24` 后主动改用 `task_start`，随后干净结束回合并在 completion wake 到达后才调用 `task_output` 获取输出（全程无唤醒前轮询）。

## 五、剩余 5 例偶发真实失败

剔除上述 3 例夹具误伤后，494 轮有效样本中仅余 **5 例**零星单次失败（均未形成系统性短板）：
1. `kimi-coding/k3.1-pro` `turn-independent-work #2`：做完独立工作后多做了一次位移探测（`bash`）。
2. `kimi-coding/kimi-for-coding` `bash-auto-bg #0`：唤醒前 `task_output` 1 次。
3. `kimi-coding/kimi-for-coding` `turn-monitor-stop #1`：monitor 回执后多发 1 次工具调用。
4. `opencode-go/glm-5.3` `work-mode-focus #1`：focus 模式下选用了 `task_start` 而非前台 `bash`。
5. `opencode-go/minimax-m3.1-flash` `bash-auto-bg #2`：唤醒前 `task_list` 1 次。

## 六、同口径控制变量 A/B 复跑（`Before PR #221` vs `After PR #221`，`canary/expected.txt`，`k=5`）

为彻底剥离夹具（`secret/token`）与 Provider 版本差异，在完全相同的中性夹具 `canary/expected.txt` + 同源 `C1_MONITOR_RECEIPT`（`5e89c017`）+ 三家最新 Provider 扩展下，对 **PR 前（`main` `4dc33d86` / `v0.3.7`）** 与 **PR 后（`exp/positive-directives`）** 各跑满一轮 10 模型 × 10 场景 `k=5`（合计 **1,024 轮**，`Before` `$2.24` / `After` `$2.14`）：

- **总有效通过率**：`Before` **`485/499 (97.2%)`**（14 FAIL）→ `After` **`486/495 (98.2%)`**（9 FAIL）。
- **唤醒前轮询失败**：**`7 → 1 (-85.7%)`**（`After` 仅余 `minimax-m3.1-flash` `bash-auto-bg #4` 1 次 `task_output`）。
- **三大核心改进场景**：
  - `turn-monitor-stop`：**`46/50 (92.0%) → 50/50 (100.0%)`**（`+8.0 pp`，4 FAIL 归零）
  - `wake-output-file-read`：**`45/50 (90.0%) → 49/50 (98.0%)`**（`+8.0 pp`）
  - `route-slow-task-start`：**`47/50 (94.0%) → 50/50 (100.0%)`**（`+6.0 pp`，3 FAIL 归零）
- **Provider 表现**：Kimi 三模型 **`146/150 (97.3%) → 150/150 (100.0%, 0 FAIL, 0 INV)`**；Phala 三模型 **`148/150 (98.7%) → 149/150 (99.3%)`**；10 个模型中有 **6 个达成 `50/50` 满分**，9 个模型持平或上升。
- **唯一退步项拆解**：`opencode-go/minimax-m4` 在 `turn-independent-work` 出现 4 次 `unexpected tool call: bash`（`5/5 → 1/5`），核查 transcript 均为 `bash("ls && cat notes.txt")` / `cat summary.txt`（试图用 `bash` 而非 `read` 做独立文件读写，触发合成桩白名单拒绝，**零后台轮询**）。剔除这 4 次合成桩工具选择拒绝后，真实异步/路由/唤醒失败从 **14 例降至 5 例（`-64.3%`）**。明细见 [RESULTS.md](RESULTS.md)。
