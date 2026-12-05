# 007：生产等价、受控放量与 GA 授权

> **状态：规划草案 / G0 待评审；当前未批准、未执行、未放量、未 GA。**
> **适用范围：** 同一 RC 从 G6 通过后的生产入场、受控 cohort/批次放量、观察、暂停/回退到 GA 决策。
> **结果声明：** 本文只定义协议和待真实签署的输入，不填写人员、日程、比例、时长、RPO/RTO、S1/S2 或业务阈值，不代表任何任务、证据、Gate 或发布已经完成。

## 1. 权威边界、顺序与当前基线

- T02 在 E02 冻结本协议的候选版本、字段 schema、目标全集及签署责任，T04 在 E04 对本文、实际输入和追踪关系作最终批准；未签署字段保持阻塞，不得以本文中的字段名代替真实值。
- [006](006-delivery-assurance.md) 继续拥有资源、独立性、证据、失效、供应链和签署规则；[005](005-performance-and-release.md) 继续拥有性能统计与重测规则。冲突不得选择较宽松口径，须走 T04 影响分析和原角色重审。
- 本文不新增 T/E 编号或全局 Gate。`P-*` 是生产入场检查，`REL-*` 是发布证据记录，均不得替代或跳过 **G0 → G1 → G2 → G3 → G4 → G5 → G6**；E02 预基线协议签署必须先于 T03 首个正式基线轮次。
- 当前基线以 [TODO](TODO.md) 为准：**T/E 0/27、G 0/7、release not ready、G0 blocked**。本文及未来 `planned` 记录不推进这些计数。
- 005 第 8 节 A 阶段的探索性运行和早期风险探针统一标记 `formal_evidence=false`，不得推进任何 T/E/Gate；正式支撑须另按对应任务协议形成 `formal_evidence=true` 的证据。探针失败仍须建立 FIX、复评并使受影响证据 stale，不能因“非正式”而忽略。
- 正式证据除签署完整外，必须在同一记录同时满足五字段契约：`state=executed`、`result=pass`、`run_valid=true`、`stale=false`、`formal_evidence=true`；planned、失败、无结论、阻塞、无效或 stale 均不得放行。

## 2. 发布状态机与不可跳跃性

发布顺序固定为：

**G6 通过 → REL-01 生产等价与入场批准 → 逐 cohort、逐 batch 执行及观察 → REL-02 受控放量闭环 → REL-03 GA 决策包与五类授权签署 → GA。**

- G6 只证明最终 RC 具备既有功能、恢复、真实应用、性能和运维证据，使其可以申请生产入场；**G6 不等于 GA，也不自动授权生产写流量或扩大放量**。
- G6 通过后、REL-01 前必须完成第 5.1 节的独立同 RC `production-equivalence-rehearsal` 并取得有效独立接受；这是 REL-01 的硬前置而非新增 Gate，不改变上述发布顺序。没有该合格执行记录，REL-01 不得 admitted。
- REL-01 只授权已批准的首个受控批次；REL-02 只证明已批准范围全部完成受控放量；REL-03 只有五类授权全部签署同一决策根后才形成 GA。
- 每批只允许 `planned → admitted → deploying → observing → passed`。任一步可进入 `paused`、`blocked`、`failed` 或 `rolling-back`；回退后进入 `rolled-back`，但历史失败和原批次结论不得改写为通过。
- 未完成当前批观察、样本不足、检查无结论、签署不全或上一批未通过，均不得启动下一批。并行批次及其依赖只有在 M0 冻结的放量策略明确允许且获签时才可执行。
- 任意源码、制品、配置、格式、协议、环境或目标范围变化，先执行 006 影响分析和 005 分阶段失效规则；不得以 REL 记录绕过受影响 Gate。形成新 RC 时必须建立新 manifest，使旧 rehearsal 失效并按第 5.1 节建立全新执行/证据/独立接受链，再建立新的 REL 决策链。

## 3. 同一 RC 生产等价 manifest

### 3.1 manifest 的不可变绑定

每个 RC 只有一份版本化 `production-equivalence-manifest` 根；目标差异作为具名 cohort 附件追加，不得改写已签署根。附件各自具有 digest 和签署，REL-01/02/03 分别绑定当时适用的根与附件全集。manifest 至少包含以下字段，实际值来自受控构建、E 证据和生产预留系统，不得手填虚构 digest 或占位 URI。

