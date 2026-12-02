# 006：跨领域交付保障契约

> **状态：规划草案/G0待评审**
> **适用范围：** M0—M6、全部交付制品、测试与恢复环境、参考及真实 agent、发布与运维交接。
> **结果声明：** 本文只建立可验证的交付条件，不预先保证任何实测结果，也不表示 G0、GA 或任何任务已经通过。当前基线保持 T/E 0/27、G 0/7、release not ready、G0 blocked。

## 1. 权威边界与基线链接

本文件经 T04/G0 接受后，是跨领域交付保障的权威契约；任务编号、阶段含义和证据槽位仍以 [README](README.md)、[TODO](TODO.md) 为基线，不另设 Gate，不改写 WAL、COW 或恢复算法。

- 需求与量化契约：[001](001-requirements-and-contracts.md)；原生路径、格式与持久化设计：[002](002-architecture-and-journal.md)。
- 韧性与恢复：[003](003-resilience-and-recovery.md)；快照、时间旅行与回滚：[004](004-snapshot-and-time-travel.md)。
- 性能、三档重测与发布候选：[005](005-performance-and-release.md)；同一 RC 生产等价、受控放量与 GA：[007](007-production-equivalence-and-rollout.md)（由 T02 冻结、T04 批准）；证据目录及登记状态：[evidence](evidence/README.md)。
- 适用决策：[ADR-001 原生路径](adr/001-linux-native-and-fuse.md)、[ADR-002 格式/WAL](adr/002-on-disk-format-and-wal.md)、[ADR-003 韧性](adr/003-resilience-and-recovery.md)。
- 适用决策：[ADR-004 快照](adr/004-cow-snapshot-lifecycle.md)、[ADR-005 回滚](adr/005-time-travel-and-rollback.md)、[ADR-006 性能/发布](adr/006-performance-and-release-gates.md)。

领域计划继续拥有算法和专项阈值；本契约拥有资源、独立性、追踪、证据可信度、供应链、运维交接和签署规则。007 拥有 G6 后的生产等价 manifest、P-* 生产入场、受控 cohort/批次、REL-01/02/03 与 GA 五类授权，但不新增或替代 Gate。发现冲突时不得选用较宽松口径，必须登记阻塞异议，经 T04 影响分析、适用 ADR 修订和原签署角色重审后才能执行。

### 1.1 不可预先承诺的结果与范围变更

1. Linux 原生性能、持久性、崩溃/损坏恢复、第二故障域恢复和真实 agent，均须相应 E 证据达到“运行有效、结论通过、阻塞关闭”；设计评审、代码合并、参考结果或计划文本不能替代。
2. 范围变更单必须含 `change_id`、原/新需求、业务理由、受影响 T/E/Gate、证据失效集、资源与日历差异、受限能力、回退方案及新发布名称。
3. 范围变化必须由**原业务 sponsor、独立 QA、运维及每一受影响领域负责人**签署；仅新 sponsor、实现者或发布经理同意无效。
4. 削弱原生路径、五类核心负载或 Direct、默认安全配置、异盘备份/恢复、真实 agent 任一项，立即使原 GA/G6 结论及继承它的发布建议失效。
5. 前项只能以明确的新名称做“受限发布”，重新标明未验证能力和禁用场景；不得沿用原 GA/G6 名称、原目标已交付表述或原证据作完整能力宣传。
6. 非削弱性变更也须重验受影响门禁；任何变更均不得把强制项改标可选/N/A 来取得通过率。
7. Gate 只能按 G0→G1→G2→G3→G4→G5→G6 依序通过，不得跳跃或合并；E02 预基线协议签署必须先于 T03 首个正式基线轮次。005 第 8 节 A 阶段探索运行和早期探针标 `formal_evidence=false`，不得推进任何 T/E/Gate，但失败仍须 FIX、复验及 stale 闭环。
8. 支持 Gate 的正式证据须标 `formal_evidence=true`，同时满足 `state=executed`、`result=pass`、`run_valid=true`、`stale=false` 四条件并签署完整；缺一即不支持退出。
9. G6 通过不等于 GA，只取得 007 生产入场申请资格；GA 必须完成同一 RC 的 REL-01/02、受控放量和 REL-03 五类授权，且这些未来运行不反向成为 G6 前置。

## 2. G0 资源落实附件（R01—R12）

E02 建立受控 `g0-resource-appendix`，E04 附最终确认版本和根散列；以下是必填记录而非已落实事实。R01/R02 是 M0 对应任务入口条件，R01—R12 全部签署是 G0 出口条件，空缺、`TBD/TBC` 或无权签署均阻塞。

