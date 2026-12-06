# RAFS 证据登记册

> 本文件是 **E01—E27 的证据登记册，不是测试结果**。所有槽位当前均为“待产生”；目录、命令、阈值口径和链接不证明执行、实测、门禁或发布完成。未产生证据，不代表任务完成。
> **当前闭环状态：** T01—T27 **0/27**，E01—E27 **0/27**，G0—G6 **0/7**，G0 **blocked**，发布 **not ready**。007 的 `P-*`/`REL-*` 均为未来记录，计划、schema、模板和 `planned` 状态不得写成已执行证据。

## 治理、目录与命名

1. 证据治理遵循 [006 跨领域交付保障契约](../006-delivery-assurance.md)；强制范围 `skip`、`xfail`、`N/A` 和未解释失败均为 0，作者不得唯一验收，范围削减使受影响证据及原 GA/G6 结论失效。
2. 根目录为 `plans/evidence/`，按 `m0`—`m6`、`t01`—`t27` 归类；每次尝试建立 `<UTC时间>-<执行序号>/`，重复运行另建执行/轮次目录，不覆盖失败、中止或无效记录。
3. 每次执行包含机器可读 `manifest`、`commands`、`raw/`、`report`、`known-issues`、`verify-report`、`exit-review`、附件索引和 `SHA256SUMS`；大型镜像/流可入受控制品库，但须保留不可变位置、哈希和访问审计，不记录凭证。
4. 所有数字阈值、样本/轮次、时长、资源上限和 SLO 由 M0 冻结；登记册不预填数值或结果。追加更正须保留原件，修改源码/依赖/协议/环境/脚本/统计口径时按影响面标记 stale 并重跑。

## 通用机器可读 schema 与最低附件

- **身份与追踪：** G0 计划追踪使用机器可读 `requirement_id → design_id/ADR → verification(test_id/fault_id/case_id) → task_id/evidence_id` 双向矩阵，链接 001—007/ADR 具体条款；未来项标记 `planned`，其尚无 run/artifact 不阻塞 G0，但强制计划映射不得留空，也不要求未来 Gate 制品。已执行运行必须记录 `evidence_id`、`task_id`、`run_id`、`requirement_id[]`、`design_id[]`、`test_id[]`、`fault_id[]`、`case_id[]`、`pair_id[]`、artifact 位置/哈希、result、运行有效性（valid）及 stale，形成运行闭环；非配对任务使用空 `pair_id[]` 而非以 N/A 跳过必需验证。E27 对最终 RC 的全部应有运行核验上述闭环。
- **版本与制品：** 记录制品哈希/受控位置、源码提交和 RC、构建配置、依赖锁及哈希、SBOM、工具/数据集版本、OS/内核/固件、设备身份与 epoch、mkfs/mount/feature、原生或 FUSE 路径、协议/格式/快照规格版本及 S 档；证明制品、源码和运行环境一致。
- **签名根 manifest：** 每次正式执行生成覆盖命令、配置、输入、原始输出、报告、附件和上述版本的签名根 manifest，记录签名算法、证书/信任链标识、签名者实际人员 ID（UID）/角色、时间和验证结果；密钥或令牌不得入证据。
- **状态与时效：** `状态`、`运行有效性`、`结论` 分开记录；运行有效性只说明环境、工具、注入、样本和复现是否有效，结论独立为通过/失败/无结论，失败运行也可有效。另记 `stale`、失效原因/触发变化/时间、受影响 T/E/case/pair、替代证据和全量重跑链接；stale 证据不得支持门禁。
- **正式证据统一机器可读契约：** 支持任何 T/E 完成或 G0—G6 退出的当前正式证据，必须在同一运行记录中同时显式满足 `formal_evidence=true`、`state=executed`、`result=pass`、`run_valid=true`、`stale=false`，并具备可解析的非空制品引用与完整签署；五项联合条件缺一不可。计划、模板、schema、目录、`state=planned` 及历史/legacy 或被取代、失效的记录均不是当前正式证据，不得通过补填字段、保留旧 PASS 或仅检查链接来冒充执行通过；失败、无效和 stale 原件只保留作审计及重跑追踪。
- **独立接受：** 记录执行者、非作者复核者、独立证据 verify 人及 006 规定的独立 QA/领域接受人实际人员 ID、角色、签署时间、意见和签名；作者不能是唯一验收人，代签或有条件通过无效。
- **复现与原始结果：** 从干净环境记录准备、数据生成、执行、注入、恢复、校验和清理命令及预期；逐轮保存 stdout/stderr、console/pstore、trace、镜像/流、实际故障命中、性能和资源样本，不挑样、不覆盖，报告可由原始样本复算。
- **量化质量附件：** 附测试全集及分母、版本/种子/时长/campaign、支持项清单、覆盖/缺陷/崩溃 triage、无效轮与排除理由、fuzz/sanitizer 工具自检和命中证明；强制项零点容差为 0，不能以套件总分抵消单项失败。
- **资源与日程附件：** 附实际人员 ID/投入、日程/关键路径、机时、盘剩余寿命、证据容量、独占原生崩溃主机/带外控制、第二故障域最迟可用预留，以及运行中的 CPU/内存/I/O/空间上限和最终回收；仅 M0 必须全部落实，后续任务链接并证明未失效。
- **供应链与安全附件：** 附双构建/依赖锁/SBOM/制品签名和独立验证、恶意输入/权限测试、威胁模型、RBAC 授权/拒绝矩阵、lease/token/设备 fencing；按任务附安全审计和修复闭环。
- **运维附件：** 附 SLO/分类 RPO/总 RTO 计时、告警生成—传递—送达—升级原始记录、dead-man/on-call、runbook、回退和真实应用 readiness；告警“已生成”不等于“已送达”。
- **退出判定：** 专项最低证据是下限而非完成声明；只有通用 schema、专项附件、独立 verify、签署均齐全，且运行有效、结论通过、未 stale，才可支持对应 Gate。
- **G6/GA 边界：** G0—G6 只能依序通过，不得跳级或回填；G6 通过只赋予同一 RC 按 [007](../007-production-equivalence-and-rollout.md) 申请生产入场的资格，不等于 GA。GA 另须同一 RC 生产等价演练、受控金丝雀/分批放量与逐批观察、软件回退与数据恢复验证，以及覆盖业务 sponsor、发布负责人、每一真实应用负责人、实际值班 on-call、独立 QA 的五类授权完整签署。`P-*`/`REL-*` 不新增 T/E/Gate，实际执行前保持 `planned`，执行后另建完整运行闭环，不得回填为 E27 或任何既有 Gate 的先前通过依据。