| 字段组 | 必须绑定的实际内容 |
| --- | --- |
| RC 身份 | `rc_id`、源码提交/树 digest、依赖锁、构建 ID、可复现构建及 provenance 根 |
| 软件制品 | 内核模块/对象、用户态工具、安装/升级/回退包、配置 schema 和默认安全配置的逐项 digest 与签名引用 |
| 供应链 | SBOM、来源、构建环境、签名身份、验签公钥/信任锚版本及依赖漏洞 triage 根；仅保存凭据托管引用，不保存秘密 |
| 数据语义 | 磁盘格式/feature、WAL/checkpoint、快照/引用/pin、备份链、配置和迁移版本，以及读写兼容矩阵 |
| 受测环境 | 005/006 环境 manifest、内核/config、固件、设备与拓扑、挂载参数、Direct/Buffered 和默认安全能力 |
| 生产目标 | 每个 cohort 的主机/设备/内核/固件/拓扑、挂载与配置、工作负载、容量/水位、S 档及第二故障域附件 |
| 验收绑定 | E01—E27 证据根、G0—G6 exit-review、最终 `verify`、双向追踪根、P-BASE 与性能协议版本 |
| 发布操作 | 安装/迁移/验签工具、监控/告警/审计策略、runbook、软件回退与数据恢复包及其版本 |
| 范围与变更 | 已验证/未验证范围、真实/参考 agent 边界、change/FIX/stale/supersedes 链、残余风险及限制 |
| 放量策略 | cohort/batch/观察/最小样本冻结版本、签署策略及 P-*/REL 记录 schema；各签署记录反向引用本 manifest 根，不作为生成该根的前置 |

### 3.2 等价判定而非“相似”声明

1. 生产安装的每个软件 digest 必须与受测 RC 完全一致；禁止现场重编译、替换“等价”包、关闭 WAL/checksum/默认安全或更改签名后来沿用原证据。
2. 生产环境不必伪造为受测主机逐位相同，但每项目标差异必须映射到已批准的环境等价条件、工作负载覆盖和安全能力；超出已验证包络即为阻塞或范围变更。
3. 数据格式、feature、挂载语义、迁移方向、备份/恢复链和应用协议必须兼容；仅软件包版本相同不证明数据可回退。
4. S0/S1/S2、性能 case、容量压力、RPO/RTO 和业务 readiness 均沿用 M0 冻结定义。生产 cohort 未覆盖已声明范围时，不得宣称完整 GA。
5. 独立 QA、发布、生产运维及每一受影响领域角色对 manifest 根和差异附件签署；执行者不得自行宣布等价。散列不符、签名无效、环境漂移未解释或证据 stale 均使入场失败。

## 4. 待真实签署的受控放量输入

以下字段是 T02/E02 的强制协议输入，并由 T04/E04 最终批准。此处只定义字段和责任，**不预填任何实际值**；获授权角色未给出可执行值并签署前，相应入场或 Gate 保持阻塞。

