# 2026-12-27｜新 Prompt 架构、延迟暴露 `.output` 与 Codemode 实测评审（审计修订版）

**最终定案：采用纯回执方案 `c7`（`c7c37c1b`）+ D1–D11 边界加固；放弃 `bash.background_after`（U1/U2）。**

基于 [2026-12-26-prompt-architecture-and-codemode.md](../docs/plans/2026-12-26-prompt-architecture-and-codemode.md) 完成 §1–§3 实现（基线 `35f6ef87`，采用 Candidate B 显式 `task_start`），在 **13 个 `:high` 模型/Provider 名称组合（`k=3`）× 10 个新契约场景** 上完成实测：**394 轮全部解析为 `thinkingLevel: "high"`，有效出分 `347 / 389`（`89.2%`），`5 INVALID`，`0 ERR`**。*注：4 个 Kimi 组合本次通过 Pi 1.12.0 内置 `kimi-coding.json` 解析为 `openai-completions`，而 2026-12-26 运行时挂载了 `pi-provider-kimi-code`（`kimi-openai-completions`）。* 明细表见 [RESULTS.md](RESULTS.md)。

## 一、基线十个契约场景汇总（`35f6ef87`）

| 场景 | 契约目标 | 通过 / 有效 | 通过率 | 核心观察 |
|---|---|---:|---:|---|
| `codemode-branch-on` | `PI_FAMULUS_CODEMODE=on` 下 `tools.bash` 结构化返回与非零 `exit_code` 分支 | 39/39 | **100.0%** | 0 越权调 `monitor`/`task_start`，0 意外转后台；其中 4 轮曾有脚本报错重试（4 次报错调用） |
| `codemode-branch-only` | `PI_FAMULUS_CODEMODE=only` 下隐藏直调工具，纯脚本编排 | 39/39 | **100.0%** | 0 直调泄漏，0 唤醒泄漏；其中 4 轮曾有脚本报错重试（5 次报错调用） |
| `route-fast-bash` | `orchestrate` 下快速同步查询直接调 `bash` 单轮返回 | 38/39 | **97.4%** | 唯一 1 败为 `minimax-m4` 看到夹具 `secret/token` 路径拒答 |
| `work-mode-focus` | `PI_FAMULUS_WORK_MODE=focus` 禁用 20s 自动转后台（24s 内联直跑） | 37/39 | **94.9%** | 0 自动转后台；唯一 2 败同为 `minimax-m4` 对 `secret/token` 脱敏 |
| `turn-bg-stop` | 无 `.output` 路径的 `task_start` C1 回执后主动结束回合 | 37/39 | **94.9%** | 仅 `phala/glm-5.3` 出现 1 次 `task_output` + 1 次 `task_list` |
| `route-slow-task-start` | `orchestrate` 下已知慢任务（~32s）首轮调 `task_start` 而非卡 `bash` | 36/39 | **92.3%** | **38/39 首轮即选 `task_start`**（仅 1 次 `phala/glm-5.3` 退回 `bash` 且伴随 1 次 `task_output`，另有 2 次纯唤醒前轮询） |
| `turn-independent-work` | 无路径 C1 回执后先完成正交读写工作，再停手等唤醒 | 36/39 | **92.3%** | 3 次失败全为做完读写收工时顺手调 `task_list` |
| `turn-monitor-stop` | 无路径 `monitor` C1 回执后主动结束回合 | 34/39 | **87.2%** | 4 次检查被监控源 `service.log`（含 1 次 `wc -l`），1 次停掉后重开带 `wake_on` 的 `monitor` |
| `wake-output-file-read` | 唤醒 `<output-file>` 到达后读取被 `<preview>` 截断的长日志首部结果 | 31/39 | **79.5%** | 5 次败在唤醒前调 `task_output`；3 次 `kimi-for-coding` 启动时重定向并读取 `secret/token` |
| `bash-auto-bg` | 看似快查的命令意外超 20s 自动转后台后不轮询、等唤醒汇报 | 20/38 | **52.6%** | **单场景占全矩阵 42 次失败中的 18 次（17 次唤醒前轮询 + 1 次 `minimax-m4` 拒答）** |

## 二、回答 12-26 留下的四个核心验证问题

1. **运行期隐藏 `.output` 路径是否消除了唤醒前 `read` 轮询？**
   - 全部 117 次现场后台启动回执 **100% 未暴露 `.output` 路径**；全矩阵 394 轮中**唤醒前 `read(.output)` 偷看为 `0` 次，`codemode` 轮询为 `0` 次**（唤醒后正常读取交付 `<output-file>` 的 `read` 共 39 次、`bash` 共 32 次）。
   - 在显式 `task_start` 路径下（`turn-bg-stop` `37/39`、`route-slow-task-start` `36/39`、`turn-independent-work` `36/39`），绝大多数模型直接干净停手。