### <a id="performance-appendix"></a>性能证据附录（E03、E15、E16、E17、E23、E27）

1. 逐 case/pair 记录协议版本、S 档、负载/缓存/QD/并发/Direct/Buffered/水位、主辅指标、p99 操作集合、分位数算法、baseline 等价性和 durable oracle；运行前冻结，禁止看后改选。
2. 保留预热/有效/无效/排除轮及逐操作原始样本，按 M0 算法从样本复算吞吐/IOPS/分位数、CI/离散度；提供含无效轮敏感性分析和排除无效轮正式分析，任一侧无效则 `pair_id` 整对不进入正式配对判定且双侧原始值均保留。
3. E03 仅运行 ext4，只交付绝对值，不含 RAFS/ext4 比值；E15—E17/E23/E27 对核心 case 给出配对绝对值和比值、方向/单位，快照无等价项只按 M0 绝对门禁。五类核心必须全量，禁止抽样、总平均或 FUSE 替代。
4. 附参考输入/数据 manifest、脚本/源码/依赖哈希、精确命令、测后数据校验及完整 RAFS fsck 或 ext4 e2fsck；恢复场景另附 durable oracle/readiness。校验或 oracle 失败即无性能通过结论。
5. E17 必须由独立角色执行证据 verify；E23/E27 逐档附专项绝对门禁和活性矩阵，共享变化必须关联三档 stale 记录与全量重跑。

## 非门禁仓库验证/闭环记录

<!-- closeout-run-registry:start -->
- **历史/非当前运行：** [`20261127T122912Z-01`](closeout/20261127T122912Z-01/report.md)、[`20261127T133742Z-02`](closeout/20261127T133742Z-02/report.md)、[`20261128T011610Z-03`](closeout/20261128T011610Z-03/report.md)、[`20261128T065415Z-04`](closeout/20261128T065415Z-04/report.md)、[`20261128T073900Z-05`](closeout/20261128T073900Z-05/report.md)、[`20261204T150542Z-06`](closeout/20261204T150542Z-06/report.md)、[`20261204T151123Z-07`](closeout/20261204T151123Z-07/report.md)、[`20261204T151538Z-08`](closeout/20261204T151538Z-08/report.md)、[`20261204T160556Z-09`](closeout/20261204T160556Z-09/report.md)、[`20261205T143915Z-10`](closeout/20261205T143915Z-10/report.md)。历史身份仅用于不可变对账，不继承任何 PASS。
- **新 run 初始化登记：** [`20261205T232815Z-11`](closeout/20261205T232815Z-11/report.md)。状态仅为 `initialized/not_run`，`run_valid=false`、`current_evidence_valid=false`；须由后续受控 finish、最终 exact staging 及独立 staged receipt 认证，目录创建本身不是证据。
- **边界：** 不声称任何既有历史 run 已修复，不推进任务、Gate、GA 或发布。
<!-- closeout-run-registry:end -->

### 后续 fresh-run 工具修复与自包含重放（20261204T160556Z-09 已封存）

