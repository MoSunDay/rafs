# Verify report：A01—A03 / C01—C06 修复闭包

## 有效性与非正式边界

元数据定稿后的当前 latest official replay 已完成并通过，`state=executed`、`result=pass`、`run_valid=true`、`current_evidence_valid=true`、`stale=false`。当前有效性仅依据 fresh sealed current attempts、真实 finish 生成并绑定的 execution heads、已验证的 **59 项**索引，以及 evidence README + 27 run 路径的精确最终暂存（6 tracked + 1 untracked 并发路径未暂存）。所有历史 legacy attempts 仍明确为 `legacy_unverified`，raw03 较早失败及其他历史失败全部保留。该结果严格限于仓库文档/归档重放，`formal_evidence=false`，不是正式 T/E/Gate 证据；产品 build/tests 为 `not_executed`、`passed=null`，没有 M0、GA、Gate、发布或正式独立 QA 结论；G0=blocked，release=not_ready。

## 真实重放已核验的结果

- **C01/C02：** 已保留 raw00 的建树前基线、raw01 的显式非敏感环境字段和 raw02 的两份历史归档逐字节身份；environment/archive 阶段均成功。前次历史 raw05 无可用外部日志，仍明确不可完整恢复。
- **legacy 链接：** 既有 raw 字节保持为不变前缀，历史失败同步保留；每条日志第一个新 sealed attempt 的 `previous_attempt_sha256` 已链接其 `legacy-history digest`，后续 attempts 逐链密封。旧 exit 0 或失败均不冒充当前 sealed attempt。
- **C03：** 在最终文档、工具及全部链接目标就绪后追加的预检已通过；统一检查所有 `plans/**/*.md` 的 UTF-8、终止换行、行尾空白、本地链接和 fragment，并检查三份 manifest JSON、精确文件集及文本 whitespace。raw03 的较早失败未被删除。
- **C04：** 已在一次性仓副本通过真实负控，外层观察到预期 42 且 HEAD、完整 index-state 哈希及暂存集不变；随后确定性生成并验证 **59 项**根相对 SHA256SUMS。
- **C05：** 在 raw03/raw04 最新 sealed attempts 均为 0 后追加的综合核验已通过，统一重跑 Markdown/JSON/whitespace/历史归档/索引哈希/精确路径及 execution-heads 检查；下游只接受最新 sealed attempt。
- **C06：** raw06 仅记录 `pending_outer` 独立性边界，raw07 捕获 PRE-COMMIT；随后 `stage` 已成功检查所有最新 sealed attempts、最终 markers、完整闭包及精确暂存集合。

## 工具、heads 与负控覆盖

新工具由六个助手模块组成：`closeout_attempts.py`、`closeout_checks.py`、`closeout_config.py`、`closeout_heads.py`、`closeout_logs.py`、`closeout_negative.py`，职责详见 [attachments.md](attachments.md)。`execution-heads.json` 由每次真实 finish 自动生成并原子更新，绝不手写；它将最新 sealed attempt 与完整 raw 字节摘要绑定，用于发现 suffix truncation 和 stale heads。它不是外部身份或信任锚，串通重写仍需要 outer Git/independent review 才能检测。

真实负控覆盖 common、index、final-before-stage、staging、rollback/rollback-state；也覆盖 covered edit 后新 index 变 stale、raw05/raw06/raw07 suffix truncation、stale/missing/malformed heads、head-update failure、FIFO/socket 等 special files、目录/文件 symlink 和 raw symlink 安全，以及带历史失败的 legacy replay。旧 synthetic early-exit 只能是附加控制，不能作为唯一证明；这些控制也不证明外部 reviewer 身份或抗串通能力。

## 冻结与精确暂存

精确新记录为 **27 文件**，SHA256SUMS 只排除 **5 项**：索引自身、`execution-heads.json`、raw05/raw06/raw07；其余 **22 个新文件**与 evidence README 1、历史 36 共同构成 59 项。索引后任何受覆盖变化都要求从 raw03 新 attempt 并重生成索引；之后只能追加 raw05/raw06/raw07，heads 只能由真实 finish 刷新。统一校验不会把实时额外路径吸收到预期集合。

最终 `stage` 的 before-stage 状态精确为：HEAD 等于 repair base、index 为空；未暂存 tracked 集为 repair-owned `plans/evidence/README.md` 加 **6 个并发 tracked**；untracked 集为 **27 个 run 路径 + 1 个并发 007**。脚本只 `git add` evidence README 和 artifact-paths 列出的 27 路径。after-stage 暂存集精确为 README + 27 路径，**6 tracked + 1 untracked** 并发路径保持未暂存，且 `git diff --cached --check=0`；失败回滚仅限本记录与 README。

raw06 不是外部复核证据；外部 reviewer 必须另行锚定复核。raw07 不能自含最终暂存或 post-commit 证据，repair commit/tree 继续 pending。其余限制见 [known-issues.md](known-issues.md)，退出判定见 [exit-review.md](exit-review.md)。