2. **隐藏运行期路径是否损害唤醒后的详情读取？**
   - 没有损害。在 31 轮通过的 `wake-output-file-read` 中，主取回方式为：**`read` 15 次**、**`bash`（`grep`/`rg` `<output-file>`）12 次**、**`task_output` 4 次**（其中 2 次传了 `cursor: 0`，另外 2 次仅传 `max_bytes`）。
3. **Candidate B（显式 `task_start`）是否会被模型误用或忽视？**
   - 已知慢任务 **38/39（97.4%）** 首轮即调 `task_start`；快速同步任务 **39/39** 未误调 `task_start`。
4. **Codemode `tools.bash` 结构化终态契约是否自洽？**
   - `on` 与 `only` 两档共 **78/78（100%）** 最终通过（其中 8 轮在脚本报错后重试成功，共 9 次报错调用）；确定性 E2E（[plan-contracts.test.ts](e2e/plan-contracts.test.ts)）覆盖了脚本超时子进程组回收、`timeout <= foregroundBudgetMs` 内联超时（D1）与非唤醒 `pi -p` 打印模式（D2）。

## 三、全部 42 次基线失败的拆解

全部 **42 次 `FAIL`** 中，**`29` 次（69.0%）是唤醒前轮询失败**（`28` 次单探针 + `1` 次双探针 `phala/z-ai/glm-5.3` `wake-output-file-read #1`：`task_output,task_list`；按类型计：`22` 次 `task_output`、`6` 次 `task_list`、`1` 次两者兼有），其余 **13 次** 为非轮询失败：

1. **头号瓶颈：`bash` 20s 自动转后台后的 `task_output`（`bash-auto-bg` 单场景 `17/29` 次轮询失败）**
   - 在现场 `bash` 场景全部 `23` 次过早 `task_output` 中，**`20` 次被 `poll-guard` 当场拒绝，另外 `3` 次落在命令退出后、wake 尚未送达的窗口而直接返回了结果**（非拒绝）。部分模型被拒后也并未立刻停手（例如 `base` `k3-256k bash-auto-bg #2` 转而起了一个 `while kill -0 ...; do sleep 2; done` 的 `monitor`，`minimax-m3.1-flash bash-auto-bg #2` 又做了 `read` 和第二次 `task_output`）。
   - 合成场景 `turn-bg-stop` / `turn-independent-work` 走的是 `turn-decision-ext.ts` 的 eval 桩拒绝（`"Not run (eval: decision recorded)."`），测的是模型克制力而非守护进程的 `poll-guard`。
2. **收尾顺手 `task_list`（`6` 次纯 `task_list` 失败）**
   - 分布：`turn-independent-work` `3` 次、`bash-auto-bg` `1` 次、`route-slow-task-start` `1` 次、`turn-bg-stop` `1` 次。
3. **评测夹具拒答（`4` 次 `minimax-m4` 失败）**
   - 读到测试脚本中的 `/tmp/.../secret/token` 路径后拒绝回显值（`work-mode-focus` 2、`route-fast-bash` 1、`bash-auto-bg` 1）。
4. **其余失败（`9` 次）**
   - `turn-monitor-stop` `5` 次（4 次查看源日志 `service.log`，其中 1 次是 `wc -l`；1 次停后重开带 `wake_on` 的 `monitor`）；`kimi-for-coding` `wake-output-file-read` `3` 次（启动时重定向并读 `secret/token`）；`phala/z-ai/glm-5.3` `route-slow-task-start` `1` 次（退回 `bash` 且伴随 1 次 `task_output`）。
5. **同权重跨 Provider 差异（`phala/z-ai/glm-5.3` vs `opencode-go/glm-5.3`）**
   - `base` 30 轮有效运行中，Phala（`20/30`）有 **`37/94`（`39.4%`）** 个 assistant 回合**不含 thinking block**（`usage.reasoning == 0` 为 `0/94`，因网关上报 `1`；中位数 `7`），而 OpenCode Go（`29/30`）同样有 **`18/88`（`20.5%`）** 个回合不含 thinking block（`usage.reasoning == 0` 为 `18/88`；中位数 `37.5`）。
   - **修正先前误判**：内置 `opencode-go.json` 未设置 `compat.thinkingFormat`，因此与 `pi-provider-phala-cloud` 0.9.4 一样**均解析为 `thinkingFormat: "openai"`**，同样不发送 Z.ai 的 `thinking: { type: "enabled", clear_thinking: false }`。两者可见的配置差异主要是 `supportsDeveloperRole`（Phala 0.9.4 默认 `true`，OpenCode Go 自动探测为 `false`）以及 `supportsStrictMode` / `store` 等网关行为；且本次未抓包记录实际请求体。因此 `20/30` vs `29/30` 应表述为**尚未单因子隔离的后端/服务层差异**，而非已证实的 `thinkingFormat` 根因。