| 字段组 | 必须冻结并签署的真实输入 | 签署责任 |
| --- | --- | --- |
| cohort 定义 | `cohort_id`、真实应用/工作负载、资产受控引用、选择/排除条件、数据分类、依赖、已验证包络和影响范围 | 原业务 sponsor、真实应用负责人、生产运维、独立 QA |
| 批次划分 | `batch_id`、cohort 归属、目标成员、先后顺序/允许并行关系、每批目标数量及占所属 cohort 的实测比例口径 | 发布负责人、生产运维、真实应用负责人、独立 QA |
| 放量步进 | 各 cohort 的批次数量、每批规模/比例、扩批条件、允许的最大并发批次和不得合并的隔离边界 | 原业务 sponsor、发布负责人、生产运维、安全、独立 QA |
| 日程与资源 | 实际 UTC 计划窗口、变更/冻结窗口、执行/复核 UID、on-call 班次、独占资源、评审与恢复缓冲 | 资源负责人、生产运维、发布负责人及实际人员 |
| 观察窗口 | 每批观察起算事件、最短稳态观察时长、覆盖的业务周期/峰值、无流量处理、延长/中止规则和结束条件 | 真实应用负责人、生产运维、独立 QA、性能角色 |
| 最小样本 | 每批最小目标数、有效批次数、独立 cohort 数、应用操作/同步/恢复样本分母及每 case 最小有效样本；无效样本处理 | 独立 QA、性能、正确性、真实应用负责人 |
| 通过门槛 | 正确性、持久性、readiness、告警、审计、资源、吞吐/p99、暂停/饥饿、备份新鲜度及每类业务 SLO 的冻结阈值 | 对应领域负责人、独立 QA、原业务 sponsor、生产运维 |
| 恢复目标 | 按崩溃/盘损/逻辑损坏/回滚/备份链分类的 RPO，以及从业务故障总起点到真实应用 readiness 的总 RTO | 原业务 sponsor、真实应用负责人、灾难恢复、生产运维 |
| 暂停/回退 | 触发指标和阈值、决定人/代理人、最大决策等待、隔离/停写条件、软件与数据回退选择树和恢复批准人 | 生产运维、实际 on-call、安全、灾难恢复、发布负责人 |
| GA 范围 | 必须完成的 cohort/批次全集、允许和禁止场景、真实/参考范围、残余风险期限及发布名称 | 原业务 sponsor、独立 QA、发布负责人及全部受影响领域角色 |

凡属 005 的 RAFS/ext4 正式配对性能判定，逐 case 使用中位数、双侧 95% CI 和至少 7 个有效独立轮；M0 必须在执行前冻结 `N>=10000` 次 paired bootstrap（可冻结更多），执行后不得降低重采样次数或操纵统计口径。CI 跨门槛即为无结论且阻塞。无等价 ext4 的快照专项只判 M0 绝对门禁，不虚构比值。上述最小样本字段不得降低该统计下限，也不得把同轮切片或 bootstrap 重采样算作独立轮。

## 5. P-* 生产入场检查

所有检查须绑定同一 manifest 根，保存执行者、独立接受者、UTC、证据 URI@digest、结论和异议。任何一项非通过均不得签署 REL-01。

| 编号 | 入场检查及最低通过条件 |
| --- | --- |
| P-RC | 源码、全部软件制品、SBOM/provenance、签名和安装包与最终受测 RC 逐项一致，干净环境验签及安装预检通过 |
| P-GATE | G0—G6 依序通过且签署完整；E01—E27 均满足 `state=executed`、`result=pass`、`run_valid=true`、`stale=false`、`formal_evidence=true`，无开放 FIX、阻塞异议、失败、无结论或 stale |
| P-MANIFEST | 第 3 节 manifest 完整，受测与生产差异逐项判定，目标环境和工作负载未超已批准包络 |
| P-PLAN | 第 4 节所有适用真实输入已冻结并签署，cohort/batch 可机读、无孤儿目标、无未批准比例/窗口/样本/阈值 |
| P-DATA | 数据格式/feature、挂载、迁移、pin/lease/fencing、备份 lineage 和目标身份兼容；迁移演练及后校验通过 |
| P-RECOVERY | 完整第二故障域、具体恢复点、应用一致性、完整 fsck/数据核对/readiness 及逐次 RPO/RTO 证据有效 |
| P-ROLLBACK | 具体旧签名软件制品与兼容数据路径可用；数据恢复路径另行验证，失败决策树和保全原始证据步骤可执行 |
| P-OPS | 实际 on-call、监控、dead-man、告警实送达/升级、RBAC、独立追加审计、容量和 runbook 演练通过 |
| P-OBSERVE | 每批指标、日志、trace、业务/durable oracle、样本分母、观察计时、遥测缺失判阻塞及独立复算入口可用 |
| P-AUTH | 原业务 sponsor、真实应用负责人、独立 QA、生产运维、安全、灾难恢复和发布负责人批准首个受控批次 |

P-* 不取代 005 的 M4 `P-*` 子检查；同名环境、基线或数据概念仍须分别满足其原阶段要求。任何 P-* 复验都不能把 `formal_evidence=false` 的探索结果转为正式证据。

### 5.1 独立同 RC 生产等价 rehearsal 执行记录

