# 附件索引与哈希边界

## 本记录制品（精确 15 个文件）

| 路径 | 内容 |
|---|---|
| [SHA256SUMS](SHA256SUMS) | 仓库根相对外层索引；生成后含 33 条记录 |
| [attachments.md](attachments.md) | 本清单，完整盘点包括自身在内的 15 个文件 |
| [commands.txt](commands.txt) | 最终检查、精确路径集、索引、提交及外层控制台命令 |
| [exit-review.md](exit-review.md) | C01—C06 文档任务与正式 Gate 的分离 |
| [known-issues.md](known-issues.md) | M0/G0/发布阻塞及产品未执行边界 |
| [manifest.json](manifest.json) | 更正身份、结果、有限运行有效性与机器可读覆盖设计 |
| [report.md](report.md) | 三项 errata、范围、闭包结论及结果日志链接 |
| [verify-report.md](verify-report.md) | C01—C06 核验结果汇总；非正式独立 verify |
| [raw/00-pre-correction-state.txt](raw/00-pre-correction-state.txt) | 新树创建前捕获的清洁状态 |
| [raw/01-environment.txt](raw/01-environment.txt) | 显式非敏感环境字段及退出状态 |
| [raw/02-original-archive-identity.txt](raw/02-original-archive-identity.txt) | 原 21 文件清单、计数、status 和基线 diff |
| [raw/03-markdown-check-final.txt](raw/03-markdown-check-final.txt) | 最终 Markdown 检查及 `exit_status` |
| [raw/05-final-verification.txt](raw/05-final-verification.txt) | post-index 综合核验及 intermediate staging 记录 |
| [raw/06-static-review.txt](raw/06-static-review.txt) | 独立非执行者的静态、非正式审查 |
| [raw/07-final-state.txt](raw/07-final-state.txt) | **PRE-COMMIT** closing state，不含 post-commit 证据 |

[原归档](../20261127T122912Z-01/report.md) 的全部 21 个文件均纳入外层索引，原件不得修改。原索引漏掉、本次明确新增覆盖的三项为原 `SHA256SUMS`、`raw/09-sha256-check.txt` 和 `raw/10-final-state.txt`，仓库根相对完整路径见 [commands.txt](commands.txt)。

## 计数、排除与身份边界

- 总数固定为 **33 = README 1 + 原归档 21 + 新记录受覆盖 11**。
- 新记录固定为 **15 = 8 个顶层文件 + 7 个 raw 文件**；`covered_new=11`。
- 仅排除 4 项：新 `SHA256SUMS` 自身及 post-index 日志 `raw/05-final-verification.txt`、`raw/06-static-review.txt`、`raw/07-final-state.txt`。
- 索引不含任何排除项；索引项使用仓库根相对路径，不得重复、畸形、缺失或含意外项。
- 四项排除制品与索引自身的身份仅由引入本记录的外层 Git 提交锚定；不得增加静默排除或其他 tail identity 边界。

所有最终文档/状态编辑先于 raw03。最终成功的 raw03 后不得手工修改任何受覆盖文件；索引生成后，包括 raw00—03 在内的任何受覆盖文件变化都要求从 raw03 完整重跑。之后只允许写入上述三个排除日志。本索引不是 signed root manifest 或 formal independent verify。