| 记录 | 必填字段 | 可检查的落实证据 |
| --- | --- | --- |
| R01 M0 人员 | T01—T04 每项实际执行/复核人姓名、内部唯一 UID、角色、所属团队、投入比例、起止日、利益冲突 | 人员系统可解析 UID、本人及资源负责人签署；不得只写角色或团队名 |
| R02 M0 独占盘 | 主机/盘内部 ID、序列号脱敏映射、控制器、容量、固件、独占窗口、数据清除授权、责任人 | 资产预留单与排他锁；E03 实测 ID 必须匹配，不得共享业务盘或受后台任务干扰 |
| R03 角色投入 | G0—G6 各角色人周、日历投入百分比、阶段峰值、已承诺工作、缺口 | 各资源经理逐阶段签署；总和、峰值与日历可复算，不接受“按需支持” |
| R04 独立评审容量 | 每 Gate 独立评审人 UID、可用小时、评审窗口、代理人 UID/能力/冲突、交接时限 | 主审与代理均有容量预留；代理不是被审交付实现者，缺席不能转为默认同意 |
| R05 日历/关键路径 | G0—G6 计划起止、评审/修复窗口、前后依赖、关键路径、浮动时间、里程碑负责人 | 可机读日历能逐边追溯 T 依赖；关键路径为零浮动并有资源负责人 |
| R06 外部依赖 | 应用、内核/工具、机房、设备、密钥托管等提供方、接口版本、需要日、最迟交付日、升级对象 | 提供方确认单；最迟日早于首次需要日并含验收余量，逾期触发第 5 节升级 |
| R07 性能缓冲 | G4 首轮/复跑、G5 与 G6 的 S0/S1/S2 全量重测、失败修复后再测的独立机时和日历 | 缓冲分列，不得埋入测试时长或挪用普通回归；预留覆盖 005 的全部重跑规则 |
| R08 机时估算 | 每阶段/档位的 case、轮次、单轮时长、准备/校验时长、两侧、并发主机数、复跑系数 | 使用第 2.1 节公式，逐行保留单位、输入来源和总计，资源单能反查 case_id |
| R09 盘寿命 | 每轮物理写字节、mkfs/老化/故障/恢复写入、两侧与三档放大、当前耐久度、最小剩余寿命 | SMART/厂商额定值与预算快照；预计消耗加缓冲不超过可用寿命，超限须增盘并重排期 |
| R10 证据容量 | 原始日志、trace、镜像、core、性能样本、构建制品的单轮大小、保留期、副本数、增长率 | 主存储、不可变副本和备份分别预留容量 ID；含失效重跑与不可覆盖余量 |
| R11 原生崩溃环境 | 独占物理主机/盘 ID、内核/config、硬 reset/掉电能力、带外控制台 ID、日志采集与安全授权 | 实测 reset 和带外日志可取；控制台不依赖受测根盘，故障注入不得误指业务盘 |
| R12 第二故障域 | 独立介质、控制器、供电、主机、机房、网络、凭据托管引用、容量、责任人 UID、最迟可用日 | G0 有约束力预留单逐项证明故障域独立；G6 由 E24/E25 实测，纸面预留不等于恢复通过 |

007 的受控放量与 GA 不新增资源类别：R03/R04 须包含生产批次、观察、独立评审和五类 GA 授权的真实人员与容量，R05 纳入 cohort/批次/REL 关键路径，R07/R10/R11/R12 纳入扩批、复测、证据和回退/恢复余量。全部值待获授权角色实际签署；本文不预填比例、日程、时长或阈值，空缺仍阻塞 T04/G0。

### 2.1 容量算法与具名口径

- 机时统一按 `H=Σ(阶段 p × S档 s × case c：n_side(p)×round(p,s,c)×[run+prepare+verify]×(1+rerun_buffer))` 估算；比较运行 `n_side=2`，仅 E03 的 ext4 单侧基线可记 `1`，并须显式标注。
- S0/S1/S2 不得用一档乘系数代替逐档 case 清单；G4、G5、G6 分阶段汇总。并行只缩短墙钟时间，不减少机时、写入量或证据容量。
- 盘预算另按实际物理写放大和恢复读取求和，记录 TBW/DWPD 口径、当前磨损和最坏余量；证据/备份预算按原始量、不可变副本、异地副本及保留期复算。
- R10/R11/R12 须列出预留主机、存储、带外控制台和备份库内部 ID 及容量；共享资源必须有时段排他和故障域证明。
- 公开 [TODO](TODO.md) 继续只写角色；受控 E02 保存 M0 实际人员/资产映射和预基线承诺，E04 保存 G0 最终确认及变更链，从而同时满足公开最小披露与“具名可问责”。
- 受控附件只保存身份 UID 和密钥/凭据的托管引用，不保存密码、私钥、Token 或连接串；评审记录须能证明有权限者实际核验，而非公开敏感信息。

## 3. Gate 独立签署契约

| Gate / 证据 | 不可缺少的接受者（TODO 与本表取最严并集，均为相应制品根散列上的实名 UID 签署） |
| --- | --- |
| G0 / E01—E04 | 原业务 sponsor、资源负责人、独立 QA、首席架构师；以及正确性、性能、可靠性、恢复、安全、运维、供应链、发布角色 |
| G1 / E05—E08 | 独立 QA、独立内核/文件系统、格式、可靠性、安全、构建供应链评审者 |
| G2 / E09—E11 | 独立 QA、独立内核/文件系统、WAL、可靠性、恢复、安全、故障注入评审者 |
| G3 / E12—E14 | 独立 QA、独立内核/文件系统、可靠性、恢复、安全、生产运维评审者 |
| G4 / E15—E17 | 未执行该轮测试的独立性能评审者、独立 QA；正确性、发布、证据验证代表核对制品和证据有效性 |
| G5 / E18—E23 | 独立 QA、快照领域、可靠性、生产运维，以及 E23 的独立性能、证据验证评审者 |
| G6 / E24—E27 | 实际值班 on-call、安全、灾难恢复、真实应用负责人，以及独立 QA、原业务 sponsor、发布负责人、性能、供应链角色 |

- TODO 的 Gate 退出条件与本表逐项取并集；角色名称有差异时同时保留通用领域和具体专项签署，不得解释成二选一。007 的 GA 五类授权是 G6 之后的额外签署，不能替代本表任何接受者。
- 实现者可以提供证据和自评，但不能唯一接受自己的交付；关键变更的作者不能充当该变更的独立领域评审，QA 不得由被审任务执行者兼任。
- 每条签署包含身份 UID、角色、UTC 时间、决定、证据根散列、审阅范围、异议及处置链接；代理签署还须引用 R04 和利益冲突复核。
- 缺席、口头/聊天同意、只签文档标题、签署散列与受审制品不符、未处置的阻塞异议、无效运行或“有条件通过”均不通过。
- 异议关闭必须有修复提交、复验 run_id 和原异议人或其合格代理人确认；降低严重度、转为残余风险或更改范围不能代替处置。
- 各 Gate 的签署附在原证据 `exit-review.md`，不得用本文件新增“预 Gate”代替既有退出评审。