REL-01 必须另有一份独立的 `production-equivalence-rehearsal` 执行记录，作为强制输入和硬前置；它独立于静态 manifest、P-* 计划/模板和 G6 exit-review，但不替代任何 P-*、G0—G6 或 E01—E27 证据。本小节只定义 planned 记录的 schema 与验收规则；当前没有 rehearsal 实例、执行结果或签署，下列资格值是实际记录的通过条件，不是对当前状态的声明。rehearsal 不是首个受控批次，不授权生产写流量或放量，也不替代第 6 节任何批次执行和观察。

一份用于支持 REL-01 的实际记录必须使用受控系统产生的真实值，绑定同一最终受测 RC、同一 manifest 根及适用 cohort 附件，并至少包含：

| 字段组 | 必填身份、绑定与验收字段 |
| --- | --- |
| 记录与运行身份 | 唯一 `rehearsal_id`、`run_id`、`rehearsal_record_digest`、`rc_id`、`manifest_root_digest`、适用 `cohort_attachment_digests`、rehearsal 目标/环境 digest、执行者 UID、UTC 开始/结束和协议/schema 版本 |
| 正式资格 | 用于接受的记录及其每个必需执行项均满足 `state=executed`、`result=pass`、`run_valid=true`、`stale=false`、`formal_evidence=true`；planned、部分执行、失败、无结论、无效或 stale 均不合格，失败记录仍须按原结果保留 |
| 精确 RC 绑定 | `source_commit`、`source_tree_digest`、`dependency_lock_digest`、build/provenance 根、覆盖最终 RC 全部二进制/软件制品（含内核模块/对象、用户态工具及安装/升级/回退包）的 `binary_digests`、`sbom_digest`、`signature_digests`、签名身份/信任锚版本及 `tested_rc_evidence_root_digest`；逐项与最终受测 RC 和 REL-01 manifest 精确一致，不接受“等价版本”或重新打包 |
| rehearsal 证据根 | 不可变 `evidence_root_digest`，覆盖执行元数据、全部 P-* 和场景结果、环境差异、原始日志索引、完整日志及异常/排除项；每项另有 URI@digest，可双向追踪到 `run_id` 和 manifest 根，独立接受页反向绑定该根 |
| 完整日志 | `log_root_digest`、`log_completeness_manifest_digest`、逐检查/场景日志 URI@digest 和起止序号；保存从启动到退出的完整、未截断原始 stdout/stderr、命令/请求与响应、事件/审计/trace/遥测、错误及重试，不得以摘要、head/tail 摘录、截图或易变控制台链接代替 |
| 独立接受 | `reviewer_uid`、`reviewer_decision=accept`、UTC、所接受的 `rehearsal_id`、`rehearsal_record_digest`、RC/manifest 绑定、`evidence_root_digest` 与 `log_root_digest` 的签署；独立 reviewer 不得是执行者或实现者，须独立复算 digest、验签、核对覆盖和日志完整性，不得由执行者自接受 |
| 阻塞闭环 | `unresolved_blockers=[]`、`open_fix=[]`、`unresolved_objections=[]`，且无未处置失败、无结论、无效、排除或 stale；所有历史异常均保留，关闭项须链接 FIX、复验和原异议，不得删除或改写 |

执行覆盖必须落在上述证据根中，不能只填汇总结论：

1. `p_check_results` 逐项包含已计划的 **P-RC、P-GATE、P-MANIFEST、P-PLAN、P-DATA、P-RECOVERY、P-ROLLBACK、P-OPS、P-OBSERVE、P-AUTH** 全集，每项实际执行/核验、独立复核并满足正式资格；不得遗漏、合并成单一通过或用静态勾选代替。
2. `scenario_results` 覆盖第 3—7 节和已签计划中全部适用的实际部署/验签/安装、quiesce/drain、迁移/挂载、真实读写与持久性、数据/元数据核对、必要完整 fsck、性能/容量、后台活性、监控/告警实送达/升级、审计/RBAC、暂停与证据保全场景；必须在批准的 rehearsal 目标上真实执行，桌面推演、dry-run 或仅检查配置不算执行。
3. 按既有协议实际执行并分别判定适用的完整第二故障域恢复（具体恢复点、异故障域身份/fencing、应用一致性、完整核对、真实应用 readiness、逐次分类 RPO/总 RTO）、真实应用业务操作及 business/durable oracle、从具体旧签名版本升级、软件回退和独立的数据恢复路径。仅当既有协议明确允许不适用时，才可记录具名范围、理由和受影响角色签署；不得以 `not_applicable` 规避强制检查。
4. 每个检查/场景保存实际操作、目标、输入、前后状态/digest、结果、UTC、日志范围和独立结论；所有失败、无结论、中止、无效及排除均进入第 7 节闭环。记录完成前由独立 reviewer 对完整证据根作覆盖复算和最终 `verify`，不能先接受后补日志。