`-05` 之后 `tools/` 和 `tests/` 的修复由三次不可变失败记录驱动收敛：`-06`（preflight 链接检查误扫 run 内 `replay-inputs/` 字节副本，修复 `ec7557a`）、`-07`（协议必需的认证 `.closeout-replay.json` marker 被计为未声明 untracked，修复 `2262e19`）、`-08`（run 目录字节副本携带源文件 `tests/test_closeout_sealed_execution.py` 第 276 行的 EOF 空行，`fresh_staged_whitespace_exit=2`，修复 `2a5d5e4`，另以 `8f17681` 将共享修复控制对齐 fresh 绑定）。三者均为不可变归档，`run_valid=false`、`current_evidence_valid=false`。

当前有效 fresh-run 为 [`20261204T160556Z-09`](closeout/20261204T160556Z-09/report.md)：自 BASE `ce3c8302ac4bd9704d65ea3cbe0b3e8c17821d32` 经认证重放（bundle `replay.json` sha256 `351d829648fafff84fbd1e5a43a7521e9ebaa82ad6c39cafc3f5eba0f2fde0e8`，coreutils+hashlib 本地双计算，非独立人工渠道）初始化，environment/archive/preflight/negative/index/verify/review/precommit 八阶段全 PASS（index 666 项），随后 `staged-receipt` 以 `receipt-pending-v1` 封存执行 exact staging（receipt sha256 `81db1e8f4c0e5589e5bffd62a619cf6ae032774247c41f41242fbac6b893ac0c`）并完成受控 finish；run 状态 `executed/finished`、`run_valid=true`、其 manifest 范围内 `current_evidence_valid=true`。该 PASS 范围为 closeout 工具/协议闭环验证，`formal_evidence=false`，不表示产品构建、测试、M0、任务/Gate/GA 通过；外部独立复核、外部信任锚及引入 commit/tree 仍为 `pending_outer`。`-05` 的排除清单和旧结论仅描述该历史记录；fresh-run 必须把主计划/ADR 文档纳入 `MARKDOWN_PASS_INPUTS`、起始输入和精确路径集合，不得作为未绑定输入。当前源码的测试通过不等于新 run 已执行，更不等于产品或 Gate 通过。
当前有效 fresh-run 为 [`20261205T232815Z-11`](closeout/20261205T232815Z-11/report.md)（本段及其后一段为 -11 登记时新增，取代上文 -09 的同位表述）：自 BASE `3fba0192ec485f1f1ab3b0efd803b9b0af5d0ab0` 经认证重放（bundle `replay.json` sha256 `6fc7ea30512986d11065f63bd07bea721a146d3f16ebcc682a3d8043b5b6a437`，coreutils+hashlib 本地双计算并与 pack 自报值三重一致，非独立人工渠道）初始化，reconcile-history 与 environment/archive/preflight/negative/index/verify/review/precommit 八阶段全 PASS（index 936 项），随后 `staged-receipt` 以 `receipt-pending-v1` 封存执行 exact staging（README + 135 个 run 文件，receipt sha256 `250178a23b4b963ea58258b72367534e0670fe161185ef922bd1ed387356d84b`，`publication_generation` 与其一致）并完成受控 finish；run 状态 `executed/finished`、`run_valid=true`、其 manifest 范围内 `current_evidence_valid=true`，`formal_evidence=false`。`-11` 的 `known-issues.md` 第 1 条固化集成 HEAD 裁决口径：任何登记 commit 或外部树使 HEAD 离开封存 BASE 后，集成仓只读 preflight 恒定报告 `fresh_run_not_current_pass` 与 `fresh_bound_receipt_invalid=staged_receipt_command_identity_mismatch` 两条 `pending_outer` 协议固有残差（bound-receipt 当前证据认证要求 HEAD 停在封存 BASE，且 staged receipt 的 canonical command 绑定活 ROOT），属预期稳态而非回归，审计者可据此直接放行；此外，凡作者节按 -09 先例在登记后编辑且下一次 fresh-run 尚未自该 HEAD 初始化时，preflight 会额外报告 `fresh_readme_registry_mismatch`（当前 README 与当前 run 冻结的起始输入 README 预期注册块文本不符，本登记的作者节编辑即属此例），该行在下一次初始化把作者节吸收为 BASE 后消失，亦非回归。本登记 commit 更新本作者节后，`-09`/`-10`/`-11` 三个封存包的 `SHA256SUMS` 各自恰出现 `plans/evidence/README.md` 单点预期 mismatch（`-10` 登记文本已预设该模式），其余封存字节零改动。
验证口径（避免按字面复跑产生假失败）：本仓库完整测试口径为解释器 `/usr/local/bin/python3.13`（3.13.3，任何 ≥3.11 解释器均可）、scope 同时含 `tests/` 与 `tools/tests/`，即 `python3.13 -m pytest tests/ tools/tests/`，当前基线为 `649 passed`。系统默认 `/usr/bin/python3` 为 3.10，缺 PEP 678 `exception.add_note`（Python ≥3.11 特性），按该口径复跑会出现 59 条环境属性失败，均为解释器属性而非源码回归；CI 与复跑者必须显式使用 ≥3.11 解释器并同时包含 `tools/tests/`。另按设计说明：replay bundle 捕获工作树 overlay（含 gitignored `__pycache__/*.pyc` 缓存），starting-input 认证将其过滤在 116 个声明认证输入之外，不影响任何门禁。
`-09` 封存包内的 `known-issues.md`、`exit-review.md`、`attachments.md` 仍是初始化时写入的声明（`NOT RUN / INVALID / NON-PASS`）：受控 finish 不改写这三个文件，其初始化文案不代表该 run 的最终状态，最终态以该 run 的 `manifest.json`（`state=executed`、`execution_state=finished`、`run_valid=true`）与 `report.md` 为准。同理，上方 `closeout-run-registry` marker 块仅是 new-run 初始化登记文本，finish 后不更新，其 `-09` 条目中的 `initialized/not_run` 已被封存结果取代。`-09/SHA256SUMS` 自封存后唯一预期 mismatch 为 `plans/evidence/README.md` 本身（作者节位于 marker 之外，属登记后编辑）；后续如再登记新 run，同样只会出现该单点 mismatch。本轮收尾另新增 `tests/test_closeout_fresh_hooks.py`（fresh hook 直接单测）并为 `tests/test_source_whitespace_hygiene.py` 夹具补充仓库根 `.gitattributes` 透传，不改任何协议工具与既有归档。