## 4. 动态风险与依赖登记

E02 建立机读 `risk-dependency-register`，M0 至少每周及每次 Gate 前复审；触发条件出现、关键路径变化或外部依赖逾期时须在一个工作日内升级，不等周会。

| 字段组 | 强制字段及检查口径 |
| --- | --- |
| 身份/关联 | `risk_id` 或 `dependency_id`、类型、描述、关联 requirement/test/fault/case/T/E、发现者与责任人 UID |
| 评估 | 严重度、可能性、可探测性、量化业务/安全/日历影响、触发指标与阈值、当前状态、首次/最近评审时间 |
| 处置 | 缓解动作、应急/回退、修复 TODO、待决定事项、`decision_due_utc`、实际决定与签署、完成证据散列 |
| 升级/路径 | `escalation_to` 的实际 UID/角色、升级时限与记录、受影响 Gate、`critical_path` 布尔值、浮动天数、被阻塞依赖 |
| 残余风险 | 影响边界、期限、监控、补救项与到期日、业务/运维接受签署、后续复验；无这些字段不得标“已接受” |

以下项目**不可作为残余风险接受**：现存或不可解释的数据损坏、持久性违约、未处置的内核高危安全问题、强制用例失败、性能无结论。它们必须修复并从受影响 Gate 重验；性能明确失败同样不能进入后续发布。

其他残余风险也必须由原业务 sponsor 与运维共同接受，并附独立 QA/受影响领域意见、量化影响、到期日和补救项；接受不免除任何强制 Gate，过期自动回到阻塞状态。

## 5. 机器可读双向追踪与变更失效

E02 保存 `trace.yaml`（或等价 JSON）及目录，E04 确认含 007 设计/签署/验证链接的 G0 计划链版本，E27 对 RC 的计划链与执行链做独立终审；007 后续 P-*/REL 运行另追加同一 RC 的生产执行链。单条需求—验证记录至少符合以下声明式 schema；`digest` 均为小写 SHA-256，URI 必须非空、非占位且可解析到实际受控制品。

```yaml
schema_version: da-trace/v1
record:
  requirement_id: {type: string, required: true, unique_per_verification: false}
  design_refs: {type: array, item: "document#section@digest", min_items: 1, required: true}
  adr_refs: {type: array, item: "adr-file#decision@digest", min_items: 0, required_when_applicable: true}
  verification:
    test_id: {type: string, required: true}
    fault_ids: {type: array, item: string, unique: true, required: true}
    case_ids: {type: array, item: string, unique: true, required: true}
    task_id: {type: string, pattern: "^T(0[1-9]|1[0-9]|2[0-7])$", required: true}
    evidence_id: {type: string, pattern: "^E(0[1-9]|1[0-9]|2[0-7])$", required: true}
  state: {enum: [planned, executed], required: true}
  run:
    run_id: {type: string, required_when: "state=executed", forbidden_when: "state=planned"}
    formal_evidence: {type: boolean, required_when: "state=executed", forbidden_when: "state=planned"}
    artifact_refs: {type: array, item: "uri@digest", min_items: 1, required_when: "state=executed", forbidden_when: "state=planned", empty_uri_allowed: false, placeholders_allowed: false}
    result: {enum: [pass, fail, inconclusive, blocked], required_when: "state=executed", forbidden_when: "state=planned"}
    run_valid: {type: boolean, required_when: "state=executed", forbidden_when: "state=planned"}
    stale: {type: boolean, required_when: "state=executed", forbidden_when: "state=planned"}
    environment_manifest: {type: "uri@digest", required_when: "state=executed", forbidden_when: "state=planned", empty_uri_allowed: false, placeholders_allowed: false}
  change_id: {type: string, required_when: "state=executed and stale=true"}
  supersedes: {type: array, item: run_id}
  approvals: {type: array, item: "uid@signature-ref", min_items: 1, required_when: "state=executed"}
catalogs:
  requirements: {key: requirement_id, unique: true, required: true}
  verifications: {key: test_id, unique: true, required: true}
  tasks: {key: task_id, unique: true, required: true}
  evidence: {key: evidence_id, unique: true, required: true}
  runs: {key: run_id, unique: true, required_when: "any record state=executed"}
indexes:
  forward_plan: {key: requirement_id, values: "design_refs,adr_refs,verification_key,task_id,evidence_id", required: true}
  reverse_plan: {key: "test_id|fault_id|case_id", values: "requirement_id,task_id,evidence_id", required: true}
  forward_execution: {key: verification_key, values: "run_id,artifact_refs,result", required_when: "state=executed"}
  reverse_artifact: {key: "run_id|artifact_digest", values: "requirement_id,verification_key", required_when: "state=executed"}
invariants:
  orphan_plan_requirements: {equals: 0}
  orphan_plan_verifications: {equals: 0}
  orphan_plan_tasks_or_evidence: {equals: 0}
  unresolved_plan_refs_or_digests: {equals: 0}
  orphan_executed_runs_or_artifacts: {equals: 0}
  unresolved_executed_refs_or_digests: {equals: 0}
  rc_required_not_executed: {equals: 0, scope: "E27 final RC required set"}
  rc_open_artifact_links: {equals: 0, scope: "E27 final RC required set"}
```