静态 manifest、P-* 计划/模板/空白或静态勾选记录、CI 成功或 G6 单独通过均不能替代此独立执行记录；把上述材料换名汇总、事后补一个 `rehearsal_id` 或仅链接其他证据也不构成 rehearsal。即使 CI 全绿且 G6 已通过，缺少合格记录、绑定不一致、覆盖缺失、日志截断、独立接受缺失或存在未解决 blocker，REL-01 仍必须保持 `blocked`，不得 admitted 或签署。

形成新 RC 时，无论变化来自源码、依赖锁、二进制、SBOM 或签名，旧 rehearsal 立即标为 `stale=true` 并失去 REL-01 资格；不得改绑 digest、复用旧运行/日志/独立接受或只补差异。必须以新的 `rehearsal_id` 和 `run_id` 对新 manifest 根重新执行全部 planned P-* 与适用实际场景，建立新的完整 evidence/log 根和独立接受，并保留 `supersedes` 审计链；随后才能重新申请 REL-01。

## 6. 每批执行、观察与扩批检查

### 6.1 批前

- [ ] 核对 `rc_id`、manifest 根、rehearsal `run_id`/`evidence_root_digest`、cohort/batch ID、目标成员和批准窗口；实际目标不得超出签署集合，rehearsal 已 stale 或与当前 RC 不符时不得入场。
- [ ] 重验受影响 P-*、上游 Gate、证据 stale 链和开放 FIX；上一批未正式通过时不得入场。
- [ ] 验证旧签名软件、兼容数据回退/恢复路径、第二故障域、恢复点和证据保全空间仍可用。
- [ ] 确认监控、告警实送达、审计、on-call、业务/durable oracle、样本采集及暂停通道正常。
- [ ] 记录批前容量/水位、S 档、快照/pin/GC/scrub/备份状态、应用版本和基线健康，不以后台初始化污染观察。

### 6.2 部署与迁移

- [ ] 先验签再安装，逐项核对实际生效的制品、内核/config、格式/feature、mount 和默认安全设置；禁止静默回退或现场换包。
- [ ] 按批准顺序执行 quiesce/drain、迁移、挂载、恢复和应用启动；记录每一步原请求、结果、持久化代次和错误，不把超时或未知结果报成功。
- [ ] 在真实应用 readiness、数据/元数据校验和必要完整 fsck 通过前，不开正式写流量；失败按第 7 节停写、隔离和选择回退路径。
- [ ] 所有迁移和回退动作具备操作 ID、前后摘要、谱系和审计；不可中断动作的安全状态按既有契约处理，不强制伪造可逆性。

### 6.3 观察期与逐批判定

观察从该批全部目标部署完成、迁移结束且真实应用 readiness 通过后起算；部署、预热和无效采集时间不得藏入或冒充稳态观察。遥测缺口、无有效业务流量或样本不足按冻结规则标无效/无结论并阻塞，不得直接通过。

