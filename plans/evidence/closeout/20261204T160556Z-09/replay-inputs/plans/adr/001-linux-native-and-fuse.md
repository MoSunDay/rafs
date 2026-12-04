# ADR 001：Linux 原生挂载路径与 FUSE 原型

> 状态：**规划草案 / 待评审**。本 ADR 记录暂定技术方向，不表示决策已批准、原生实现已完成或性能已验收。

## 背景

项目需要持久化元数据、WAL、快照兼容的 COW 语义以及可复现的崩溃一致性验证，并最终与 ext4 做性能比较。挂载路径会直接影响页缓存、写回、目录原子性、块层 flush/FUA、错误传播和并发行为，因此不能把这些差异留到验收阶段再处理。

FUSE 有利于快速迭代用户态元数据逻辑和故障脚本，但其额外上下文切换、请求穿透、内核/用户态缓存分工及挂载配置会改变性能与持久化语义。FUSE 的原型结果不能替代 Linux 原生路径的 ext4 性能验收。

关联：[需求契约](../001-requirements-and-contracts.md)、[架构与日志基线](../002-architecture-and-journal.md)、[ADR 002](./002-on-disk-format-and-wal.md)、[TODO](../TODO.md)、[证据登记](../evidence/README.md)、[交付保证](../006-delivery-assurance.md)。

## 选项

1. **仅原生内核路径**：直接实现最终挂载和块 I/O，语义最接近目标，但早期调试和内核故障成本高。
2. **仅 FUSE**：原型速度快，但无法满足最终原生性能与内核写回验证要求。
3. **FUSE 原型 + 原生最终路径**：共享格式规范和故障场景，分别实现适配层；原生结果作为唯一最终验收依据。
4. **长期双后端同等支持**：可复用较多代码，但测试矩阵、语义差异和维护成本显著增加。

## 暂定决策

采用选项 3：**Linux 原生挂载是最终路径，FUSE 仅作原型和语义对照**。磁盘格式、事务不变量和恢复规范保持后端无关，但块屏障、页缓存、写回和系统调用验收必须在原生路径重新验证。

- FUSE 原型不得被标记为最终架构或生产挂载方案。
- 任何 FUSE 吞吐、延迟或 ext4 对比都只能作为原型观察，不能满足 ext4 性能验收门槛。
- 最终性能报告须注明原生内核版本、挂载选项、块设备、缓存与工作负载，并与同条件 ext4 比较；本 ADR 不预设未评审的性能数值。
- 若原型与原生行为冲突，以经评审的持久化契约和原生块层事实为依据修正共享规范，不得为保留原型结果而放松不变量。

### 原生并发与挂载生命周期附加决策