- `fault_ids`/`case_ids` 只对确实不适用的验证为空，并须引用适用性理由；故障契约和性能需求不得借空数组断开强制 fault/case 映射。
- G0 只强制 `requirement→design/ADR→verification(test/fault/case)→T/E` 冻结全集的计划正向索引，以及 `test_id/fault_id/case_id→requirement/T/E` 的计划反向索引；两者须能互相复算且孤儿、断链均为零，不要求 G0 之后的未来验证已经运行或具有运行制品，但 G0 自身的 E01—E04 不属于此类未来映射。
- 仅 G0 之后的未来验证映射可使用 `state=planned`，并省略整个 `run`；不得用空 URI、`TBD/TBC`、dummy/placeholder、示例或待生成路径、无实际内容的制品及伪造 digest 填充计划记录。`planned` 不得支持任何运行结论或任何 Gate（包括 G0）通过，也不得推进其任务或 Gate。
- 只有 `state=executed` 才强制 `run_id`、`formal_evidence`、`artifact_refs`、`result`、`run_valid`、`stale`、`environment_manifest` 及相应执行正反向索引；此时须追加 `verification→run/artifact/result` 与 `run/artifact→verification/requirement` 索引，且无制品运行、孤儿运行/制品、失效链接/散列均为零。005 第 8 节 A 阶段探索运行和早期风险探针必须填 `formal_evidence=false`，不得推进任何 T/E/Gate。
- G0 自身的 E01—E04 与其他支持 Gate 的记录一样，必须已经执行并满足 `formal_evidence=true`，再同时满足正式证据四条件：`state=executed`、`result=pass`、`run_valid=true`、`stale=false`，并具备完整签署；planned、formal_evidence=false、fail、无结论、阻塞和无效运行保留在索引中但不得计为通过，也不允许仅检查 Markdown 链接存在。
- T02 在 E02 写入 `protocol_freeze`，含 005/006/007 协议版本/散列、目标全集、007 待真实签署字段的实值与签署、实际签署 UID 和 UTC；其签署时间必须早于 E03 首个正式基线轮次，防止看结果改协议。
- T04/E04 对预基线冻结、六份 ADR、006、007、资源和计划链追踪做最终 G0 确认；007 的 manifest/P-*/REL、cohort/批次/观察/最小样本、暂停/回退和 GA 五类授权必须映射至既有 T/E。若评审改变协议，新增 E02 冻结版本，将相关 E03 标 stale，重跑后再签署 E04。
- 任一变更先填写第 7.2 节影响表，再更新追踪、stale 边和替代关系；禁止删除旧记录或把新结果拼到旧 run_id。
- E27 由未编写追踪表的独立终审者对最终 RC 重跑完整性与反向抽查：按冻结目标全集及适用性确定的全部应有验证均须 `formal_evidence=true`、`state=executed`、`result=pass`、`run_valid=true`、`stale=false`，RC 必需集合中 planned 为零，且 `verification→run→artifact/result→T/E→requirement` 双向闭环，无空 URI、占位制品或失效散列；签署最终报告，但不替代各 E 的领域结论，也不替代 007 的后续生产运行。

## 6. 统一量化质量协议

T02 在 E02 冻结 `quality_protocol_version`，T04 在 E04 批准；后续所有 T 使用同一版本或显式失效重跑。性能统计、S 档和重测另严格服从 [005](005-performance-and-release.md) 与 ADR-006，本契约不降低其门槛：每个 case 单独判定且至少有 7 个有效独立轮，有 ext4 配对时以中位数和双侧 95% CI 为口径；M0 必须在执行前冻结 `N>=10000` 次 paired bootstrap（可冻结更多），执行后不得降低重采样次数或操纵统计口径。CI 跨门槛为无结论且阻塞，无等价 ext4 的专项不虚构比值，不得以总平均、追加样本或其他 case 掩盖。

007 的 cohort/batch/观察/最小样本和每批检查纳入本协议版本；实际比例、日程、时长、RPO/RTO、S1/S2 与阈值只接受获授权角色的真实签署输入，不由计划文本预填。

| 协议域 | T02 必须冻结且逐次留证的字段 |
| --- | --- |
| 版本/目标 | 测试套件及用例版本、工具 digest、需求/目标全集、强制与可选清单、每项 T/E 和负责人 |
| 覆盖分母 | 预声明强制目标全集及各类分母、case 与操作映射、排除规则；运行后不得删失败项缩小分母 |
| flags/路径 | open/mount/sync 等 flags、预期 syscall/语义、实际原生或 FUSE 路径、Direct/Buffered 观测方法和禁止回退断言 |
| 重复性 | 预热/正式轮次、单轮与总时长、最小样本、种子及生成规则、顺序、独立复跑比例和复跑者 UID |
| fault | 故障点 ID、触发条件、命中计数、组合集合、组合裁剪理由/风险/签署、未命中处置和恢复校验 |
| fuzz | 引擎/字典/语料版本、初始覆盖、执行时长/次数、覆盖平台窗口、去重规则、退出阈值及新增 crash 处置 |
| 长稳 | campaign ID、连续窗口（不得短于 005 下限）、负载/故障混合、注入频率、周期数据/hash/fsck/readiness 校验及结束全检 |
| 有效性 | 基础设施失效判据、噪声证据、无效轮处理、独立复核、原始日志与统计复算入口 |

### 6.1 通过、N/A 与零点容差

