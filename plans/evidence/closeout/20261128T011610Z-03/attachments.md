# Attachments and frozen coverage

以下路径均相对于本目录；`artifact-paths.txt` 是机器校验的 **27 文件**精确冻结集合。六个新助手模块均单独列入，不能用旧三工具清单替代。

| 路径 | 用途 | SHA256SUMS |
|---|---|---|
| `artifact-paths.txt` | 27 个新文件精确集合 | 覆盖 |
| `manifest.json` | 身份、legacy、heads、并发保留及恢复限制 | 覆盖 |
| `commands.txt` / `tools/run_stage.sh` | 有序重放入口、finish 封装与精确暂存 | 覆盖 |
| `tools/closeout_check.py` / `tools/markdown_check.py` | 统一 CLI 及 Markdown 校验 | 覆盖 |
| `tools/closeout_attempts.py` | 安全 raw 初始化、私有执行捕获、追加 sealing、finish 后更新 heads | 覆盖 |
| `tools/closeout_checks.py` | common/archive/path/index/raw/staging 检查及确定性索引 | 覆盖 |
| `tools/closeout_config.py` | 27/5 冻结集合、6+1 并发集合、依赖与共享路径/哈希函数 | 覆盖 |
| `tools/closeout_heads.py` | heads 的规范构建、完整 raw 绑定、验证与原子替换 | 覆盖 |
| `tools/closeout_logs.py` | legacy 前缀解析、sealed hash chain、依赖和新鲜度检查 | 覆盖 |
| `tools/closeout_negative.py` | 一次性仓副本中的真实故障注入及恢复检查 | 覆盖 |
| `execution-heads.json` | 每次真实 finish 自动生成；绑定最新 attempt 和完整 raw 字节 | **排除** |
| `report.md` / `verify-report.md` | 报告与核验边界 | 覆盖 |
| `known-issues.md` / `exit-review.md` / `attachments.md` | 限制、退出与附件 | 覆盖 |
| `raw/00-pre-repair-state.txt` | 建树前干净基线 | 覆盖 |
| `raw/01-environment.txt` | 非敏感环境与追加 attempts | 覆盖 |
| `raw/02-archive-identity.txt` | 两历史归档身份、逐 blob 比较及追加 attempts | 覆盖 |
| `raw/03-preflight.txt` | C03 预检；保留历史失败并追加 sealed attempts | 覆盖 |
| `raw/04-negative-control.txt` | C04 真实隔离负控及外层不变量 | 覆盖 |
| `raw/05-final-verification.txt` | C05 post-index 综合核验 | **排除** |
| `raw/06-independent-review-boundary.txt` | C06 独立性边界，非复核证据 | **排除** |
| `raw/07-final-state.txt` | C06 PRE-COMMIT 状态 | **排除** |
| `SHA256SUMS` | 已生成并验证 README 1 + 历史 36 + 新覆盖 22 = **59 项** | **自身排除** |

两份历史目录的全部 36 文件及 repair-owned `plans/evidence/README.md` 也纳入索引。新记录 27 文件中覆盖 22，五个排除项没有静默扩展：`SHA256SUMS` 自身、`execution-heads.json`、raw05、raw06、raw07。现有 raw 旧字节和历史失败保留为未验证 legacy 前缀；真实 fresh appended replay 已链接其 digest，当前结论只采用各日志最新 sealed attempts。最终 stage 已精确暂存 evidence README + 27 个 run 路径（共 28），6 tracked + 1 untracked 并发路径保持未暂存。

Heads 只能由真实 finish 更新，能检测 suffix truncation 和 stale heads，但不是外部身份或信任锚。五个排除项及全部最终字节仍须外层 Git commit/tree 锚定；串通重写还需要 outer Git 或独立复核边界，不能声称内部哈希可抵御 colluding rewrites。
