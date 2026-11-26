# ADR 002：磁盘格式、有界 WAL 与 COW 预留

> 状态：**规划草案 / 待评审**。本文记录暂定格式与恢复方向，不表示磁盘格式已冻结、迁移工具已实现、架构已批准或故障测试已通过。

## 背景

文件系统需要掉电原子性、可恢复的元数据更新、稳定身份和未来的持久化快照。若首版只描述当前可写根，之后再增加快照根、commit sequence 或 extent 引用计数，旧镜像通常需要破坏性重写；若只依赖无限 WAL，又会使恢复时间和空间不可控。

关联：[需求契约](../001-requirements-and-contracts.md)、[架构与日志基线](../002-architecture-and-journal.md)、[ADR 001](./001-linux-native-and-fuse.md)、[TODO](../TODO.md)、[证据登记](../evidence/README.md)、[交付保证](../006-delivery-assurance.md)。本文中的常量、字段宽度和阈值均待 M0 评审。

## 选项

1. **双 superblock + 有界元数据 WAL + 首版 COW/快照引用预留**：恢复边界明确，支持在线增量提交与异步 checkpoint。
2. **单 superblock + 每次全量 checkpoint**：日志简单，但提交延迟和写放大高，superblock 撕裂风险集中。
3. **完整数据 journaling**：可覆盖旧数据内容，但双写成本更高，也不自动解决快照引用生命周期。
4. **全文件系统 append-only 日志**：天然 COW，但空间清理、恢复扫描和长期碎片需另一套复杂设计。
5. **首版无快照字段，未来原地升级**：初期字段较少，但会造成本文试图避免的破坏性格式迁移。

## 暂定决策

采用选项 1。数据块不记录内容，执行类似 `data=ordered` 的顺序；元数据 WAL 是唯一提交边界，home 通过 COW checkpoint 发布。首版格式即包含持久化快照根、commit sequence、extent 引用计数及溢出表示，即使首版用户接口尚未开放快照。

“COW 预留”不是无类型空字段：inode、目录、extent、allocator/free space、快照根和引用溢出对象均有明确类型、generation、长度与校验和，恢复器能够识别并拒绝不一致对象。

## 格式与兼容策略

- A/B superblock 均含 UUID、generation、格式 major/minor、三组 feature bits、home 根、`H`、WAL 有效窗口/恢复扫描锚点和校验和；WAL epoch 已暂定位于 superblock 后的专用记录，由 superblock 锚定其位置与校验关系。
- 未知 incompatible 位或不支持的 major 版本导致拒绝挂载；未知 read-only-compatible 位仅在干净且可忽略时允许不写盘RO视图，遇dirty WAL默认拒绝，除非feature规范明确证明旧恢复器可安全纯内存重放且测试通过；compatible 位只有在可忽略契约下保留并继续使用。
- 不得自动清位、猜测旧布局、静默降级或对不兼容镜像执行恢复写。
- 所有共享 extent 在旧根、快照根或已提交 WAL 可达时必须 COW。引用增加/减少须与对应根或命名空间更新同事务；rename-over/unlink只原子提交解链、nlink和orphan记录，实际free-space可复用变化等待最后持有消失后的final-free，不得与名称切换混为物理释放。
- 基础引用计数饱和时切换到带校验的溢出对象，禁止回绕；转换失败则事务不提交。generation、epoch、commit/snapshot sequence及`H+1`、恢复后继`P+1`、LBA/offset/pgoff/d_off运算均先检查溢出，耗尽进入只读/明确错误终态，checkpoint、新epoch或重挂不得静默归零重用，只能离线扩宽迁移。
- 磁盘固定little-endian；kernel/arch/PAGE_SIZE、RAFS block、logical/physical sector、DIO对齐和32位用户compat/32位内核分别进入M0支持矩阵。裸盘/DM/MD/multipath只有FLUSH或PREFLUSH+FUA覆盖经全路径验证才接受相应RW模式，否则仅允许无写恢复RO或拒绝，路径降级先停RW。
- **首版格式迁移候选固定为离线写新镜像**：源卸载或禁止恢复写RO、迁移前后哈希不变；目标未发布，完成全量fsck/数据与元数据哈希、新旧二进制挂载和重复恢复后，才由人工/外部编排切换，绝不宣称跨镜像块设备原子切换。T06/T27逐阶段验证旧二进制读源/按feature协商RO或拒绝目标（新布局/incompatible必须拒绝）、新二进制读源/RO验证目标/切换后RW及源可重挂。
- 原地迁移不属于本决策；未来必须另立ADR，先持久化首版旧实现可识别的migration guard再写任何布局，并给出逐阶段幂等恢复/回滚与双superblock/WAL协议。guard未置位或旧二进制可能继续写时，原地迁移不得开始。