1. 强制项不得 N/A、跳过或以参考路径替代；未执行、失败、无结论、未命中强制故障点均不能进入通过数，且必须新增修复/重跑项。
2. 可选 N/A 必须记录理由、需求/安全/覆盖影响、独立 QA 与领域负责人签署、补救 TODO 和到期日；它不计入通过数，也不进入覆盖率分子或分母，单列总数防止隐藏。
3. 强制覆盖率按已冻结强制分母计算，可选 N/A 不得冲抵强制缺口；基础设施故障只能把该运行标为“无效”，不能标通过、失败豁免或增加有效样本。
4. 产品缺陷不得改标基础设施故障；判定须保留宿主机、工具、网络和供电原始证据，并由独立 QA 复核，重跑使用新 run_id。
5. 对 RAFS 相关 panic/oops、挂死、静默错数据、新增可复现 fuzz crash、未解释重复块/对象分配均为零点容差，任何一次即明确失败并阻塞。
6. KASAN、KCSAN、UBSAN、lockdep 未解释报告，以及未解释的内核/用户态内存泄漏或资源泄漏，同样为零点容差；不能只清日志或改测试阈值。
7. 声称“非 RAFS”的解释必须由内核/安全和独立 QA 签署，附最小复现、受影响版本和上游问题链接；解释期间仍为阻塞，不能先通过再补分析。
8. fuzz 只有在达到预冻结时长/执行数、覆盖退出条件和零未处置新 crash 时才能结束；长稳须完成全部周期校验与结束全检，单纯跑满时间不构成通过。

## 7. 证据治理、复验与失效链

### 7.1 每项证据的绑定与可信存储

每次 E 执行必须绑定：源码提交/工作树差异、依赖锁及包 digest、内核与用户态二进制 digest、构建镜像/工具链/环境、内核版本与完整 config、设备/控制器固件、测试工具、协议、数据集及生成器版本。

- 原始文件采用受控追加或对象锁/不可变存储，失败与无效轮同样保留；更正只能追加并引用原记录，禁止覆盖、挑样或用摘要替代应保留的原始数据。
- 每批证据生成根 manifest，列全部 URI/digest、执行与评审身份、UTC、保留策略和失效链；根 manifest 由受信身份签名，或登记到可独立验证的外部信任锚/透明日志。
- 统一 `verify` 验收入口输出机读报告，依次检查文件哈希、根签名/信任锚、执行和评审身份、双向追踪、stale 链及统计/结果复算；任一步失败即整批不可支持 Gate。
- 验签公钥、证书链和信任锚版本可留证；私钥、凭证、Token、备份密钥及可用连接串不得入仓或进入日志，脱敏后的文件仍须保持原 digest 可追溯。
- 独立复验者在干净环境从空工作目录和受控空设备开始，按 manifest 获取同一制品、重建必要输入并执行命令；不得复用实现者缓存、隐态配置或预置恢复数据。
- 确定性复现要求相同输入产生相同退出结论及约定的逐位/结构 digest；统计复现按预冻结轮次、种子、CI/离散和容差判定，不要求每次统计值逐位相同，二者分栏报告。

### 7.2 通用变更影响表与 stale

影响表字段固定为 `change_id`、前后源码/依赖/协议/环境 digest、变更类别、受影响需求/test/fault/case/T/E/Gate、理由、需重跑全集、执行人、独立批准人、旧证据根和新证据根。

| 变更类别 | 最低处置 |
| --- | --- |
| 代码、格式、WAL、引用、配置、挂载语义、默认安全 | 关联正确性证据全部 stale，回退到实际受影响最早 Gate，并执行专项及后续回归 |
| 测试脚本、协议、数据、工具链、内核/config、固件、依赖 | 按影响分析使相关运行 stale；无法证明无关时按全集重跑，不能只重跑最佳/失败 case |
| 制品或签名变化 | 原安装/回退验证 stale，重新绑定 digest、SBOM/provenance、验签和同一 RC 回归 |
| 纯文档 | 可由正确性、性能、发布独立评审共同证明运行无关后例外；保存 diff、理由、签署和三份身份 |

所有 stale 证据不得支持任何后续 Gate、P-* 或 REL，历史通过结论只作审计保留；性能证据另无条件遵守 005 第 8 节的三档全量重测，不得以本表较窄范围或局部补跑替代。失败、无结论、阻塞或 stale 必须在当前阶段建立六字段完整的 FIX-Mx-序号，关联原 run/artifact、change_id/supersedes、根因、修复和复验；原 FIX 与异议关闭、受影响 Gate 重签前不得前进。007 的批次失败还须暂停扩批并按其第 7 节重新入场，旧失败记录不得删除或覆盖。

## 8. 构建供应链与代码安全

### 8.1 G0 威胁模型与 G1 制品链

- E02 固定依赖锁、来源/镜像信任策略、威胁模型版本和攻击面；至少覆盖恶意磁盘/备份镜像、非特权本地调用者、不可信工具输入、权限/xattr 绕过及日志/错误/接口信息泄漏。
- 每个威胁必须映射设计章节、安全测试/fault/case、T/E 和负责人；恶意镜像须覆盖解析/恢复工具，非特权调用须覆盖 mount 之外的管理入口及租约/agent 接口。
- G1 由不同执行者在两套独立空环境，从同一源码和锁文件完成双构建；内核与用户态制品逐位 digest 一致，差异未解释即 E05 失败。
- E05 保存 SBOM、构建 provenance、来源与签名身份、依赖漏洞 triage；triage 含 CVE/公告、版本、可达性、严重度、修复/缓解、负责人和到期日，新增高危未处置阻塞。
- 内核模块/对象和所有用户态工具均签名并登记哈希；安装、升级和回退先验签，再核对与受测 RC 或指定旧制品完全相同的 digest，禁止现场另建“等价”二进制。
- 旧签名制品及其 manifest、SBOM、provenance、公钥/信任链按回退保留期保全；E27 必须能取到具体旧版本，不得只保存最新 RC。

