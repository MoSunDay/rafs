# Closeout 修复记录：20261128T011610Z-03

## 身份、保留与结论

本记录修复前次 closeout 的重放、失败关闭和编号边界，不改写历史原件。受测快照仅为 `fbc8015f8ec1ed7d588a2e70d3704447dbd76927`；原归档提交为 `0744e726be79239923d279cfbb73f206a0ff241d`；前次更正提交及本次修复基线均为 `5018db914e113416266e19d37b4b0aed4e9bd1e5`。修复提交与 tree 均为 `null/pending_outer_commit`，只能由引入本记录的外层 Git 提交锚定，不能自指。

[raw00](raw/00-pre-repair-state.txt) 在创建本目录前记录干净基线。[raw02](raw/02-archive-identity.txt) 及统一核验逐 blob 比较 `20261127T122912Z-01` 的 21 文件和 `20261127T133742Z-02` 的 15 文件，二者保持 byte-identical。

元数据定稿后的当前 latest official replay 现已通过：official environment、archive、preflight、negative-control/index、verify、review-boundary、PRE-COMMIT 及最终 stage 均成功完成，raw03 的较早失败与全部历史日志原样保留。当前 `state=executed`、`result=pass`、`run_valid=true`、`current_evidence_valid=true`、`stale=false`；有效性依据是 fresh sealed current attempts、真实 finish 生成的 execution heads、已验证的 **59 项**索引及精确最终暂存。该 pass **仅属于仓库文档/归档重放**，不是正式 T/E/Gate 证据；`formal_evidence=false`，产品构建/测试未执行，不推进 E01—E27、T 或 Gates，不作 GA、gate、产品或发布验证声明，G0 仍 blocked，发布仍 not ready。

## 历史限制、legacy attempts 与编号

前次 [raw05](../20261127T133742Z-02/raw/05-final-verification.txt) 只有仓内归档日志，本次未获外部调用/终端日志，故其原始命令上下文、瞬态状态和时序**不可完整恢复**。本 run 不重建或认证该历史 attempt。

本 run 既有 raw01—raw07 的旧字节仍只作为未验证 legacy 前缀保留；raw03 等日志中的历史失败不得删除或改写，且已在真实重放后继续保持可见。每条 raw 的第一个新 sealed attempt 以该日志的 `legacy-history digest` 作为 `previous_attempt_sha256`，后续 sealed attempts 依次链接前一 sealed digest。当前证据来自追加式 fresh sealed replay 的最新 attempts，旧 exit 0 和全部 legacy attempts 均不能替代它。

编号统一为：C03=[raw03](raw/03-preflight.txt) 预检；C04=[raw04](raw/04-negative-control.txt) 负控及索引；**C05 仅为 [raw05](raw/05-final-verification.txt) 综合核验**；**C06 为 [raw06](raw/06-independent-review-boundary.txt) 独立性边界与 [raw07](raw/07-final-state.txt) PRE-COMMIT 状态**。raw06 由执行者生成，只声明外部独立复核 pending，绝不是复核通过记录。

## 工具与 execution heads

六个新模块分别是 `tools/closeout_attempts.py`（安全初始化、执行、追加 sealing）、`tools/closeout_checks.py`（共同检查、索引及精确暂存）、`tools/closeout_config.py`（冻结集合和共享纯函数）、`tools/closeout_heads.py`（heads 构建/验证/原子更新）、`tools/closeout_logs.py`（legacy/sealed 解析及依赖核验）和 `tools/closeout_negative.py`（一次性仓副本中的真实故障注入）。原 `closeout_check.py`、`markdown_check.py`、`run_stage.sh` 分别保留 CLI、Markdown 校验和阶段编排职责。

`execution-heads.json` 属于精确 artifact 集，但排除于 SHA256SUMS。它只能由真实 logged-stage `finish` 生成，并在每次 finish 后原子刷新，绝不手写；每阶段绑定最新 attempt 编号/类型/sealed digest 与**完整 raw 日志字节**的 SHA-256，同时记录 legacy 数量及 digest。因此它能发现 raw05/raw06/raw07 的记录边界 suffix truncation，以及 stale/missing/malformed heads 和 finish 后 head 更新失败。

Heads 仅是内部 tamper evidence，不认证执行者外部身份，也不是 external trust anchor。若日志、heads 与工具被串通重写，仍须依靠外层 Git commit/tree 或独立锚定复核检测；不得声称具备 adversarial collusion resistance。

## 完整性闭包与负控

[artifact-paths.txt](artifact-paths.txt) 固定本记录 **27 个文件**；fresh replay 已确定性生成并验证 [SHA256SUMS](SHA256SUMS) 的 **59 项 = evidence README 1 + 历史归档 36（21+15）+ 新记录受覆盖 22**。五个排除项精确为 `SHA256SUMS` 自身、`execution-heads.json`、raw05、raw06、raw07。本次元数据定稿未改写 raw 或索引字节；任何后续受覆盖修正仍须从 raw03 重验并确定性重生成索引。本索引不是 signed root manifest。

C04 的主负控在一次性仓副本中执行真实 common/index/final-before-stage/staging/rollback 故障，并覆盖 covered edit 后的新 index 过期、raw05—raw07 suffix truncation、stale/missing/malformed heads、head-update failure、special files/目录及 symlink 条目、raw symlink 安全和 legacy replay。包装器仅在外层 HEAD、完整 index-state 哈希及空暂存集不变且真实 harness 返回预期 42 时通过。旧硬编码 synthetic early-exit 若保留，只是附加控制，绝非唯一证明。

raw00 后披露的并发修改为 **6 tracked + 1 untracked**：003/005/006、`plans/README.md`、TODO、`plans/adr/006-performance-and-release-gates.md`，以及未跟踪 007；精确路径见 manifest。本修复未修改、未暂存、未哈希吸收这七项。最终 `stage` 已成功完成并通过 `git diff --cached --check`：暂存集精确为 repair-owned `plans/evidence/README.md` + **27 个 run 路径 = 28 个路径**，而 **6 tracked + 1 untracked** 并发路径继续保持未暂存。

raw07 只记录暂存前状态；最终精确暂存与复核随后已由外层控制台成功完成，但不构成 raw07 的自含 post-stage 证据。外部 reviewer 仍必须另行提供独立锚定记录，外部独立复核以及 repair commit/tree 均保持 pending。其余限制见 [known-issues.md](known-issues.md)，退出判定见 [exit-review.md](exit-review.md)。
