# Known issues / limitations

1. 前次 `20261127T133742Z-02/raw/05-final-verification.txt` 没有本次可获得的外部调用/终端日志，历史执行上下文、瞬态状态与时序不可完整恢复；本 run 不重建或认证该历史 attempt，当前结论只来自后续 fresh sealed replay。
2. 本 run raw01—raw07 的原始 attempts 仍全部是 `legacy_unverified`，不能作为当前证据；旧字节保持为不变前缀，raw03 较早失败及其他历史失败全部保留。真实 fresh appended replay 已成功追加 sealed attempts，第一个 sealed attempt 链接对应 legacy-history digest，之后逐 attempt 链接；当前 pass 只接受各日志最新 sealed attempt。
3. `execution-heads.json` 只由真实 finish 生成并在每次 finish 后更新，绝不手写；它绑定最新 attempt 和完整 raw 字节，可检测 suffix truncation/stale heads。它不是外部身份或信任锚；若日志、heads、工具被串通重写，仍需 outer Git commit/tree 或独立锚定复核，不声称抗 collusion。
4. raw06 是执行者准备的独立性边界，不是独立审查。外部 reviewer 尚未提供单独锚定的复核记录，`external_independent_review_status=pending_outer`。
5. raw07 是 PRE-COMMIT；其后的最终精确暂存检查已由外层控制台成功完成，但不能被追认为 raw07 的自含 post-stage 证据。修复提交与 tree 在记录内仍为 pending，由外层 Git 锚定。
6. 精确 artifact 集为 27 文件，SHA256SUMS 已由真实重放生成并验证为 59 项 = evidence README 1 + 历史 36 + 新覆盖 22。五个排除项是 SHA256SUMS 自身、execution-heads.json、raw05/raw06/raw07；它不是 signed root manifest。任何后续受覆盖元数据修正仍须从 raw03 重验并确定性重生成索引。
7. 披露的并发修改为 6 tracked（003/005/006、`plans/README.md`、TODO、`plans/adr/006-performance-and-release-gates.md`）+ 1 untracked（007），manifest 固定七个完整路径。本修复未修改、未暂存、未哈希吸收它们；最终 stage 已将 repair-owned `plans/evidence/README.md` 与 27 个 run 路径精确暂存为 28 个路径，6+1 并发路径保持未暂存。
8. C04 的真实隔离负控覆盖 common/index/final-before-stage/staging/rollback、raw05—07 suffix truncation、新 index 过期、heads、special files/symlinks 和 legacy replay；旧 synthetic early-exit 仅是附加控制，不能单独证明失败关闭。
9. 本轮没有产品构建、测试、性能、恢复、M0 或正式 Gate 证据，不推进 E01—E27/T/Gates，不作 GA、gate、产品或发布验证声明；G0=blocked，release=not_ready。当前 pass 仅覆盖仓库文档/归档重放。