| 检查域 | 每批必须保存并独立复核的内容 |
| --- | --- |
| 正确性/持久性 | 数据与 manifest 对账、durable oracle、未知提交、WAL/恢复、错误/只读/fence、必要完整 fsck 及应用不变量 |
| 内核/设备 | panic/oops、sanitizer 适用报告、I/O 错误、超时/hang、设备 epoch、迟到写、容量与盘健康 |
| 应用/性能 | 真实业务 readiness、事务与引用一致性、逐 case 吞吐/IOPS/p99、暂停、错误和预声明 SLO；不跨 case 平均抵消 |
| 后台活性 | create/delete/pin/unpin、history/mount/export、GC、scrub、配额/pending delete 与备份并发下的进展、饥饿和最终回收 |
| 运维/安全 | RBAC、审计完整性、告警发送/接收/确认/升级、dead-man、on-call 响应和未授权变更 |
| 恢复能力 | 备份链/恢复点新鲜度、第二故障域可用性、软件回退与数据恢复就绪状态，以及适用演练的分类 RPO/总 RTO |
| 样本/证据 | 计划与有效分母、独立轮、全部无效/排除项及理由、原始日志、环境差异、运行记录、批次通过所需五字段（`state=executed`、`result=pass`、`run_valid=true`、`stale=false`、`formal_evidence=true`）和签署根 |

- 每个 case、cohort 和 batch 分别判定；任何强制检查失败、明确性能失败、无结论或证据无效均不得由其他批次、均值或后续成功抵消。
- 性能统一执行 005：RAFS/ext4 配对 case 以中位数与双侧 95% CI、至少 7 个有效独立轮判定；M0 必须在执行前冻结 `N>=10000` 次 paired bootstrap（可冻结更多），执行后不得降低重采样次数或操纵统计口径。CI 跨门槛既是无结论也是发布阻塞，必须调查、FIX 和按规则重跑。无等价 ext4 的专项只判 M0 绝对门禁，不虚构配对结果。
- 批末由执行者提交原始结果，独立 QA 复算，真实应用负责人、生产运维/on-call 和受影响领域角色签署。只有所有门槛满足、最小样本达到且该批全部必需正式证据均满足 `state=executed`、`result=pass`、`run_valid=true`、`stale=false`、`formal_evidence=true`，该批才可标 `passed`。
- 扩批前重新核对下一批 P-* 和依赖；不得因上一批通过而省略下一批检查、观察或签署。

## 7. 暂停、FIX、stale 与恢复入场

### 7.1 暂停和即时安全处置

出现以下任一情况立即停止扩批；涉及数据安全、持久性、错误设备/身份或失控迁移时，按已签 runbook 停写、fence、隔离或卸载，不等待例行发布会议：

- 数据损坏、持久性违约、静默错误、panic/oops、未知提交、错误 RW、readiness 或强制正确性检查失败；
- 任一冻结 SLO、分类 RPO/总 RTO、性能门槛或安全/审计要求被违反，或者性能 CI 跨门槛形成无结论；
- 制品/digest/签名/配置漂移、未授权目标或范围变化、上游证据 stale、P-* 失效；
- 备份/第二故障域/回退路径不可用，监控、审计、dead-man、告警送达或 on-call 能力中断；
- 样本、遥测或原始证据不足，无法区分通过、失败和无结论。

暂停只停止新部署和扩批，不自动等价于安全回退；是否停写、软件回退或数据恢复必须由故障类型和签署决策树决定。不得为保持可用率而继续写入未知状态，也不得破坏性清理现场。

### 7.2 失败到重新入场的闭环

1. 原样保留失败、无结论、中止、无效、排除和回退证据，登记受影响 cohort/batch、manifest、run、case、应用和 Gate。
2. 在当前阶段新增 `FIX-Mx-序号`，保留负责人角色、依赖、交付物、验证方法、证据链接、状态六字段；关联根因、修复、复验和原异议，不能用残余风险接受强制失败。
3. 按 006 影响表标记旧证据 `stale=true`、记录 `change_id/supersedes`，按 005 重跑受影响性能全集；stale 项不得继续支持任何 T/E/Gate/REL。
4. 修复复验、原 FIX 关闭及受影响 Gate 重新通过前不得前进。代码或制品变化形成新 RC 时，重新构建 manifest、执行适用 G0—G6 回归，将旧 rehearsal 标为 `stale=true`，按第 5.1 节完整重跑并取得新的独立接受，再重走 REL-01；旧 rehearsal 及其接受不得跨 RC 沿用。
5. 恢复放量须重新签署受影响 P-*、批次批准和观察计划；原批次的 `passed` 不得由新运行覆盖，新批次以新 ID 建立证据链。

