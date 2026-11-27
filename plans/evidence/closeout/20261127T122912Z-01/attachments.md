# 附件索引

| 路径 | 内容 |
|---|---|
| `manifest.json` | 非正式 closeout 的机器可读身份、范围、状态和制品引用 |
| `commands.txt` | 精确命令及内联文档检查器源码 |
| `raw/00-observed-clean-state.txt` | 创建记录前观察到的清洁状态 |
| `raw/01-pre-run-state.txt` | runner 初始化后的状态；保留临时控制文件事实 |
| `raw/02-environment.txt` | OS、内核、Git、Python、locale 的完整输出和退出状态 |
| `raw/03-suite-discovery.txt` | tracked 文件与构建/测试入口发现结果 |
| `raw/04-markdown-check-pre-edit.txt` | 编辑前文档检查完整摘要 |
| `raw/05-committed-diff-check.txt` | 空树至 HEAD 的 Git whitespace 检查 |
| `raw/06-markdown-check-final.txt` | 最终第 1 次文档检查：1 个提前引用，退出 1，原样保留 |
| `raw/06b-markdown-check-final-rerun.txt` | 修正提前引用后的第 2 次文档检查 |
| `raw/07-final-diff-check.txt` | 最终 tracked diff whitespace 检查 |
| `raw/08-manifest-json-check.txt` | JSON 解析检查 |
| `raw/09-sha256-check.txt` | SHA256SUMS 校验输出 |
| `raw/10-final-state.txt` | 最终 HEAD、porcelain、diff stat 和退出状态 |
| `raw/11-final-tracked-diff.txt` | 两份已修改 tracked 文档的完整 diff |
| `report.md` | 结果汇总、优先级与 closeout 结论 |
| `known-issues.md` | 未执行项与剩余阻塞 |
| `verify-report.md` | 非独立自核结果 |
| `exit-review.md` | 本轮退出与 G0 不退出判定 |
| `SHA256SUMS` | 本记录制品的 SHA-256 索引 |

`SHA256SUMS` 覆盖除其自身、`raw/09-sha256-check.txt` 和 `raw/10-final-state.txt` 之外的全部记录文件（包括本附件）。后两者是在校验和生成后产生的 closing transcripts，不能由同一文件自引用覆盖；最终状态命令不重写任何已覆盖制品。该索引未签名，不是签名根 manifest。