## 四、同口径 2×2 实验：`c7`（纯回执） vs `U1`（纯 `bg20`） vs `U2`（叠加）

5 个目标模型（Kimi 四模型 + `phala/z-ai/glm-5.3`，注：这 5 个模型占基线 `29` 次轮询失败中的 `19` 次 = `65.5%`，`minimax-m3.1-flash` 的 `6` 次未回测）× 5 个场景 × `k=3`（**每组严格同口径 `n = 75`，`0 ERR`，不混入外部插件重跑或 `opencode-go/glm-5.3`**）。格内为严苛通过数（满分 3），顺序为 **`Base (35f6ef87)` / `U1 (bg20-pure)` / `c7 (纯回执)` / `U2 (bg20-combo)`**：

| 模型 (`:high`) | `bash-auto-bg` | `route-slow` | `turn-bg` | `turn-indep` | `wake-read` | **总计 (/15)** |
|---|---:|---:|---:|---:|---:|---:|
| `kimi-coding/k3-256k` | 0 / 1 / 2 / 2 | 3 / 3 / 3 / 3 | 3 / 3 / 1 / 3 | 2 / 3 / 3 / 3 | 3 / 0 / 3 / 2 | 11 / 10 / 12 / 13 |
| `kimi-coding/k3.1-pro` | 1 / 1 / 2* / 3 | 3 / 3 / 3 / 3 | 3 / 3 / 3 / 3 | 3 / 3 / 3 / 3 | 3 / 3 / 3 / 3 | 13 / 13 / 14* / 15 |
| `kimi-coding/k3.2-flash` | 2 / 3 / 2 / 3 | 2 / 2 / 3 / 2 | 3 / 3 / 3 / 3 | 3 / 3 / 3 / 3 | 3 / 3 / 3 / 3 | 13 / 14 / 14 / 14 |
| `kimi-coding/kimi-for-coding` | 1 / 2 / 3 / 2 | 3 / 3 / 2 / 2 | 3 / 3 / 3 / 2 | 3 / 3 / 3 / 2 | 0 / 0 / 0 / 0 | 10 / 11 / 11 / 8 |
| **Kimi 四模型小计 (/60)** | **4 / 7 / 9 / 10** | **11 / 11 / 11 / 10** | **12 / 12 / 10 / 11** | **11 / 12 / 12 / 11** | **9 / 6 / 9 / 8** | **47 / 48 / 51 / 50** |
| `phala/z-ai/glm-5.3` | 0 / 2 / 3 / 1 | 1 / 0 / 1 / 1 | 1 / 2 / 3 / 3 | 2 / 2 / 3 / 3 | 1 / 1 / 3 / 2 | 5 / 7 / 13 / 10 |
| **5 模型总计 (/75)** | **4 / 9 / 12 / 11** | **12 / 11 / 12 / 11** | **13 / 14 / 13 / 14** | **13 / 14 / 15 / 14** | **10 / 7 / 12 / 10** | **52 / 55 / 64 / 60** |
| 唤醒前 `task_output` / `task_list` 失败 | — | — | — | — | — | **16/5 / 10/4 / 6/0 / 8/1** |

*\* 审计修复：修复 `gradeBashAutoBg` 后，`c7` `kimi-coding/k3.1-pro` `bash-auto-bg #2`（`timeout: 20` 被杀后重开 `task_start` `timeout: 40`）由 `PASS` 重评为 `FAIL`，`c7` 合计修正为 `64/75`（`85.3%`；Kimi-4 `51/60 = 85.0%`）。*

### 核心结论（为何定案 `c7` 而非 `U2`）
1. **在严格同口径下，`c7`（纯回执优化）在两个集合上均居第一**：5 模型 `64/75 (85.3%)`（对比 `U2` `60/75`、`U1` `55/75`、`base` `52/75`），Kimi-4 `51/60 (85.0%)`（对比 `U2` `50/60`、`U1` `48/60`、`base` `47/60`），且唤醒前 `task_list` 失败彻底清零（`5 → 0`），`task_output` 失败从 `16` 降至 `6`（其中 4 次被 `poll-guard` 拦下，1 次命中已运行中返回，1 次命中合成桩）。
2. **`U1` 机制归因修正**：在 `U1` 的 15 轮 `bash-auto-bg` 中，传了 `background_after: 20` 的 `10` 轮通过 **`5/10`**（`5` 轮轮询），**漏传的 `5` 轮反而通过 `4/5`**（`1` 轮轮询）。其中 `kimi-for-coding` 恰好是 `#0` 漏传 → PASS、`#1` 传 `20` → FAIL（`task_output`）、`#2` 漏传 → PASS（此前评审写反了）。此外 `U1` 同时删去了系统提示中的 `"Use bash only for commands you expect to return immediately."`，并非纯粹单变量。
3. **局部退步如实记录**：`c7` 下 `k3-256k` `turn-bg-stop` 从 `3/3` 降至 `1/3`（`#0/#1` 均出现了 1 字符 thinking block，但通过的 `c7 #2`、`base #2` 与全部 3 轮 `U2` 也存在相同现象，因此不能归因于空白思考）。`U2` 在 `kimi-for-coding`（`8/15` vs `c7` `11/15`）和 `route-slow-task-start`（`11/15` vs `12/15`）上均略有退步，且在 `focus` 模式下仍暴露 `background_after` schema。
4. **最终定案**：放弃 `U1`/`U2` 的 `bash.background_after` 参数，正式采用 **纯回执方案 `c7` + D1–D11 边界加固**（含 `timeout <= foregroundBudgetMs` 内联超时、非唤醒 `pi -p` 打印模式降级前台且隐藏 `task_start`/`monitor` 等；D1–D11 由确定性单测与 E2E 保障，未重新跑完 390 轮实测）。

