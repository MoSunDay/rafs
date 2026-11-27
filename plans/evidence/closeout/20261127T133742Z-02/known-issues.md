# Known issues / 剩余阻塞

1. 本更正只完成 C01—C06 文档、哈希和精确路径闭包；产品构建/测试为 `executed=false`、`status=not_executed`、`passed=null`，即 **not executed, therefore no pass claim**，没有 M0 证据。
2. E01—E27 未推进，T01—T27 与所有 Gate 状态不变。E01—E04 所需实际人员 UID、资源预留、日程、量化阈值、双向矩阵接受、ext4 基线、负载采样和独立签署仍缺失，G0 继续 `blocked`。
3. 没有 formal independent QA/verify、领域接受或 real-person signatures。[raw06](raw/06-static-review.txt) 只是单独非执行者的静态、非正式审查，不补足上述独立性。
4. 原记录的三项范围/时序/覆盖 errata 由本记录更正；这不表示原证据被伪造，也不把 `fbc8015f8ec1ed7d588a2e70d3704447dbd76927` 的结论扩展到 `0744e726be79239923d279cfbb73f206a0ff241d` 或后续提交。
5. 文档闭包结论以 [raw03](raw/03-markdown-check-final.txt)、[raw05](raw/05-final-verification.txt)、[raw06](raw/06-static-review.txt) 和 [raw07](raw/07-final-state.txt) 为限。`run_valid=true` 只覆盖最终文档/哈希/路径检查；parent 仅在全部成功后保留并冻结，纠正须完整重跑。
6. 没有文件系统实现、性能/恢复测量、工作负载证据或 G0—G6 批准；发布保持 `not_ready`，不承诺发布日期。raw07 是 PRE-COMMIT 记录，post-commit 证据仅属于外层控制台。