## 8. REL-01 / REL-02 / REL-03 发布记录

### REL-01：生产等价与入场批准

- 输入：同一 RC manifest 根、全部 P-* 通过记录、真实签署的放量策略、G0—G6 与 E01—E27 闭环、首批准单，以及第 5.1 节合格且经独立接受的同 RC `production-equivalence-rehearsal` 执行记录和其完整 evidence/log 根；最后一项是不可缺少的硬前置。
- 判定：所有字段可解析且非占位，签署角色完整，无 stale/失败/无结论/开放 FIX；rehearsal 的记录及每个必需执行项均须满足 `state=executed`、`result=pass`、`run_valid=true`、`stale=false`、`formal_evidence=true`，并满足精确 RC/manifest 绑定、全部 P-* 和适用实际场景覆盖、完整未截断日志、独立接受及零未解决 blocker。缺少 rehearsal 记录，或其资格/绑定/覆盖/日志/接受/阻塞闭环任一不合格，REL-01 均只能为 `blocked`，不得 admitted、签署或授权首批；其他任何输入也不得豁免此前置。
- 输出：仅在上述硬前置及其余输入全部通过后，形成绑定 manifest 根和 rehearsal evidence 根的 `rel-01 admission-review` 及首批 ID。它只批准首批，不证明后续批次、全量放量或 GA。

### REL-02：受控放量闭环

- 输入：已批准 cohort/batch 全集、每批原始部署/观察/扩批记录、最小样本复算、所有暂停/FIX/stale/回退及恢复入场链。
- 判定：所有强制批次独立通过，无 planned 到期项、遗漏 cohort、未解释排除或开放阻塞；全部必需正式证据均满足 `state=executed`、`result=pass`、`run_valid=true`、`stale=false`、`formal_evidence=true`，最终 `verify` 证明 run/artifact/result/valid/stale 和签署双向闭环。
- 输出：绑定同一 RC 的 `rel-02 controlled-rollout-report`，逐 cohort 声明实际范围、限制和残余风险。它不是 GA，未完成全部批准范围不得标完整放量。

### REL-03：GA 决策与授权

- 输入：REL-01/02、同一 RC 最终 manifest/verify、软件回退和数据恢复证据、已验证范围/禁用场景、发布说明、升级/恢复 runbook、风险接受及第 10 节 GA 签署页。
- 判定：五类授权均对同一 `ga_decision_digest` 明确签署 `approve`；REL-01/02、软件回退和数据恢复等全部必需正式证据均须满足 `state=executed`、`result=pass`、`run_valid=true`、`stale=false`、`formal_evidence=true`；缺席、拒绝、有条件通过、签错散列、范围未覆盖或独立角色冲突均保持 release not ready。
- 输出：批准时形成 `rel-03 ga-authorization`；拒绝或暂停时保留原决定和原因。后续相关变化按第 7 节失效，原 GA 不自动继承到新 RC 或扩大范围。

## 9. 软件回退与数据回退必须分别决策

| 维度 | 软件回退 | 数据回退 / 恢复 |
| --- | --- | --- |
| 目的 | 恢复到具体旧签名二进制、工具及兼容配置 | 将命名空间、数据、元数据和应用状态恢复到经批准的一致点或新故障域 |
| 能解决 | 已证明由软件引入且旧软件可安全处理现有数据的故障 | 逻辑损坏、错误提交/迁移、盘损或需要选择历史恢复点的故障 |
| 不能保证 | 不撤销新格式迁移、已提交业务写或数据损坏，不等同于备份恢复 | 单独恢复数据不能修复不兼容或有缺陷的软件，也不能伪造恢复点后的写入已保留 |
| 前置检查 | 旧制品 digest/签名、格式/feature/mount 兼容、在途写 fencing、迁移可逆性和回退后验证范围 | 恢复点与 lineage、分类 RPO、完整第二故障域、身份/epoch、应用一致性、恢复后写入冲突和总 RTO 起点 |
| 执行边界 | quiesce/drain、停写/卸载、验签安装旧制品；不兼容时禁止强挂或降级格式，转数据恢复决策 | 保全源证据、停止旧写者/fence、在隔离目标恢复、原子发布；不得把同盘快照冒充异盘恢复 |
| 完成验证 | 只读预检、适用完整 fsck/scrub、数据核对、重挂、真实应用 readiness 和回归；签署具体旧版本结果 | 完整结构/数据/应用不变量检查、恢复点后差异对账、真实应用 readiness、逐次 RPO/RTO 和业务/恢复负责人签署 |