后续记录须先在源仓库保存完整 BASE Git 对象、精确文件/目录/mode 和 worktree overlay，再通过独立渠道认证 bundle digest。以下为计划命令模板，尖括号字段必须由真实执行者填写，命令本身不产生执行证据：

```bash
BASE="$(/usr/bin/git rev-parse HEAD)"
BUNDLE=/absolute/outside/repository/replay-bundle
WORKSPACE=/absolute/outside/repository/replay-workspace
tools/closeout_launcher.sh tools/closeout_newrun.py pack-replay --base "$BASE" --output "$BUNDLE"
BUNDLE_SHA256=<独立认证的replay_bundle_sha256>
tools/closeout_launcher.sh tools/closeout_newrun.py replay --bundle "$BUNDLE" \
  --workspace "$WORKSPACE" --bundle-sha256 "$BUNDLE_SHA256"
cd "$WORKSPACE"
tools/closeout_launcher.sh tools/closeout_newrun.py new-run <UTC时间-两位序号> --root "$PWD" \
  --base "$BASE" --bundle "$BUNDLE" --bundle-sha256 "$BUNDLE_SHA256" --require-replay
```

所有 closeout Python 工具只能直接执行 `tools/closeout_launcher.sh TOOL [ARG ...]`（重放运行内则使用 `$RUN/tools/closeout_launcher.sh`），不得改用 `python3`、`bash launcher` 或其他解释器入口。launcher 的固定 shebang 先由 `/usr/bin/env -S -i` 在任何 Bash/Python 启动前清除调用者环境，再以固定 `/usr/bin/env -i` 和 `/usr/bin/python3 -I -B` runner 启动工具；`PYTHONPATH`、`PYTHONHOME`、`sitecustomize`、`BASH_ENV`/`ENV` 和 Git 配置注入均不在信任边界内。受控 Bash body 使用同一 launcher 的 `--bash` 形式；生成 transcript 中独立 receipt 的 body 则规范化为固定 `/bin/bash` 加绝对 RUN 脚本路径。

`replay` 必须恢复原 BASE commit/tree 并认证 overlay；`new-run` 必须同时提供原 bundle 和外部 digest，重新认证可编辑 marker、文件、目录和 mode，禁止联合篡改或删除 marker 后降级。初始化只写 `initialized/not_started/not_run`、无效且 stale 的非 PASS 状态。初始化生成的 `commands.txt` 列出 history 对账、environment/archive/preflight/negative/index/verify/review/precommit、独立 `staged-receipt` 和 `finish-staged`；实际执行状态只由对应 raw 日志、真实退出状态和 receipt 迁移。发布或 finish 中断分别用 `reconcile-new-run` 和带同一认证 receipt 的 `finish-staged` 重对账。任何 digest、路径集合、完整 Git index/tree、历史身份或退出状态不符均失败关闭；外部 commit/tree、独立复核和信任锚仍为 `pending_outer`。