## 双 superblock 更新与空间复用

设 `C` 为已知持久化连续提交末序列，`H` 为 home 包含的末序列，`R` 为 WAL 可复用边界；恢复扫描确定的已提交连续前缀末序号记为`P`，恢复判定后`C=P`，在`K=P`完成安全checkpoint后`H=P`。必须维持 `H <= C`，且任何恢复起点所需的提交都不能被覆盖；解栅后的续写后继统一为`P+1`，不得以扫描起点的`H+1`或恢复前的`C+1`代替。

checkpoint 到 `K` 的暂定顺序为：

1. 验证 `K <= C`，构造只含 `<= K` 的 COW home，更晚或结果未知事务留在 WAL。
2. 写完所有 home 元数据并等待全部相关普通写完成。
3. 更新一份 superblock 到 `K`，只允许两种定界模式：home、superblock 等全部相关普通写完成后执行设备 FLUSH；或最后的 superblock 定界写在发出时同时携带 PREFLUSH+FUA，preflush 覆盖同一 superblock 之前的全部 home 及相关写，FUA 只保证最后写自身。最后写完整完成且相应屏障成功后才确认该副本。
4. 再更新另一份到兼容的 `K` 状态，并独立遵守第 3 步两种模式之一。
5. 只有两副本都安全推进后，才按两副本共同覆盖范围推进 `R`。若复用边界或 WAL 锚点需要持久化，也须按普通写+FLUSH 或 PREFLUSH+FUA 完成定界后，才能复用旧 WAL。
6. 任一步失败都保留旧 home 和必要 WAL；只有单副本有效时不得主动推进复用边界。

该双写顺序保守地处理“新副本在掉电后损坏、恢复选回旧副本”的情况，不能只凭最高 generation 就释放日志。generation 不能替代 checksum，也不能证明 home 写完整。

## 事务、提交与恢复不变量

- 每个事务有唯一事务 ID；commit record 绑定连续 commit sequence、完整 payload 范围、前序链和 checksum。
- commit sequence 在 WAL 串行化点分配，恢复扫描从 home 的 `H+1` 起只接受连续序列，禁止跳过错误记录，并在连续前缀终点确定`P`；同一epoch不得重号或跳号，解栅后的下一新事务统一使用`P+1`。
- 数据、WAL payload 和 commit record 只允许两种定界持久化模式：全部相关普通写完成后执行设备 FLUSH；或最后的 commit 定界写在发出时同时携带 PREFLUSH+FUA，preflush 覆盖同一 commit 之前的全部数据、payload 和先前 commit 分块，FUA 只保证最后写自身。多块 commit 不假设原子，最后写完整完成且相应屏障成功后才确认。
- 只有全部前置步骤成功才可报告 fsync/fdatasync/syncfs、同步标志写或 `msync(MS_SYNC)` 持久化成功；Direct I/O 不静默降级 buffered。文件 fsync/fdatasync 不保证 create/link/rename 父目录项 durable；跨目录 rename 只有一个原子事务边界，成功 fsync 源或目标任一父目录以及 syncfs 均须刷入整个事务。
- 无有效 commit 的 payload、坏尾、短写和撕裂写均使恢复停在上一合法序列，整个未提交事务不可见。
- checksum 不匹配必须报告并停止，不得跨越损坏继续拼接状态。失败或结果未知的提交不向调用方确认 durable、不追溯撤销已返回错误；恢复按实际持久化记录确定已提交连续前缀末序号`P`与闭合依赖，对首个结果未知的事务`N`，`N`已完整持久化时完整纳入且`P=N`，未持久化时完全不纳入且`P=N-1`，不得任意二选一或部分存在；原`N`调用仍为失败/未知，不得借恢复结果追溯宣称成功。
- 回绕只覆盖已满足 `R` 的区域，epoch、UUID、generation 和序列共同排除陈旧记录。
- checkpoint只能包含已验证持久化提交；提交结果尚未判定时禁止把该事务或更晚事务纳入home、继续业务提交或复用WAL，受控恢复只能在确定`P`后隔离坏尾、按`K=P`执行安全checkpoint并持久化新epoch/锚点和双superblock，完成后才可解栅。
- 重放以事务影子状态整体合并；已包含在 home 的序列跳过，引用计数与 free-space 不得被重复修改。
- 同一 home/WAL 前缀的重复恢复必须得到相同状态。恢复后开新 epoch 前先做安全 checkpoint，避免再次掉电复活坏尾。

