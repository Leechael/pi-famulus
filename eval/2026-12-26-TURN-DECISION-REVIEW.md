# 2026-12-26｜等待与结束回合：工具描述实验笔记

**结论：暂不合入生产。** 提前在四个 Famulus 工具上说明如何结束，几乎没有改善。直接提示 `read` 有一定收益，但没有解决重复读取。不能把模型遵循提示当作运行时保证。

## 测了什么

Pi 1.12.0，extension tree `5a2ba5b8`。13 个模型/Provider 组合，high，每格 3 次。四个脱敏历史前缀和一个合成 wake 对照，测的是**下一步选择**，不是完整死循环的发生率。正常结束才算通过，Guard 强停不算。模型和 Provider 明细见 [RESULTS.md](RESULTS.md)。

| 场景 | 基线 | A：四个 Famulus 工具 | B：仅 Pi 原生 read |
|---|---:|---:|---:|
| 无剩余任务 | 38/39 | 37/39 | — |
| 已委派，等子代理 | 21/39 | 24/39 | — |
| 轮询被拒后停止 | 31/39 | 31/39 | — |
| 没有新通知，停止读日志 | 14/39 | 14/39 | 21/39 |
| 收到完成通知后读取并汇报 | 38/39 | 38/39 | 39/39 |

A 共 144/195，基线 142/195。日志场景中 25 次失败有 23 次先调了 `read`，因此追加 B。B 只测最后两行，60/78 对比同一基线的 52/78；18 次日志失败中仍有 17 次先调了 `read`。Phala 一次路由验证失败，重试补齐，不计入评分。样本少、分时运行，不能归因于蒸馏或据此给模型排名。

## 实验原文

两轮互不叠加。实际发给 Provider 的工具描述为 **下列前缀 + 空格 + 原描述**。未改系统提示、参数、工具返回或执行逻辑。没有新增工具。见[实验代码](ablation/turn-descriptions.ts)和[复现说明](README.md#description-only-trials-opt-in)。

### A · `candidate.turn-descriptions-v1`

**`bash`**

> Run work, not a sign-off. If all that remains is waiting for a notification, send a plain text reply alone. An echo or true starts another turn.

**`subagent`**

> After delegation, continue independent work if any. Otherwise finish with a text-only reply now. The worker result will start your next turn automatically.

**`task_output`**

> Retrieve specific missing details, not progress. The output file is the same stream: rereading it with read or bash is also polling. If waiting for completion, reply without tools now; fetch details when the completion notification arrives.

**`task_list`**

> Take one inventory when needed. If no work remains, finish with a plain text reply. Checking again does not deliver notifications.

### B · `candidate.read-description-v1`

**`read`**

> For a background task's output file, check the latest notification first. If waiting for completion, finish your reply now without any tool calls. A file read does not wait for the task. After its completion notification, read the file for missing details. Other files and specific diagnostics are unaffected.

## 下次讨论，尚未实施

- **优先零新增工具。** 候选：任务完成前不主动给出输出文件路径；保留 `task_output` 按需诊断，完成 wake 再给路径。必须在首次调用前的工具描述里解释，不靠报错教学。
- 现有 `turn-output` 前缀已经暴露路径并读过四次，不能用它证明“延迟暴露”有效。另建从后台启动返回时开始的成对场景，检查是否转向其他轮询、是否仍能做独立工作和读取必要详情。
- 当前 wake 对照仅测顶层 `read`。Codemode 的 `tools.bash` 仍走 Famulus override，但嵌套 `terminate` 不会自动结束外层。单独验证，不能从本轮外推。
- 模型行为基线可随版本重测；强制执行边界用确定性测试保证。显式 yield 仅是备选，生产方案需先 review。