- 回退包名变化、进程重启或挂载成功都不是恢复完成。软件回退与数据回退可以按决策树组合，但两项证据、批准和结论必须分开。
- 对不可逆向的数据迁移，不得以“可回退软件”宣告可回退发布；P-ROLLBACK 必须阻塞，直至存在经实测的兼容或恢复路径。
- 回退后原 RC 的 REL-02/REL-03 不得继续扩量；重新入场按第 7 节处理，所有旧证据保留审计。

## 10. GA 五类授权签署

五类是最小分类，类内列出的角色均不可缺少；不得以“一类一票”减少独立 QA、真实应用、on-call、安全、灾难恢复、供应链或其他适用领域签署。所有签署包含实际 UID、角色、UTC、决定、范围、异议/处置及相同 `ga_decision_digest`。

| 类别 | 不可缺少的授权角色 | 签署确认的重点 |
| --- | --- | --- |
| 业务与应用授权 | 原业务 sponsor、每一真实应用负责人 | 业务收益与影响范围、真实负载/readiness、RPO/RTO、已知限制及数据恢复点选择 |
| 独立质量授权 | 独立 QA、独立性能及证据验证角色 | 全部必需正式证据均满足 `state=executed`、`result=pass`、`run_valid=true`、`stale=false`、`formal_evidence=true`，独立复算、样本/CI、全量追踪、无开放失败/FIX/stale，且未由实现者代签 |
| 技术与供应链授权 | 首席架构师、内核/文件系统、正确性、可靠性/恢复、快照、性能及供应链适用角色 | 同一 RC、格式/数据兼容、全量技术证据、SBOM/provenance/签名和残余技术风险 |
| 生产运行与安全授权 | 生产运维、实际值班 on-call、灾难恢复、安全角色 | 告警/审计/on-call、第二故障域、软件回退和数据恢复分别可用，安全与运营限制可执行 |
| 发布治理授权 | 发布负责人 | REL-01/02/03 顺序、批准范围、发布名称/说明、日程与变更窗口、回退决策及签署完整性 |

只有五类全部批准才可将发布状态改为 GA；G6、REL-01、REL-02、单一 sponsor 或发布负责人均不能单独授权 GA。范围削减只能依 006 形成重命名受限发布，原完整 GA 不得沿用。

## 11. 追踪、审计与完成定义

- E02 计划矩阵新增本文各节的 `design_refs`，把 cohort/batch/P-*/production-equivalence-rehearsal/REL/GA 的设计与职责映射到既有 T02/T04、T24—T27 及适用 E02/E04/E24—E27；不得创建虚构 T28、E28 或用 rehearsal/REL 替代原证据，也不得把 G6 后的生产运行回填成先前 E27 已通过的依据。
- E04 保存本文批准版本、schema/策略根和签署清单。未来生产运行及 rehearsal 记录保持 `planned`，不要求在 G0 伪造运行制品、日志或接受签署；一旦执行，必须记录 run/artifact/result/valid/stale、manifest/cohort/batch 和签署根，rehearsal 另须满足第 5.1 节完整绑定、覆盖、日志和独立接受要求。
- 每批、每次暂停/回退及每个 REL 决定均追加保存，不覆盖历史；机器可读的 `supersedes` 只表示替代关系，不删除失败记录。
- GA 的完成定义是：G0—G6 已依序通过、REL-01/02 有效（REL-01 含同 RC 合格 rehearsal 硬前置）、全部批准 cohort/batch 观察和样本闭环、软件与数据回退结论分别有效、REL-03 五类授权完整，最终 RC 全部必需正式证据均满足 `state=executed`、`result=pass`、`run_valid=true`、`stale=false`、`formal_evidence=true`，且最终 `verify` 通过。
- 当前没有任何上述实际签署或运行输入；本文件的存在不推进 T/E/Gate，不表示 release ready，也不解除 G0 blocked。