## 全局提交栅栏、空间闭包与最终回收

- 坏尾无法按协议完整重写，或任一commit定界写/屏障结果未知，立即在整个实例锁存fence：禁止分配或发布任何更晚sequence、所有后续业务commit和任何后续durable成功，不以“无关文件/目录”豁免，也禁止checkpoint越点和R推进。只有受控恢复器确定`P`、隔离坏尾、在`K=P`安全checkpoint并持久化新epoch/锚点和双superblock后才可显式解栅，解栅后下一新事务使用`P+1`；无关BIO成功、重试、thaw或重复同步均不能清fence。
- T09～T11必须对首个结果未知的事务`N`的两个分支验证：栅栏期间无关N+1失败，既无commit/可见状态也无durable回应；若`N`实际完整持久化，则`P=N`，解栅后下一新事务为`N+1`；若`N`未持久化，则`P=N-1`，旧epoch完全隔离后，新epoch的下一新事务可使用`N`。禁止的是旧epoch内复用未知编号、同epoch重号或跳号，不是永久禁用一个从未提交的序号；原`N`调用仍为失败/未知，不得追溯改成功。errseq_t的seen通知与RAFS sticky卷/文件健康位分离，健康位不解锁即持续影响后续durable确认。
- 任何可见修改前预留数据、最大COW元数据、目录/树分裂、orphan/final-free、allocator/free-space自身COW、ref overflow和完整WAL；证明free-space递归上界。abort等I/O静止后归还，unknown保留到恢复判定，retry独立预留，组提交逐事务可解释。
- `K<C` checkpoint保留并发后续提交、旧/新根和WAL；盘满删除仍需COW/WAL，不得形成删除—checkpoint空间递归。独立有限应急预留只供回滚/必要应急提交、解链/final-free、恢复checkpoint/epoch，不供普通写，耗尽则只读并离线fsck，且任何应急提交不得绕过全局fence。T07/T09～T11/T20验收安全点前后实际最终回收和再分配。
- nlink为0后的FD、VMA、在途DIO/BIO/writeback均阻止物理回收；崩溃恢复按持久orphan幂等完成final-free，不泄漏、不提前复用。洞/unwritten/部分块/truncate扩展读零并做跨对象canary；首版候选不支持FITRIM/mount discard，未来discard也只能在final-free及旧home/WAL安全点后发出，绝不用于读零保证。

## 风险与后果

| 风险或代价 | 缓解与待验证点 |
| --- | --- |
| 双 superblock 和 COW 增加写放大 | 用原生块层事件证明顺序，再评审合并屏障；不得为性能省略必要持久化。 |
| 有界 WAL 在 checkpoint 失败时写满 | 保留日志并停止新写，返回明确错误；禁止覆盖未 checkpoint 提交。 |
| 设备 flush/FUA 语义不一致 | 能力探测、模拟故障和真实设备验证；设备违例不得被计为文件系统成功。 |
| 多块 commit 撕裂或旧记录伪装 | 完整长度、epoch、序列链与 checksum 联合验证，不假设扇区原子性。 |
| 引用溢出和删除顺序错误导致空间泄漏/早释放 | 饱和溢出对象、同事务根与引用更新、INV-REF 故障测试。 |
| 首版预留字段增加实现成本 | 先实现读写、校验、恢复与迁移测试；不能仅保留无法解释的魔法数。 |
| 不兼容镜像被旧工具误写 | 打开前协商特性，拒绝自动恢复和自动清位，提供明确诊断。 |
| 恢复停顿可能丢失已回应但未读取到的提交 | 将其作为存储损坏显式上报，绝不跳记录或声称无数据损失。 |
| 全局fence使无关业务也停止 | 这是防止越过未知序号的必要可用性代价；记录首次未知点，只有受控恢复器完成坏尾隔离、安全checkpoint、新epoch和双superblock发布才可解栅，不能按文件绕过。 |
| 完整预留与应急空间降低可用容量 | M0公开最坏COW/递归上界、水位和OOM/ENOSPC行为；T07/T09～T11/T20验证账目，普通写不得侵占恢复出口。 |
| 离线新镜像迁移需要额外容量和人工切换 | 保留源哈希和回滚窗口，目标未验收不发布；明确跨镜像切换非原子，不能为了宣传在线/原子而改走未评审原地迁移。 |
| 序号/地址耗尽导致只读终态 | 提前监控水位并规划离线扩宽；禁止回绕复用，以可诊断停机换取不覆盖历史/不泄露旧对象。 |