以下与[002第8.1节](../002-architecture-and-journal.md#native-kernel-lifecycle)为同一决策，不在FUSE路径降低要求；T02/E02形成矩阵、T04/E04评审，T05/T07～T12/T27验收：

- M0冻结每个“系统调用—VFS分派/generic helper—RAFS callback—errno”入口，含statfs/statvfs、llseek、readdir、open flags、RWF、splice/sendfile和io_uring；高级功能可稳定拒绝，但缺callback/helper默认行为不得意外成为支持语义。T08/T27对声明支持项不得skip/xfail/exclude。
- 暂定锁序以VFS生命周期规则为外层：`s_umount`/freeze不得被inode/folio/RAFS锁反向获取，其余依次为inode、mapping invalidate、folio、transaction、allocator、WAL；workqueue flush和BIO等待不得持外层锁，完成回调不反向等待。任何DIO/fault/writeback/checkpoint例外须另证无环。
- reclaim/evict/writeback正确处理`I_FREEING`、RCU宽限和orphan/final-free；FD、VMA、在途DIO/BIO/writeback持有期间不得物理回收。写回/reclaim/恢复使用GFP_NOFS，预分配事务/bio/work item，failslab/OOM可回滚；有限应急预留只用于abort/必要应急提交、恢复、解链/final-free和安全checkpoint/epoch。
- 单卷仅一个RW allocator/WAL owner；bind共享同一superblock和实例，独立RW挂载同卷必须`EBUSY`，不得借设备别名或第二页缓存绕过。独立RO只有满足纯内存恢复和缓存一致性规则才允许。
- remount-ro区分正常排空与EIO/未知提交紧急RO；后者保留全局WAL fence。内部freeze/thaw的嵌套、所有权和EIO/未知状态复用VFS状态机，thaw不清健康锁存。首版候选不支持用户`fsfreeze(FIFREEZE/FITHAW)`并稳定`EOPNOTSUPP`，若M0改选支持须补完整矩阵；快照不得暗中依赖fsfreeze，应用quiesce也不等于该ioctl。
- umount先阻止新入口并排干内部BIO/DIO/writeback/WAL/workqueue，再销毁superblock/关闭设备；分离挂载后FD/VMA仍可持有实例，umount成功不表示它们消失，lazy/force/失败重试须分别验收，禁止UAF和提前回收。

## 理由

- 原生路径能直接验证 VFS 的 fsync/fdatasync/syncfs、rename、写回错误和目录原子性。
- 原生块层可明确发出并追踪 preflush/FUA，避免把 FUSE 守护进程的成功回复误当作磁盘持久化。
- FUSE 仍可在早期提供较快的格式迭代、故障定位和用户态调试环境。
- 共享测试语料而分开验收，能减少重复设计，同时避免性能结论跨层外推。

## 后果

正面后果是最终语义和性能证据来自真实目标路径，原型又保留较快反馈。代价包括：

- 需要内核崩溃防护、版本适配、模块调试和更严格的内存安全检查；
- 两个后端的缓存和错误语义可能不同，必须维护显式差异表；
- 共享格式代码不能隐含用户态锁、地址空间或同步 I/O 假设；
- FUSE 已通过的测试仍须在原生后端重跑，整体测试成本增加；
- 原生实现未就绪前，不得用原型结果宣告架构或性能验收完成。
- 严格锁序、NOFS预分配和应急预留会增加内存占用、实现复杂度及故障测试矩阵，不能为降低OOM/ENOSPC而绕过WAL fence或预留闭包。
- 单卷单RW owner限制了同卷多实例部署，bind共享又要求统一缓存/错误状态；不支持fsfreeze会减少运维编排选项，快照和备份工具必须使用明确的sequence/quiesce协议，不能隐式假定该ioctl存在。
- FD/VMA可能延长umount后的资源生命周期，运维文档须区分命名空间分离与设备最终关闭；强制快速卸载不得以UAF、丢在途BIO或提前复用extent为代价。

## 备选方案及保留条件

- 若目标转为纯研究原型，可重新评估仅 FUSE，但须同步修改项目验收目标。
- 若内核适配证明风险不可控，可阶段性延期原生实现，但不能将 FUSE 静默提升为最终路径。
- 若长期双后端确有需求，应另立 ADR，定义相同语义、独立性能门槛及持续维护责任。

## 验证计划

1. 对同一磁盘镜像，在原型和原生路径运行格式校验、事务恢复和快照引用语义对照。
2. 在原生路径验证数据写、WAL payload、commit、FLUSH/FUA 和 checkpoint 的事件顺序及错误返回。
3. 用模拟块设备执行 T09～T11/T22 的断电点矩阵；FUSE 结果仅作辅助诊断。
4. 验证 fsync/fdatasync/syncfs 与 rename 的持久化及原子性，而非只验证系统调用存在。
5. 在同一设备和工作负载下比较原生实现与 ext4，公开全部配置和失败结果，不引用 FUSE 数字替代。
6. T07/T08逐入口验证VFS/helper/callback/errno、目录图/dentry/readdir、RWF/splice/io_uring及支持项零排除；以lockdep、failslab/OOM、reclaim/writeback压力验证锁序和NOFS回滚。
7. T09～T12在freeze/remount-ro/umount各阶段注入EIO和未知commit，验证全局fence、在途BIO/VMA/workqueue生命周期及恢复；T27覆盖bind/独立RW拒绝、平台/compat与长稳重挂。

上述均为计划，不表示测试已执行或通过。

## 待评审事项

- 目标内核版本范围、原生实现载体与调试/发布流程；
- FUSE 与原生共享的格式库边界及禁止共享的运行时假设；
- 性能工作负载、缓存条件、对照挂载选项和验收阈值；
- 内核故障下的测试隔离、故障设备模型和证据保存格式；
- 双后端阶段何时结束，以及谁负责批准最终路径切换；
- 全量VFS入口矩阵、目标内核/arch/PAGE_SIZE/ABI与DM/MD/multipath支持范围；
- inode/folio—RAFS锁—s_umount/freeze/workqueue完整锁序图和例外证明；
- NOFS预分配、failslab/OOM故障点、应急预留大小及reclaim/RCU/orphan生命周期；
- 单卷owner身份、bind/RO缓存策略、用户fsfreeze是否支持及nested freeze/thaw/remount/umount错误矩阵。