### 8.2 独立代码与动态检查

- 所有代码变更至少一名非作者独立评审；磁盘格式、WAL、引用/refcount、内核安全关键变更还须相应格式/可靠性/内核安全领域签署，并更新影响表。
- T08/E08 必须对冻结的强制代码范围实际运行静态分析，保存分析器与规则集名称、版本/digest、配置、原始报告、相对已批准 baseline 的逐项 diff，以及全部抑制项的 triage（理由、风险、负责人、到期日和领域批准）；独立 QA 须签署实际运行、原始报告、diff 和 triage。仅冻结规则、评审设计或复用其他版本报告不构成执行，未实际运行、无原始报告或缺独立 QA 签署均阻塞 E08/G1；新增高危发现必须为 0，禁止升级基线时批量沉默。
- E27 必须对最终 RC 重跑同一适用静态分析全集，将工具/规则版本、原始报告、baseline diff、抑制 triage 和独立 QA 签署绑定同一 RC 根散列并纳入统一 `verify`；新增高危发现必须为 0，未重跑、无原始报告、复用非本 RC 报告或 `verify` 未覆盖上述证据均阻塞 G6。
- E02 冻结 KASAN、KCSAN、UBSAN、lockdep、KFENCE、kmemleak 适用矩阵，列内核 config、覆盖 case、互斥/不适用理由和独立运行；不能用“不适用”空白代替分析。
- 用户态按语言适用性运行 ASan/UBSan/TSan 等 sanitizer 与格式、解析、恢复工具 fuzz；矩阵须关联实际日志、覆盖和独立复跑，而非仅列编译开关。
- 测试专用自检分别注入可控内存错误、竞态、锁顺序、泄漏及工具畸形输入，证明上述工具确实报警；未报警的检测运行无效，自检故障代码不得进入发布制品。
- 性能内核与插桩内核分机或分构建、分 manifest 管理；插桩结果只用于正确性，性能 Gate 不得使用插桩数字，正确性也不得只跑无检测的性能内核。

## 9. E26 的真实/参考 agent 双结论

E26 必须分成 `reference_protocol` 与 `real_application` 两份可独立判定的子报告，各有应用/协议版本、数据与负载 manifest、run_id、制品 digest、失败注入、结果和负责人签署，不得合并成一个“agent 通过”。

| 子结论 | 必须证明 | 明确不能外推 |
| --- | --- | --- |
| RAFS 参考协议 | 钩子顺序、幂等、超时/未知结果、同步与快照绑定、参考文档/索引/向量引用核验 | 真实应用 quiesce、真实事务语义、真实性能或服务 RTO |
| 真实应用集成 | 实际应用确认 quiesce/checkpoint，文档、索引代际、向量事务及恢复后应用读核验，真实负载性能与服务 RTO | 不能用参考驱动、合成数据或其他应用结果替代 |

- 原范围完整 G6 必须两者均有效通过；参考 only 只能在完成第 1.1 节正式范围变更后形成重命名受限版，原 GA/G6 失效。
- 真实应用负责人须签署实际版本、配置和数据代表性；真实五类负载及故障场景不得由参考数据代替，参考吞吐也不得充当真实应用性能。
- 任一子结论失败、无结论或缺签署时，另一子结论不能抵消；受限版也必须在名称、手册、告警和发布说明中禁止未验证用途。

## 10. 生产安全与运维交接

### 10.1 统一 RBAC 与独立追加审计

E02 冻结所有 CLI/API/守护进程共用的默认拒绝、最小权限矩阵；E08 做接口负向测试，E25/E26/E27 用实际运维身份复验，禁止某工具绕开统一授权。

| 操作域 | 最小授权与必须留证的约束 |
| --- | --- |
| repair / salvage | 分离只读诊断与写入修复；显式目标、只读预检、双人批准、快照/备份点和幂等结果，salvage 不得伪装完整修复 |
| RW 恢复挂载 | 仅恢复角色在完整 fsck/数据核验及 readiness 前置通过后开启，记录批准范围和自动回到只读条件 |
| 快照管理 / rollback | 创建删除与回滚分权；回滚须离线目标确认、双人批准、保留证据和恢复后校验，禁止日常 agent 自批 |
| retention / lease 撤销 | retention 变更与强制撤销分开授权，评估历史/备份影响，设置防误删边界并记录受影响快照与租约 |
| 备份 / 恢复取钥 | 导出、接收、恢复、密钥取用分权；备份操作者不能单独吊销信任根或批准自己的灾难恢复 |
| agent | 仅登记的应用身份执行 quiesce/thaw/checkpoint 绑定，限定主机、卷、动作与有效期，无 repair/rollback/audit 管理权 |
| 审计 | 审计员独立只读检索，审计管理员不能删除业务证据；紧急 break-glass 双人批准、限时并独立复核 |

审计事件写入与业务管理面分离的独立追加存储，至少含 actor UID、认证/授权上下文、request ID、完整规范化请求、目标、审批 UID/时间、前后摘要、结果/错误、关联 run_id 和前后事件链 digest。

审计不可用或无法确认追加时，repair、salvage、RW 恢复、快照删除/rollback、retention、lease 撤销及备份破坏操作必须失败关闭；只读诊断可例外，但不得改变状态，并须本地留痕、恢复后补传和触发告警。E27 须断开审计逐类验证。

### 10.2 备份信任根、golden 夹具与可回退性