## 备选方案的重评条件

- 若工作负载证明 ordered 数据语义不足，可评估完整数据 journaling，但须新增性能、写放大和恢复 ADR。
- 若双 superblock 双写成为瓶颈，可提出单写加其他持久化锚点方案，但必须形式化证明旧副本恢复时不会复用必要 WAL。
- 若首版决定取消快照能力，仍须评审保留根和引用模型的成本；不得在未迁移旧镜像的情况下删除这些格式语义。
- 若改为全 append-only 格式，应重新评估清理器、空间耗尽和恢复时间，而非局部替换 WAL。

## 验证计划

1. T06 即为快照根、快照描述符、commit/snapshot sequence 字段及每种元数据和溢出引用对象验证编解码、固定向量、类型、generation、长度、checksum 与畸形输入。
2. 用模拟块设备在数据、payload、commit、home、superblock A/B 和 WAL 覆盖前后逐点注入短写、撕裂、flush/FUA 错误。
3. 对T07/T09验证ordered、直接I/O、同步API、完整预留与引用生命周期；对T10验证坏尾/恢复原子性，对T11验证checkpoint/回绕、orphan/final-free及旧home/WAL引用不提前释放，对T22验证组合故障与重复恢复；T18验收完整用户快照，T20验收GC和最终再分配。
4. 每个恢复场景连续运行至少两次，并比较末序列、目录树、快照根、引用计数和 free space；再在恢复后提交新事务。
5. 对首个结果未知的事务N注入故障，在N实际完整持久化/未持久化两分支均证明栅栏期间无关N+1失败，且无commit、无可见状态、无durable成功；受控恢复完成坏尾隔离、安全checkpoint、新epoch和双superblock发布后，两分支均从P+1继续，分别验证下一新事务N+1与N，且原N调用不追溯改成功；另验证单superblock失败不推进R。
6. T06/T27验证未知三类feature bits、dirty WAL+未知RO-compat默认拒绝、较新major及离线新镜像迁移；逐阶段核对新旧二进制挂载、源哈希、目标fsck/哈希和重复恢复，旧工具在guard或未知/不兼容feature下拒绝写。
7. 最终持久化与性能证据来自 Linux 原生挂载，FUSE 仅辅助语义调试。
8. T06～T08覆盖序号/地址耗尽、endian/PAGE_SIZE/sector/DIO与32位compat/32位内核独立矩阵；T05/T07/T09～T11注入failslab/OOM/ENOSPC并复核abort/unknown/retry和应急预留。

以上均为验证计划而非通过声明。

## 待评审事项

- 完整字段表、字节序、对齐、固定位置、计数/sequence宽度与最大值；耗尽只读、不得归零重用及离线扩宽已是不可重开的契约；
- checksum 与 commit 链算法、多块 commit 编码，以及 WAL epoch 已暂定位于 superblock 后的编码、更新和最大值；位置及禁止回绕决策不再重开；
- WAL容量/事务上限、checkpoint调度、全局fence状态记录、解栅条件及单副本降级错误；
- 数据/最大COW/allocator自身COW/ref overflow/WAL预留上界、K<C并发水位和应急预留大小；
- 溢出引用对象、orphan/final-free和垃圾回收算法、旧home/快照根保留周期；
- 只读恢复视图、dirty WAL+未知RO-compat逐feature证明、坏尾诊断和人工修复边界；
- 离线新镜像工具、源/目标哈希、人工/外部切换和回滚手册；原地迁移只能另ADR并先审migration guard；
- 内核/arch/PAGE_SIZE/sector/DM-MD-multipath/32位ABI支持矩阵及FLUSH/FUA accept/RO/reject；
- T05～T11/T20/T22/T27的正式验收断言和证据格式。

只有上述事项及主文档的 M0 出口获得明确评审记录后，才能分别将对应字段或流程标记为已批准；在此之前不得宣称格式冻结或架构获批。