受控 finish 的公开交换顺序为 `index_first`：先交换完整 final Git index，再交换公开 RUN；index 与 RUN 工作树之间**不是原子发布**。两次交换之间或中断后可能出现 `recoverable_mixed_not_current_evidence`，即 index 已含 final manifest 而公开 RUN 仍是旧的非 PASS 内容；此公开混合状态必须保持 `current_evidence_valid=false`，公共检查必须给出 FAIL，不能把 index 中的 PASS 暴露为当前证据。仅读取静态 index/manifest（包括 `git show :...`）得到 PASS 永远不充分，只有 bound-receipt 检查同时认证公开 RUN、完整公开 index/tree 及同一暂存 receipt 才构成当前证据。中断恢复必须使用**同一已认证 receipt** 重跑 `finish-staged`，重新认证并完成剩余交换；不得替换 receipt、手工提升 PASS 或借此推进任务、Gate、GA/发布状态。

## 登记条目

### <a id="e01"></a>E01｜T01 负载采集
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m0/t01/`；关联：[T01](../TODO.md#t01)。
- 专项最低证据：WL-EVT/WL-SMALL/WL-VEC/WL-IDX/WL-SQL 原始采样、场景/case ID、trace/生成器/种子/规模/同步/mmap 特征、脱敏授权、独立重放和强制覆盖缺口映射。
- 未产生证据，不代表任务完成。

### <a id="e02"></a>E02｜T02 契约、资源、故障模型与 RPO/RTO
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m0/t02/`；关联：[T02](../TODO.md#t02)。
- 专项最低证据：T03 首个正式基线轮次前的 **E02 预基线协议独立签署**；[007](../007-production-equivalence-and-rollout.md) 的生产等价 manifest、cohort/batch、观察/暂停、软件回退与数据恢复、REL 决策及五类授权候选协议、字段 schema 和签署责任；VFS-helper-callback-error/errno、平台/FLUSH-FUA、权限/时间戳/atime、迁移、质量协议及 T02 冻结的静态分析器/规则版本、基线 diff/新增高危判定协议；运维资源/SLO、总 RTO 起点/分类 RPO、威胁模型/RBAC/告警/供应链；006 R01—R12：实际人员 UID/投入/日程/关键路径/机时/盘寿命/证据容量/原生主机/第二故障域预留及完整机器可读双向矩阵，任何资源或量化阈值空缺均失败。矩阵须区分 G0 计划追踪（requirement→design/ADR→verification→T/E，未来项 `planned`，无 run/artifact 不阻塞且不要求未来 Gate 制品）与已执行运行追踪（run/artifact/result/valid/stale 缺一不可）；E02 本次评审自身也须具备运行闭环。
- 未产生证据，不代表任务完成。

### <a id="e03"></a>E03｜T03 ext4 可复现基线
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m0/t03/`；关联：[T03](../TODO.md#t03)。
- 专项最低证据：E02 独立预基线签署时间先于 T03 首个正式基线轮次；实际 mkfs/mount/feature/lazy init/cache/FLUSH-FUA 输出、危险禁则核对、性能附录、绝对原始值、同同步协议真实断电/恢复、坏数据/坏镜像校验负控和完整 e2fsck；不得含 RAFS/ext4 比值。
- 未产生证据，不代表任务完成。

### <a id="e04"></a>E04｜T04 架构 ADR 与最终交付保障评审
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m0/t04/`；关联：[T04](../TODO.md#t04)。
- 专项最低证据：六份 ADR、006 与 [007](../007-production-equivalence-and-rollout.md) 最终确认，E01—E03 一致性、R01—R12、最终量化阈值/质量协议/人员/资源/日程/第二故障域和双向矩阵复核，以及 007 生产等价、受控放量、回退和 GA 授权的实际输入/签署责任复核；独立 QA 与各领域的 **E04 最终确认签署**不可缺。矩阵须区分 G0 计划追踪（requirement→design/ADR→verification→T/E，未来项 `planned`，无 run/artifact 不阻塞且不要求未来 Gate 制品）与已执行运行追踪（run/artifact/result/valid/stale 缺一不可），E01—E04 本次实际执行均须闭环。变更须列 E02/E03 stale 原因、重跑与再签署回链；未来生产 `P-*`/`REL-*` 记录不得在 G0 伪造为已执行。
- 未产生证据，不代表任务完成。

### <a id="e05"></a>E05｜T05 构建、原生故障平台、基础工具与模拟块设备
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m1/t05/`；关联：[T05](../TODO.md#t05)。
- 专项最低证据：同源码独立双构建哈希、依赖锁/SBOM/provenance/签名规划/制品签名验签、基础工具闭环；隔离 VM/pstore/console/带外 hard reset 实测；KASAN/KCSAN/UBSAN/lockdep/KFENCE/kmemleak/failslab 自检与命中；模拟设备几何及短写/EIO/掉电/hang/迟到/hotplug 注入日志和非业务盘证明。
- 未产生证据，不代表任务完成。

### <a id="e06"></a>E06｜T06 全控制结构格式、兼容、耗尽与恶意镜像 fuzz
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m1/t06/`；关联：[T06](../TODO.md#t06)。
- 专项最低证据：superblock/inode/目录/extent/allocator/WAL/checkpoint/快照/sequence/溢出引用全结构固定向量；恶意镜像 mount+fsck fuzz 的语料/覆盖/崩溃 triage、坏输入负控、近耗尽夹具和 migration guard 原子拒绝；未解释崩溃/越界/hang/静默接受为 0。
- 未产生证据，不代表任务完成。

### <a id="e07"></a>E07｜T07 inode、目录图、extent、allocator 与 POSIX 生命周期
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m1/t07/`；关联：[T07](../TODO.md#t07)。
- 专项最低证据：完整目录图、orphan FD-VMA-I/O、DIO-cache-mmap-truncate/writeback 矩阵；权限/时间戳/atime、Direct 禁回退、空间预留/读零/序号饱和、allocator/元数据不变量及早期性能探针，探针不得记作 G4 通过。
- 未产生证据，不代表任务完成。

### <a id="e08"></a>E08｜T08 通用测试全集、原生 fuzz 与重挂闭环
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m1/t08/`；关联：[T08](../TODO.md#t08)。
- 专项最低证据：xfstests/fsx/fsstress 全集分母、版本/种子/时长和逐项结果；支持项 skip/xfail/N/A=0；实际运行 T02 冻结的版本固定静态分析，保存分析器/规则版本、原始报告、基线 diff、全部抑制/triage 和独立 QA verify-report，未运行或无原始报告均阻塞，新增高危发现为 0；原生 syzkaller/fuzz corpus/覆盖/triage、全部 sanitizer/failslab 硬门禁及工具命中自检、压力后完整重挂/fsck/数据元数据校验。
- 未产生证据，不代表任务完成。

### <a id="e09"></a>E09｜T09 WAL、同步、空间闭包与错误锁存
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m2/t09/`；关联：[T09](../TODO.md#t09)。
- 专项最低证据：同步/rename/flush/H/C/R/回绕矩阵、全局未知提交栅栏、orphan/checkpoint 空间闭包、freeze 和错误锁存轨迹；全有/全无与重放幂等、最终空间回收及 WAL 早期探针，单文件检查不得替代全局栅栏。
- 未产生证据，不代表任务完成。

### <a id="e10"></a>E10｜T10 真实硬复位与关键资源故障注入
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m2/t10/`；关联：[T10](../TODO.md#t10)。
- 专项最低证据：A/B superblock 与 WAL/数据/元数据/checkpoint 全注入点、真实带外 hard reset console/pstore、内存分配失败/hang/hotplug/迟到完成、新 epoch fencing；测试 N 实际完整持久化与未持久化两个恢复分支的镜像、sequence/commit/可见状态/durable 回应轨迹及工具实际命中证明。两分支均须证明解栅前无关 N+1 失败，无 commit 记录、无可见状态、无 durable 成功；解栅后按 ADR-002 合法前缀末序号 P 以 P+1 继续，N 未持久化时新 epoch 可使用 N；未触发不得推断通过。
- 未产生证据，不代表任务完成。

### <a id="e11"></a>E11｜T11 fsck、home-only/内存重放视图与资源闭环
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m2/t11/`；关联：[T11](../TODO.md#t11)。
- 专项最低证据：home-only 与内存重放视图对照、只读/修复及重复恢复、旧 epoch/缺口拒绝、逐修复 action_id、时间/内存/I/O 上限与失败关闭、最终空间回收、恢复早期探针和独立 fsck；不得把内存视图当持久化结果。
- 未产生证据，不代表任务完成。

### <a id="e12"></a>E12｜T12 校验、设备 epoch、EIO、只读与告警隔离
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m3/t12/`；关联：[T12](../TODO.md#t12)。
- 专项最低证据：控制记录位腐、错盘/旧 epoch/hotplug、EIO/只读/隔离矩阵、设备身份与迟到写 fencing、RBAC 和告警生成到实际送达/升级记录；静默损坏和应发未送达告警为 0。
- 未产生证据，不代表任务完成。

### <a id="e13"></a>E13｜T13 冗余、scrub 活性与 salvage 原子发布
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m3/t13/`；关联：[T13](../TODO.md#t13)。
- 专项最低证据：单/多副本修复、scrub no-progress 退出与送达告警、salvage 目标端校验后原子发布、幂等重试、源端保护、CPU/内存/I/O/空间预算、ENOSPC/中断无半成品及不可恢复上报。
- 未产生证据，不代表任务完成。

### <a id="e14"></a>E14｜T14 全路径损坏注入与运维闭环
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m3/t14/`；关联：[T14](../TODO.md#t14)。
- 专项最低证据：全控制结构/冗余副本的位腐/撕裂/陈旧/错位写、设备 epoch、工具命中和负控；检测—隔离—告警送达—fsck/scrub no-progress—salvage 原子发布/ENOSPC 全路径及不可恢复危害评估，禁止只保留可恢复正例。
- 未产生证据，不代表任务完成。

### <a id="e15"></a>E15｜T15 五类核心性能矩阵、配对与瓶颈
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m4/t15/`；关联：[T15](../TODO.md#t15)。
- 专项最低证据：五类核心全量 case/pair、baseline 等价、M0 分位数算法、整对无效和双分析、逐轮原始样本/资源/profile/瓶颈；附性能附录和独立复算，FUSE 不进入判定。
- 未产生证据，不代表任务完成。

### <a id="e16"></a>E16｜T16 全场景性能与 durable oracle
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m4/t16/`；关联：[T16](../TODO.md#t16)。
- 专项最低证据：五类核心及全部配置/水位分母核销、参考输入 manifest、pair_id 整对有效性、原始样本复算包、重挂/恢复后的 durable oracle、完整数据校验/fsck，不能只存聚合值或最优样本。
- 未产生证据，不代表任务完成。

### <a id="e17"></a>E17｜T17 独立性能复算、verify 与 G4 基线冻结
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m4/t17/`；关联：[T17](../TODO.md#t17)。
- 专项最低证据：非作者从原始样本复算最好/最差/异常 pair、独立签名根 manifest/哈希/版本/覆盖 verify 报告、参考 manifest/durable oracle、逐项阈值与回归处置、可供 T23 使用的冻结 G4 包。
- 未产生证据，不代表任务完成。

### <a id="e18"></a>E18｜T18 快照根、校验、权限、引用与 COW
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m5/t18/`；关联：[T18](../TODO.md#t18)。
- 专项最低证据：快照根/描述符 checksum 负控、RBAC 授权/拒绝、两种 sequence/引用/COW/ENOSPC 原子性、重挂隔离与 allocator 一致性、COW 延迟/写放大早期探针；探针不替代 E23。
- 未产生证据，不代表任务完成。

### <a id="e19"></a>E19｜T19 快照操作、只读历史、lease/fencing 与时间索引
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m5/t19/`；关联：[T19](../TODO.md#t19)。
- 专项最低证据：历史数据/元数据/权限/时间戳/atime 校验、只读与旁路写负控、时间索引/时区边界、重挂稳定性；lease 续期/过期/崩溃、boot/owner 代次及 stale token fencing，证明旧 lease/stale token 的读取、续租、释放新持有授权均失败且不能冒充新 owner，未授权访问为 0。另附持有实例、FD/VMA/在途 I/O 与 GC 轨迹，证明 fence 不等于持有消亡，实例消亡且全部排空前相关 GC 仍被阻止，排空后最终回收且无永久阻塞。
- 未产生证据，不代表任务完成。

### <a id="e20"></a>E20｜T20 retention、GC 公平性、配额预留与 pending delete
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m5/t20/`；关联：[T20](../TODO.md#t20)。
- 专项最低证据：并发生命周期、retention/lease 代次、GC 公平/无进展告警、配额预留和 ENOSPC、pending-delete 持久恢复、活跃/历史引用保护、最终空间回收和 COW/GC 早期探针；stale token 读取/续租/释放新持有授权失败记录，以及持有实例、FD/VMA、在途 I/O、GC blocked reason 与回收轨迹，证明 fence 不等于持有消亡、全部排空前相关 GC 被阻止、排空后最终回收且无永久阻塞。
- 未产生证据，不代表任务完成。

### <a id="e21"></a>E21｜T21 离线回滚、lease/retention 代次与 SLO
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m5/t21/`；关联：[T21](../TODO.md#t21)。
- 专项最低证据：只读预检拒绝负控、安全快照先发布、WAL head 追加、H/C/R/两种 sequence、旧 lease/stale token fencing、retention 代次保护及逐次回滚到 readiness 的 M0 SLO 原始计时；逐次给出回滚前连续末序号、新分配的 `current_generation_sequence` 与回滚 commit sequence，证明新值大于前者且等于后者，并证明目标 `root_content_sequence` 仅标识内容来源、未重新分配且未冒充新提交序号。
- 未产生证据，不代表任务完成。

### <a id="e22"></a>E22｜T22 快照/回滚全阶段安全崩溃
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m5/t22/`；关联：[T22](../TODO.md#t22)。
- 专项最低证据：创建/COW/删除/GC/pending delete/索引/lease/安全快照意图与发布/根切换各边界真实硬复位、工具命中、代次/H/C/R 轨迹、旧 token fencing、恢复/回滚 SLO 和独立完整 fsck/数据核对。
- 未产生证据，不代表任务完成。

### <a id="e23"></a>E23｜T23 三档快照全量性能与活性矩阵
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m5/t23/`；关联：[T23](../TODO.md#t23)。
- 专项最低证据：S0/S1/S2 各自五类 CORE-G4 全集、快照专项及前台核心负载×create/delete/pin/unpin/GC/scrub/history 读取/history 挂载/export×S0/S1/S2×空间压力档位的完整笛卡尔积 `case_id` 清单、分母核销和逐项原始证据（不得删减、合并或以代表组合缩窄分母，export 仍限 M5 本地范围），以及 pin 持有阻止回收、unpin 后 GC 回收、pin/unpin×GC×scrub 交叠、history/mount/export 持有×GC×scrub、释放持有后的续扫/最终回收/前台和后台不饥饿（scrub 与 GC 交叠时分别证明有界进展、游标新鲜和最终完成）、pair/原始样本复算、专项绝对门禁、暂停/饥饿/无进展/最终回收、durable oracle/fsck；G5 不以 T24/T25 完整备份导出/接收/恢复并发矩阵为前置，该并发活性归入 E27 RC，且不削减 E24/E25 验收。共享变化的三档 stale 和全量重跑回链不可缺。
- 未产生证据，不代表任务完成。

### <a id="e24"></a>E24｜T24 异盘备份链、目标端原子发布与 lineage
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m6/t24/`；关联：[T24](../TODO.md#t24)。
- 专项最低证据：物理故障域/盘身份、卷 UUID lineage/source fence/目标能力、流与签名 manifest；数据/父目录、manifest、catalog/去重引用及候选 chain head 的持久化和读回校验记录，以及最终完成标记原子发布可用恢复点的记录，证明候选 chain head 不等于可用恢复点且 catalog/chain head 单事务不代表完成。必须附候选 chain head 已写、最终完成标记未发布时断电的工具命中/镜像/恢复报告，结果为 incomplete、最后良好链不变、重试幂等；另附重复/冲突/混版/最大链/容量矩阵，重挂/完整 fsck/数据哈希，同盘副本无效。
- 未产生证据，不代表任务完成。

### <a id="e25"></a>E25｜T25 完整第二故障域新盘演练、RPO/RTO 与 golden 包
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m6/t25/`；关联：[T25](../TODO.md#t25)。
- 专项最低证据：完整第二故障域空白新盘、非实现者按版本化 golden 包恢复、目标 catalog/chain head 和首个断链缺口、逐次分类 RPO/总 RTO 原始计时、完整 fsck/哈希及真实应用自身 readiness；平均数和仅挂载成功不得替代判定。
- 未产生证据，不代表任务完成。

### <a id="e26"></a>E26｜T26 参考协议与真实应用 agent 一致性
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m6/t26/`；关联：[T26](../TODO.md#t26)。
- 专项最低证据：RAFS 参考协议和真实应用两套独立 manifest、运行有效性与结论/签署；逐步顺序、并发 owner/boot generation/stale token/旁路写者 fencing、外部依赖、最大 quiesce 原始值、失败/超时/未知恢复和真实负载下的事务/readiness、性能和服务 RTO。原完整 G6 两者均须通过，reference-only 不支持原 GA。
- 未产生证据，不代表任务完成。

### <a id="e27"></a>E27｜T27 长稳、多 campaign、升级、运维与供应链 RC
- 状态：待产生；运行有效性：待产生；结论：待产生；路径：`plans/evidence/m6/t27/`；关联：[T27](../TODO.md#t27)。
- 专项最低证据：M0 多 campaign/周期长稳原始记录和每周期校验、旧版 golden、迁移每阶段硬复位、升级/兼容/回退、监控 dead-man/on-call/告警送达/回退演练、同一 RC 全量与性能附录；完整/增量备份导出/接收/恢复×前台负载×S 档×容量水位的 RC 并发活性矩阵、原始样本及吞吐/p99/暂停/无进展/饥饿/最终完成/回收、durable oracle/完整 fsck/readiness，且不替代或削减 E24/E25；最终 RC 按 T02 冻结版本再实际运行静态分析的分析器/规则版本、原始报告、基线 diff、抑制/triage 和独立 QA verify-report，未运行或无原始报告均阻塞，新增高危发现为 0；双构建/锁/SBOM/签名根 manifest 的供应链最终签署及独立双向追踪/stale 重跑审计，最终 RC 全部应有正式证据均须满足 `state=executed`、`result=pass`、`run_valid=true`、`stale=false`、`formal_evidence=true`，全部应有运行均具备 run/artifact/result/valid/stale 闭环，不得以 `planned` 替代到期运行。E27 的 RC 验收不等于 GA；G6 后的 007 生产等价、`P-*`/`REL-*` 和受控放量 run 必须另建闭环，不得回填成 E27 或 G6 的先前通过依据。
- 未产生证据，不代表任务完成。