- 备份导出/接收验证签名或 MAC、链身份和授权状态；E02 记录信任根、密钥 UID、轮换周期、吊销传播、双人灾难取钥流程和托管位置引用，证据不得含秘密材料。
- E24/E25 覆盖错误/吊销/轮换中密钥及断链拒绝；E25 由实际 on-call 演练灾难取钥和源盘离线恢复，记录审批与耗时但只留密钥指纹/托管引用。
- 从首版开始为每个发布格式保存版本化 golden 夹具及生成制品：真实数据、目录/xattr、快照/WAL、损坏与近满盘变体、格式版本和 digest，后续 E06/E27 不得重生成冒充旧版。
- 首版可如实记录“无前代版本”这一范围事实，但不得把缺失旧版或兼容测试标为 N/A 通过；凡宣称支持旧格式，必须引用实际旧签名制品和 golden 的升级/回退证据。
- E27 回退对象必须是具体旧版本号、digest、签名和已验证回退路径；若旧格式不支持直接回挂，须按手册恢复并证明数据/fsck/readiness，不能只回滚软件包名。

### 10.3 M0 告警契约与 E27 实送达

E02 的告警表至少覆盖数据损坏/校验、持久化/EIO、panic/挂死、fsck/scrub/salvage、备份断链/验签、容量与盘寿命、快照/GC、agent、审计、性能及 RPO/RTO。

每行必须含稳定 `alert_id`、严重度、数值阈值、检测窗口、freshness/静默判据、实际接收人 UID 与值班组、升级时限/对象、runbook 版本和关联 test/fault/T/E；阈值不得留“按需”或 TBD。

独立 dead-man 心跳必须跨受测主机/管理面发送；心跳超过 E02 freshness 即向另一通道的实际 on-call 产生高严重度告警，证明“系统全静默”也能被发现，而非只验证告警规则存在。

E27 逐类注入代表性故障，保存触发、发送、接收/ paging、确认、升级和关闭时间戳；实际 on-call 按 runbook 处置并完成数据校验、完整 fsck、readiness 恢复及指定旧签名制品回退。只有日志出现而接收人未送达不算通过。

## 11. 专项 T/E 责任映射

下表补充交付保障责任，不替代 TODO 原负责人和 Gate 独立签署；对应 E 的 `exit-review.md` 必须链接本契约版本和实际证据。