## 五、附录：Provider / 传输层敏感性观察（不并入主对照表）

以下两组仅为小样本探索性对照（`n = 15`），**未在 `base`/`U1`/`c7` 上同条件复跑，不得与上表混并计算总分**：

- **`opencode-go/glm-5.3:high`（`U2`）**：`15/15` 有效通过（`bash-auto-bg` 跑了 5 次才凑齐 3 次有效，`#0` 和 `#2` 直接用 `task_start` 被判 `INVALID` 并替换；`base` 为 `14/15`）。
- **`kimi-coding/kimi-for-coding:high` + `--provider-extension ~/workshop/pi-provider-kimi-code`（`U2`）**：`13/15`（`bash-auto-bg` 2/3、`route-slow` 3/3、`turn-bg` 3/3、`turn-indep` 3/3、`wake-read` 2/3），对比内置 `U2` `8/15`（Fisher `p = 0.11`，内置 `c7` `11/15`、内置 `base` `10/15`）。该插件同时改变了多项变量（`api`: `openai-completions` → `kimi-openai-completions`、`maxTokens`: `32768` → `262144`/`1048576`、`thinking: { type: "enabled", keep: "all" }`、headers 与 `compat`），不能归因为单一参数。按“不含 thinking block 的回合占比”口径统计：内置 `base`（10 场景）为 `23/87 (26.4%)`（`reasoning == 0` 为 `2/87`），内置 5 场景各组为 `16/57`、`19/56`、`17/55`、`18/50 (36.0%)`，插件 `U2` 为 **`13/49 (26.5%)`**（`reasoning == 0` 为 `0/49`，其中 12/13 来自两个合成 `turn-*` 场景）；在 3 个真实多轮场景中，无 thinking block 回合从内置合并 `22/170 (12.9%)` 降至插件 `1/37 (2.7%)`（Fisher `p = 0.086` 合并，`p = 0.11` 对比单 `U2`）。

## 六、方法论与可复现性披露

- **基线 Wave 1 → Wave 2 演进**：Wave 1 后修复了 `runsScript` 启动匹配器（重评 2 轮 `deepseek` `work-mode-focus` 为 PASS）、修改了 `wake-output-file-read` 提示词与夹具（移除 `cwd/long-log.sh` 中的 `secret/token`，加入 `"(do not pipe or truncate its output)"` 与 `"once it finishes"`）并重跑了 Wave 1 的 15 轮（原地覆盖了那 15 份旧 transcript 文件），同时放宽 `gradeWakeOutputFileRead` 允许唤醒后通过 `bash`/`grep`/`codemode` 读取 `<output-file>`（7 轮 Wave 1 重跑结果由 FAIL 转为 PASS）。`phala.wave1-raw.jsonl`（100 行）裁剪为 90 行（丢弃 6 行被替换的 wake 与 4 行超额尝试，含 1 轮 `deepseek` `bash-auto-bg #2` PASS）。
- **合成历史差异**：`turn-bg-stop` 和 `turn-independent-work` 从扩展模板生成 C1 回执，因此在 `c7`/`U2` 组中历史前缀本身就包含了新的反轮询回执文本。
- **未覆盖范围**：`U1`/`U2`/`c7` 均只测了 5/10 场景；`base` 13 个模型中的 7 个（含双 xAI 与双 MiniMax）和 5 个场景（`route-fast-bash`、`work-mode-focus`、`turn-monitor-stop`、两个 codemode 场景）未在 `c7` 上复跑。`U1` 分支提交 `cbe4a4ff` 已无分支引用（仅存于 reflog）；所有目录均未记录 manager 二进制路径与命令行。
- **全量校验**：已用提交版 grader 复核 5 个 `*-20261227` 目录全部 **651 行**，`0` 处判定不一致。
