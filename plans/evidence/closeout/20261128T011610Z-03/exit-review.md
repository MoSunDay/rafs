# Exit review

## Closeout 修复任务（不是正式 Gate）

元数据定稿后的当前 latest official replay 已成功完成，最终 `stage` 也已通过；本记录现为 `state=executed`、`result=pass`，但仅属于仓库文档/归档重放，不是正式 Gate。旧 raw01—raw07 attempts 仍明确为 `legacy_unverified`，旧 exit 0、raw03 较早失败与其他历史失败原样保留；当前勾选仅依据后续 fresh sealed 最新 attempts、heads、索引和精确暂存。

- [x] C01/C02：保留两份历史归档；登记受测快照、原提交、前次更正、修复基线和 pending 外层提交/tree；声明前次历史 raw05 不可完整恢复。
- [x] 从 environment 开始 fresh appended replay；每条 raw 的第一个新 sealed attempt 已链接对应 legacy-history digest，旧字节不变且历史失败继续可见。
- [x] C03：raw03 最新 sealed attempt 完成 Markdown/JSON/whitespace/路径预检并退出 0；较早失败保留。
- [x] C04：raw04 最新 sealed attempt 证明真实隔离负控及外层 HEAD/index/暂存不变；确定性生成并验证 **59 项**索引。
- [x] C05：raw05 最新 sealed attempt 完成统一综合核验并退出 0；编号不与 raw06 混用。
- [x] C06：raw06 最新 sealed attempt 仅记录独立性边界，raw07 最新 sealed attempt 捕获 PRE-COMMIT；后续外层 `stage` 已成功检查最终 raw、heads 与精确暂存。
- [x] `execution-heads.json` 完全由真实 finish 生成/更新并绑定最新 attempt 与完整 raw 字节；不手写，不把它当作外部信任锚。
- [ ] 外部 reviewer 提供独立锚定复核记录；本 run 未执行、不伪造该复核，仍为 `pending_outer`。

27 个精确 artifact 中，SHA256SUMS 的五个排除项仅为索引自身、execution heads、raw05/raw06/raw07；其余 22 个新文件加 evidence README 1 与历史 36 构成已验证的 59 项。本次 pass 的有效性依据是 fresh replay 的全部最新 sealed attempts 为 0、索引/heads/完整闭包及最终 `stage` 精确集合通过，而不是 legacy exits。任何后续受覆盖修正仍须从 raw03 重验并重生成索引。

最终暂存已精确包含 repair-owned `plans/evidence/README.md` + 27 个 run 路径，共 **28 个路径**；披露的 **6 tracked + 1 untracked** 并发路径保持未暂存。外部 reviewer、repair commit 和 tree 均保持 pending，heads 不提供外部身份或抗串通保证。

## 正式 Gate 退出检查

- [ ] E01—E27、M0、独立 QA、真实签署及产品构建/测试证据均未由本轮推进或替代。
- [ ] G0—G6 与发布条件未满足。

`formal_evidence=false`；当前 `run_valid=true`、`current_evidence_valid=true` 严格限于仓库文档/归档重放及其 sealed/index/heads/staging 闭包，不构成正式 T/E/Gate、GA 或产品验证证据。外部独立复核和 repair commit/tree 继续 pending；G0 继续 blocked，release=not_ready，不承诺发布日期。