| 任务 / 证据 | 本契约的可验收责任 | Gate |
| --- | --- | --- |
| [T02](TODO.md#t02) / [E02](evidence/README.md#e02) | 冻结质量/性能预基线协议、007 候选协议及真实签署输入、追踪/schema、资源附件、风险依赖、威胁模型、RBAC、告警和密钥流程，保存受控实际 UID | G0 |
| [T04](TODO.md#t04) / [E04](evidence/README.md#e04) | 最终批准协议、六份 ADR、006/007、R01—R12、007 的 P-*/REL/GA 追踪、独立签署及 stale 重跑，确认公开角色与受控具名映射一致 | G0 |
| [T05](TODO.md#t05) / [E05](evidence/README.md#e05) | 双空环境一致构建、SBOM/provenance、漏洞 triage、内核/用户态签名哈希和制品留存/验签入口 | G1 |
| [T08](TODO.md#t08) / [E08](evidence/README.md#e08) | 通用测试全集、flags/操作映射、N/A 与零点容差、动态检测自检、RBAC 负向测试及独立复跑 | G1 |
| [T17](TODO.md#t17) / [E17](evidence/README.md#e17) | 原生五类负载/Direct/默认安全独立性能复核、制品一致性、统计复算和无结论阻塞 | G4 |
| [T25](TODO.md#t25) / [E25](evidence/README.md#e25) | 第二故障域新盘、实际 on-call 取钥、RBAC/审计、断链失败关闭和逐次 RPO/RTO 证据 | G6 |
| [T26](TODO.md#t26) / [E26](evidence/README.md#e26) | 参考/真实双结论、真实负载和应用负责人签署，禁止参考结果外推 | G6 |
| [T27](TODO.md#t27) / [E27](evidence/README.md#e27) | 长稳周期校验、golden 升级/具体旧制品回退、告警实送达/on-call、最终追踪零孤儿和 verify 终审 | G6 |

## 12. G0—G6 交付保障检查表

以下检查追加到各阶段现有 `exit-review.md` 的“交付保障”小节，由阶段负责人汇总、独立 QA 核验；**不是新增 Gate**。G0 自身的 E01—E04 与 G1—G6 支持运行 Gate 的每项均须 `formal_evidence=true`、`state=executed`、`result=pass`、`run_valid=true`、`stale=false`，填写非空且非占位的证据 URI@digest、run_id 和签署 UID；`state=planned` 不能通过任何 Gate。G0 中仅 G0 之后的未来验证及 007 的 P-*/REL 计划映射可为 `state=planned`，只填写受控计划 URI@digest、评审结论和签署 UID，不要求 run_id、formal_evidence 或运行制品；这些未来映射不阻塞 G0，但不得推进其各自 Gate，也不得替代 E01—E04 的当前正式证据。强制项未勾选、N/A、stale、运行无效、仍为 planned、formal_evidence=false 或链接无效均维持原 Gate 不通过；G0 自身 E01—E04 任一项为 planned 或缺少上述闭环即保持 G0 blocked。007 的 P-*/REL 是 G6 后检查与记录，不是新增 Gate。

### G0：可执行资源与冻结基线

- [ ] G0 自身的 E01—E04 均已实际执行，且各自 `formal_evidence=true`、`state=executed`、`result=pass`、`run_valid=true`、`stale=false` 并签署完整；任一项仍为 planned、无效、未通过或 stale 均保持 G0 blocked。
- [ ] E02/E04 的 R01—R12 均有实际 UID、资产预留、投入/容量、关键路径、最迟日和缓冲，第二故障域具备约束力预留。
- [ ] E02 协议冻结早于 T03 首个正式基线轮次及 E03，T04/E04 最终批准；005/006/007 目标全集、分母、种子、fault/fuzz/长稳口径无空缺。
- [ ] 007 已由 T02 冻结、T04 正式批准；同一 RC manifest、P-*、cohort/批次/观察/最小样本、每批检查、暂停及软件/数据回退、REL-01/02/03 和 GA 五类授权均有真实签署输入及追踪落点，无虚构人员、比例、日程、时长、RPO/RTO、S1/S2 或阈值。
- [ ] `requirement→design/ADR→verification(test/fault/case)→T/E` 冻结全集的计划正反向索引零孤儿/断链；仅 G0 之后的未来验证映射为 `state=planned`，未要求或伪造 run_id、artifact_refs、result 和运行制品，且未支持或推进任何 Gate。
- [ ] 风险、依赖、威胁模型、RBAC、告警、密钥和审计策略均有测试/T/E 计划映射。
- [ ] 第 3 节 G0 签署完整，所有阻塞异议已关闭；无计划文本被当作实测通过。

### G1：可信构建、核心质量与安全

- [ ] E05 双构建逐位一致，SBOM/provenance/漏洞 triage/签名哈希齐全，安装与留存制品可验签。
- [ ] E08 强制全集、Direct 语义和覆盖分母经独立复核；可选 N/A 有完整批准且不抬高覆盖率。
- [ ] T08/E08 静态分析已实际运行，工具/规则版本、原始报告、baseline diff、抑制 triage 和独立 QA 签署齐全，新增高危发现为 0；未运行或无原始报告保持阻塞。
- [ ] sanitizer/fuzz 适用矩阵和“工具能报警”自检有效，零点容差报告为零；代码及安全关键变更独立签署。

### G2：持久性与恢复证据可信

- [ ] E09—E11 的所有强制 fault 实际命中，失败/无效/无结论未计入通过，独立干净环境复验和 fsck/数据校验闭环有效。
- [ ] 内核、可靠性和安全签署覆盖实际制品；任何持久性违约、panic/oops 或未解释动态报告均未被残余风险接受。

### G3：本地韧性与损坏恢复

- [ ] E12—E14 的损坏、检测、隔离、修复/不可恢复结论可复算，数据损坏和强制用例失败均有修复及重验链。
- [ ] repair/salvage/RW 恢复的 RBAC、双人批准、独立追加审计及审计不可用失败关闭有实际负向证据。

### G4：原生性能独立结论

- [ ] E15—E17 使用同一验签制品、非插桩内核和冻结协议，五类核心负载、Direct、默认安全及完整校验无缺口。
- [ ] 独立性能人员完成逐轮统计复算和关键最好/最差场景复跑；每 case 至少有 7 个有效独立轮，配对 case 以中位数、双侧 95% CI 和 M0 执行前冻结的 `N>=10000` 次 paired bootstrap（可冻结更多，执行后不得降低重采样次数或操纵统计口径）判定，CI 跨门槛为无结论且阻塞；无结论或明确失败未被平均数、FUSE、绝对专项或参考数据掩盖。

### G5：快照运维与三档重测

- [ ] E18—E23 的快照/rollback/retention 权限与审计通过，可靠性、运维和快照领域接受实际故障矩阵。
- [ ] E23 的 S0/S1/S2 来自同一最终制品且无 stale；共享变化已按 005 全量重跑，性能内核与插桩内核未混用；create/delete/pin/unpin/GC/scrub/history/export 及 pin/unpin×GC×scrub、history/mount/export 持有×GC×scrub 等冻结组合均逐项通过，无不进展、饥饿或持有解除后未回收。

### G6：真实恢复、真实应用与可运营发布

- [ ] E24/E25 在 G0 预留的第二故障域实测，源盘离线、取钥/吊销/断链、RBAC/审计和逐次 RPO/RTO 均通过。
- [ ] E26 参考与真实子结论分别通过，真实应用负责人和实际负载证据齐全；参考 only 已按规则转为重命名受限版而非原 G6。
- [ ] E27 长稳及周期校验、golden 升级、具体旧签名制品回退、告警实送达和 on-call 恢复均完成。
- [ ] E27 已对最终 RC 重跑静态分析，工具/规则版本、原始报告、baseline diff、抑制 triage 和独立 QA 签署均绑定同一 RC 并纳入 `verify`，新增高危发现为 0；未运行或无报告阻塞 G6。
- [ ] E27 按冻结全集确认 RC 全部应有验证均 `formal_evidence=true`、`state=executed`、`result=pass`、`run_valid=true`、`stale=false`，planned、空 URI、占位制品及开放制品链均为零；最终 `verify` 与计划/运行追踪双向零孤儿报告通过。
- [ ] 实际 on-call、安全、恢复、真实应用、独立 QA、原业务 sponsor、发布负责人及性能/供应链角色按 TODO 与第 3 节最严并集签署同一 RC 根散列，所有残余风险符合第 4 节。
- [ ] G6 结论仅标发布候选就绪，未写成 GA；007 的 P-*/REL 未来项仍为 planned，不反向要求未来制品，也未被用来跳过 Gate。GA 另须 REL-01/02 和 REL-03 五类授权，当前 release not ready。

---

本文件的勾选框是待执行检查项，不是当前进度。任何 Gate 结论只能由对应 E 的原始证据、统一验证报告、正式五字段契约（`state=executed`、`result=pass`、`run_valid=true`、`stale=false`、`formal_evidence=true`）及最严并集独立签署共同形成；G6 不等于 GA，当前 T/E 0/27、G 0/7、release not ready、G0 blocked。
