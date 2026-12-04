# 002：架构、磁盘格式与日志设计基线

> 状态：**规划草案 / 待评审**。本文是供实现前评审使用的设计基线，不表示架构已经获批、格式已经冻结、代码已经实现或测试已经通过。所有具体常量均留待 M0 决策。

## 1. 文档导航

- [README](README.md)：项目目标与使用边界。
- [TODO](TODO.md)：工作项和测试编号的总入口。
- [证据登记](evidence/README.md)与[交付保证](006-delivery-assurance.md)：既有T/E证据槽位及发布复核入口。
- [001：需求与持久化契约](001-requirements-and-contracts.md)。
- [003：韧性、修复与灾难恢复](003-resilience-and-recovery.md)。
- [004：快照与时间回溯](004-snapshot-and-time-travel.md)。
- [005：性能验收与发布门禁](005-performance-and-release.md)。
- [ADR 001：Linux 原生挂载路径与 FUSE 原型](adr/001-linux-native-and-fuse.md)。
- [ADR 002：磁盘格式、有界 WAL 与 COW 预留](adr/002-on-disk-format-and-wal.md)。

## 2. 目标与约束

本基线覆盖 Linux 挂载路径、持久化元数据、快照兼容预留、有界 WAL、崩溃恢复和格式演进。目标是让实现者能据此拆分模块与测试，而不是提前宣称某组参数已经最优。

- **最终路径是 Linux 原生挂载**。最终功能、崩溃一致性和性能验收均须在目标内核的原生实现上执行。
- **FUSE 只用于原型验证**，可用于探索元数据语义和故障模型；FUSE 数字不得作为 ext4 性能验收证据，也不得外推原生路径的延迟、吞吐或并发能力。
- 首版磁盘格式即保留快照根、commit sequence、extent 引用生命周期和引用计数溢出表示，避免以后为快照或 COW 破坏性重写格式。
- 数据块不进入内容日志，采用类似 `data=ordered` 的持久化顺序；元数据以 WAL 提交，home/checkpoint 以 COW 方式发布。
- 未提交事务在磁盘恢复视图中完全不可见；运行中内存视图也只能原子发布整个事务，不能暴露半次目录或引用更新。
- 存储返回短写、I/O 错误或 flush/FUA 错误时不得伪报成功，不得跳过损坏记录继续恢复。

## 3. 术语与可追踪不变量

| 术语 | 含义 |
| --- | --- |
| home | WAL 之外的持久化文件系统状态，包括 checkpoint 根及其可达元数据。 |
| `H` | 某个 home 已包含的最高连续 commit sequence。 |
| `C` | 已知持久化且连续的最高 commit sequence；恢复判定后设为`P`。 |
| `P` | 恢复扫描确定的已提交连续前缀末序号；安全checkpoint以`K=P`使`H=P`，解栅后下一新事务使用`P+1`。 |
| `R` | 已允许复用的 WAL 边界；其之前的记录不再需要用于恢复。 |
| 事务 ID | 标识一次事务全部 payload 与唯一 commit record 的 ID，不等同于提交顺序。 |
| commit sequence | 提交时分配的持久化全序编号，恢复只接受从 home 后继开始的连续序列。 |
| 持久域 | 设备完成写缓存刷新后，掉电仍应保留的存储域，以设备实际协议为准。 |

实现和测试至少须能断言以下不变量：

- **INV-SEQ**：已提交序列连续；commit record 将事务 ID、序列、payload 范围和校验链绑定；同一epoch不得重号或跳号，恢复解栅后的续写后继由`P+1`确定。
- **INV-ATOMIC**：一个事务要么完整恢复，要么完全不恢复；无 commit record 的 payload 不得发布。
- **INV-ORDER**：凡元数据将某数据 extent 变为可达，其数据内容必须先于该元数据 commit record 进入持久域。
- **INV-DURABLE**：只有第 6 节所选定界模式的全部相关写及设备 FLUSH 或 PREFLUSH+FUA 成功后，才可向等待方报告持久化成功。
- **INV-CHECKPOINT**：`H <= C`，checkpoint 不得包含未持久化、结果未知或部分写入的事务。
- **INV-RETAIN**：在任何 commit 被 checkpoint 覆盖前，其恢复所需 WAL 不得复用；checkpoint 不得越过持久化提交。
- **INV-REPLAY**：从同一 home 与同一 WAL 前缀重复恢复，得到同一合法末序列和同一逻辑状态。
- **INV-REF**：任何仍被 home、WAL 已提交状态、持久化快照根、orphan或运行时FD/VMA/DIO/writeback持有的 extent 都不得进入可分配集合。
- **INV-FENCE**：坏尾不可安全重写或任一commit未知后，在受控恢复器确定`P`并完成坏尾隔离、安全checkpoint、新epoch和双superblock发布前，禁止分配或发布任何更晚sequence，禁止所有后续业务提交和任何后续durable成功，无“无关事务”例外；解栅后下一新事务使用`P+1`。
- **INV-RESERVE**：事务可见修改前，数据、最大COW元数据、allocator/free-space自身COW、ref overflow与WAL均已有可回滚预留；unknown的账目直到恢复判定才可处置。

## 4. 磁盘格式基线

### 4.1 双 superblock、身份与特性协商

磁盘保留 A/B 两份 superblock。每份至少具有：

- 文件系统 UUID、superblock 类型、各自 generation 和校验和；
- 格式 major/minor 版本、元数据校验算法标识、逻辑块与 WAL 位置描述；
- compatible、incompatible、read-only-compatible 三组 feature bits；
- home 根、`H`、WAL 有效窗口和恢复扫描锚点；WAL epoch 暂定位于 superblock 后的专用记录，由 superblock 锚定其位置与校验关系，不重新打开位置决策；
- 对关键布局字段的长度或边界校验，避免短读和恶意长度导致越界。

generation 用于识别同一代替换中的新旧副本，不能代替内容校验和。选择副本前必须独立验证 UUID、类型、版本、长度和校验和；最高 generation 但校验失败的副本不得使用。generation禁止回绕；耗尽后相关对象/卷进入只读终态，只能按M0冻结的离线扩宽迁移继续，不得归零重用。

未知特性的处理规则如下：

| 检测到的未知位 | 挂载规则 |
| --- | --- |
| incompatible | 拒绝挂载，包括只读挂载；报告缺失能力。 |
| read-only-compatible | 干净且可忽略时只允许只读使用；若存在dirty WAL，默认连只读恢复视图也拒绝，除非该feature规范明确证明旧恢复器可安全纯内存重放且测试通过；禁止WAL写回、checkpoint、修复或清除该位。 |
| compatible | 仅在“兼容位”的契约保证可忽略时继续使用，并保留该位；写回不得破坏其关联结构。 |
| 任一不受支持的格式 major 版本 | 拒绝打开，不按旧布局猜测或自动降级。 |

只读挂载若需要恢复，只能在具备纯内存重放能力时提供恢复视图；否则明确拒绝，不得为了“方便挂载”写盘。未知位不得被静默清除。上述dirty WAL例外必须逐feature登记到T02/E02和T06/E06，不能由“read-only-compatible”名称推定恢复安全。首版还须保留一个旧实现可识别的migration guard：一旦置位，旧二进制在恢复或布局写之前拒绝写；具体原地迁移不在首版许可范围内。

### 4.2 元数据的公共自描述要求

以下每类持久化对象都必须带**对象类型、generation、长度和校验和**，并在适用处携带格式版本或所属事务序列：

- inode：链接、大小、时间、权限以及 extent 树根或内嵌 extent 的引用；
- 目录：目录项块、索引节点及其父级校验关系；
- extent：逻辑到物理映射、物理范围描述、树节点和快照共享信息；
- allocator/free space：空间树、保留状态、释放记录和 checkpoint 根；
- 快照元数据：快照 ID、不可变根、创建/删除序列、被引用根集合；
- superblock、WAL payload/commit record 和引用计数溢出对象。

generation 的精确定义按对象固定：superblock 用于副本换代，COW 元数据用于识别旧块复用，WAL 用于区分 epoch/过期记录。校验和覆盖类型、generation、长度和 payload，校验字段自身按格式规范排除或置零。类型或 generation 不符合预期时必须按损坏处理，不能只凭校验和接受旧块。

### 4.3 表示边界与设备能力矩阵

- generation、WAL epoch、commit/snapshot sequence、inode/目录cookie代际均有固定宽度和**耗尽终态**。所有`H+1`、恢复后继`P+1`、generation+1、epoch+1和sequence+1先检查；最大值后禁止相关业务提交并把对象/卷置为只读，checkpoint、开新epoch或重挂不得把这些序号归零，只能经离线扩宽迁移继续。恢复在`H==MAX`时不得计算回绕后继，后出现记录按损坏拒绝；`P==MAX`时不得发布`P+1`。
- `LBA+len`、RAFS块到sector换算、`offset+len/i_size`、`pgoff+pages`、d_off和内核/用户结构窄化统一使用checked-add/convert；溢出在分配、BIO、内存发布之前按T02矩阵返回`EINVAL/EFBIG/EOVERFLOW/ENOSPC/EIO/EROFS`，不得截断、部分发布后报错或把0当作新起点。
- 磁盘整数固定little-endian，主机读写必须显式转换。M0支持表逐行列出kernel版本、arch、内核PAGE_SIZE、RAFS block、logical/physical sector和DIO地址/偏移/长度对齐及公开查询方式；4K/16K/64K页、big-endian、不同sector组合逐项接受或拒绝，不能从“能编译”推断支持。T06/T07/T08含最大值、跨页/跨sector和未对齐负例。
- 32位用户ABI的compat结构、off/time/ino/d_off/iovec/ioctl在64位内核单独验收；32位内核另列支持行，含`unsigned long/pgoff_t`和原生ABI边界，二者不得共用“通过”结论。
- 裸盘、DM、MD、multipath逐层记录cache和FLUSH/FUA/PREFLUSH传播。仅验证FLUSH时使用普通写+FLUSH；另行验证FUA与preflush覆盖时才允许PREFLUSH+FUA。不能证明前置刷新能力的组合拒绝RW，仅在无需恢复写且可纯内存重放时RO，否则reject；multipath所有路径及切换后能力均须一致，运行中降级先停止RW再复核。
- 首版候选不支持`FITRIM`和mount `discard`，分别稳定`EOPNOTSUPP`和挂载拒绝。洞、unwritten、部分块及truncate扩展由映射语义保证读零，新分配/重分配在发布前清零并用跨对象canary验证；任何未来discard只能在final-free提交和旧home/WAL保留条件满足后发出，discard内容不确定，绝不参与读零证明。

### 4.4 首版即保留的快照与 extent 引用模型

- 可写头部与快照描述符分离；每个持久化快照根从首版格式就有固定类型、generation、校验和及创建时的 commit sequence。
- 快照创建、删除与根集合变化都在事务中提交。创建提交后，崩溃恢复必须能找到完整快照根；删除提交后，不得再因重放而复活。
- extent 生命周期为“空闲 → 事务保留 → 已分配但未提交 → 已提交可达 → 快照共享/orphan持有 → final-free已提交 → 安全复用”。未提交保留不能对其他分配者可见。
- 创建快照或共享根时增加引用；删除快照、替换映射或删除 inode 时减少引用。每次引用变化须与其对应根/命名空间更新同属一个原子事务；rename-over/unlink只原子提交命名空间解链、nlink与必要orphan记录，不能借此立即修改可分配集或物理释放。
- nlink为0但仍有FD、VMA、在途DIO/BIO或writeback持有时保留orphan及全部extent；最后持有消失后提交final-free。只有该释放已持久化，且不再被需保留的旧home/WAL/快照恢复路径引用，物理extent才可重新分配。崩溃不继承运行时持有，恢复器按orphan记录幂等完成final-free，既不泄漏也不提前复用。
- 基础计数达到饱和值时**禁止回绕、静默截断或继续覆盖计数**。格式预留带类型、generation 和校验和的溢出计数对象；进入饱和态前，事务必须先持久化溢出对象的转换和真实宽计数。
- 溢出对象无法分配或写入时，整个事务在 commit record 之前失败，返回空间或 I/O 错误，不提交半次引用变化。饱和值、计数宽度及溢出对象布局是 M0 待决策项，但溢出语义不在首版之后补加。

首版若暂未开放快照用户接口，也必须能读写、校验和恢复这些结构；预留不等于已实现完整快照功能。首版格式验收在 **T06** 即覆盖快照根、快照描述符、commit/snapshot sequence 字段和溢出引用对象的编解码、固定向量与畸形输入；**T07/T09/T11** 分别及组合验证根引用固定 extent、删除提交后重放不复活、饱和转换失败不提交，以及旧 home/WAL 引用不提前释放。**T18** 仍负责完整用户快照功能，不能以后者替代或推迟首版格式验收。

## 5. 有界 WAL 与事务状态

WAL 是固定区域的有界循环日志，不允许靠无限增长延迟 checkpoint。记录至少包括事务头/payload、可选分片记录和 commit record。每条记录均带 UUID、WAL epoch、事务 ID、generation、长度、序列相关字段和校验和。

commit record 还须绑定：commit sequence、payload 的完整逻辑范围、前一条已接受 commit 的链校验、payload 汇总校验以及本记录完整校验。不得假定单扇区或多块 commit record 天然原子；恢复须靠完整边界、序列和校验识别撕裂写。

事务持久化状态按以下方向推进：

1. **reserved**：仅在内存保留空间与依赖，尚无持久化可见性。
2. **payload-writing**：数据块和 WAL 元数据正在写，恢复可忽略无有效 commit 的残片。
3. **commit-writing**：最后定界写正在进行；若结果变为未知，立即锁存全局提交栅栏，禁止所有后续业务提交和任何durable成功、checkpoint越点或复用日志，只有受控恢复checkpoint/epoch可按协议推进。
4. **durable**：commit record 及其前置持久化步骤全部成功，可按连续序列恢复。
5. **checkpointed**：已纳入有效 home，但仍须满足双 superblock 的复用条件。
6. **reusable**：对应 WAL 空间可在新 epoch/写位置覆盖。

commit sequence 在事务准备完毕后按 WAL 串行化点分配。提交前中止的事务不占持久化序列；提交结果未知时进入错误恢复流程，不能靠跳过编号制造空洞。

**全局提交栅栏是实例级状态而非事务依赖提示**：坏尾无法按恢复协议完整重写，或任一commit定界写/FLUSH/PREFLUSH+FUA结果未知，立即禁止分配/发布所有更晚sequence、所有后续业务提交及任何后续durable成功，包括与故障无关的文件、目录和组提交成员；同时冻结checkpoint越点与R推进。栅栏一经锁存，后续成功的无关BIO、重试或同步调用不能清除它。只有受控恢复器验证连续前缀并确定`P`、隔离坏尾、在`K=P`完成安全checkpoint并持久化新epoch/锚点及双superblock后，才可显式解栅；解栅后下一新事务使用`P+1`。恢复内部写不走业务durable成功路径，失败则永久保持本次挂载只读。

WAL 空间不足时，先尝试合法 checkpoint。若因错误、只剩单份 superblock 或引用保留而无法推进，则暂停新写事务并返回明确错误；不得覆盖 `R` 之后的记录，也不得把 WAL 已满伪报为持久化成功。

## 6. `data=ordered` 类似语义的提交流程

以下是一个提交事务的规范顺序，只允许两种定界持久化模式：**普通写+FLUSH**，即全部相关普通写完成后执行设备 `FLUSH`；或 **PREFLUSH+FUA 定界写**，即最后的定界写在发出时同时携带 `PREFLUSH+FUA`。后者 preflush 必须覆盖同一 commit 之前的全部相关写，FUA 只保证最后写自身，不能代替此前其他写的刷新。

1. **准备与保留**：在任何可见修改前，一次性保留数据、最大COW元数据（含目录/树分裂、orphan/final-free）、allocator/free-space自身COW、ref overflow对象和WAL全记录/定界写；对free-space COW递归证明有限上界/不动点，尚不分配可见commit sequence。abort须待相关I/O静止后原子归还账目，unknown在恢复判定前不得释放/重用，retry取得新事务和独立预留，组提交逐成员可核对。
2. **写数据块**：把所有将被本事务元数据引用的数据写入新 extent 并等待完成。共享或快照可达 extent 必须 COW，不得就地破坏旧根。
3. **写 WAL 元数据**：追加事务 payload 并等待全部普通写完成；短写即失败，不得补一个 commit record 将残缺 payload 合法化。多块 commit 的先前分块也须在最后定界写之前完整写完。
4. **持久化完整 commit**：模式一将最后 commit 定界写作为普通写发出，等待数据、payload、全部 commit 分块及其他相关普通写完成，再执行覆盖这些写的设备 FLUSH。模式二在所有先前相关普通写完成后发出最后的 commit 定界写并同时携带 PREFLUSH+FUA，preflush 覆盖数据、payload 和同一 commit 的先前分块，FUA 仅持久化最后写。多块 commit 不假设原子，两种模式均须等待最后定界写完整完成及相应屏障成功。
5. **提交完成**：仅在第 2～4 步全部成功后记录 `C`，并唤醒等待该序列的 fsync/fdatasync/syncfs、同步标志写或 `msync(MS_SYNC)`。运行中内存状态可更早原子可见，但其持久化承诺只能从此时开始。
6. **异步 checkpoint**：之后可构造 home；checkpoint 不是每次提交成功的必要条件，WAL 本身已是持久化依据。

组提交可以合并多个事务，但每个事务的原子边界与序列仍可识别，并且组内所有被元数据引用的数据都须纳入同一定界的 FLUSH 或 PREFLUSH 覆盖范围。为了合并而遗漏“无关”文件的数据刷新是不允许的。

### 6.1 错误传播与不确定提交

| 失败位置 | 必须采取的动作 |
| --- | --- |
| 数据或 WAL payload 写/短写（最后定界写发出前） | 不写最后 commit 定界写；事务失败，相关内存发布回滚或保留为可安全重试的未提交状态；只有协议证明坏尾可完整重写才可继续，否则锁存全局提交栅栏。 |
| 最后 commit 定界写、短写、FLUSH 或 PREFLUSH+FUA | 返回错误、标记结果未知并锁存全局提交栅栏；停止全部后续业务提交/durable成功、checkpoint越点和WAL复用，交由恢复判定全有或全无。 |
| checkpoint home 写/FLUSH | 保留完整 WAL 和旧 superblock，不推进 `H/R`；上报后台或同步错误。 |
| 任一 superblock 更新 | 按第 7 节保守保留日志，降级或停止写入，不得假装双副本已推进。 |
| 恢复读或 checksum 错误 | 停在最后合法序列；禁止跳过、截断后静默继续读写。 |

设备在“写已持久化但调用方收到错误”时会造成结果不确定。失败或结果未知的提交不得向调用方确认 durable，不得追溯撤销已返回的错误。恢复必须按实际持久化记录确定已提交连续前缀末序号`P`：对首个结果未知的事务`N`，`N`已完整持久化时完整纳入且`P=N`，未持久化时完全不纳入且`P=N-1`，不得任意二选一或部分存在；原`N`调用仍为失败/未知，不得借恢复结果追溯宣称成功。恢复只接受连续序列与闭合依赖，不得跳过缺口、拼接世代或以恢复结果补造原调用的持久化成功。

原生路径以`errseq_t`的每打开描述seen游标报告写回通知，并以独立RAFS卷/文件sticky健康位锁存首次错误、范围和恢复状态；seen推进只消费通知，绝不清健康位。fsync/fdatasync、syncfs、Direct I/O、O_SYNC/O_DSYNC和`msync(MS_SYNC)`按目标报告相关`EIO/ENOSPC/flush`；若健康锁存使durable条件不成立，即使通知已seen或后续无关I/O成功，重复同步仍失败。健康位仅在恢复协议完成并有明确管理/修复记录后解除。

## 7. checkpoint、双 superblock 更新与日志复用

设待 checkpoint 的序列为 `K`，必须先验证 `K <= C`，且 `K` 之前的所有 commit 均完整持久化。保守更新顺序为：

1. 以 COW 构造仅含提交 `<= K` 的 home；更晚提交留在 WAL，不得混入。
2. 写齐 home 的 inode、目录、extent、allocator、引用计数及快照根，等待全部相关普通写完成。
3. 向非当前副本写 superblock，令其 `H=K`、generation 递增并指向新 home。普通写+FLUSH 模式须等待 home 与该 superblock 等全部相关普通写完成，再执行设备 FLUSH；PREFLUSH+FUA 模式须让最后的 superblock 定界写在发出时同时携带两种标志，preflush 覆盖同一 superblock 之前的全部 home 及相关写，FUA 只保证该最后写自身。最后写完整完成且相应屏障成功后，才确认该副本。
4. 再更新另一副本到兼容的 `K` 状态和更高 generation，并独立遵守第 3 步的两种模式之一；只有相应定界完成才确认第二副本。
5. 仅在两副本均成功后，才允许把复用边界推进到由两副本共同覆盖的安全点。若复用边界或 WAL 锚点需要持久化，其最后定界写同样只能选择普通写完成后 FLUSH 或 PREFLUSH+FUA；所有要求的定界写与屏障成功后，才可覆盖旧 WAL。
6. 若第 3 或第 4 步任一副本失败，`R` 最多按两副本中较旧的 `H` 推进，通常为原值；保留旧 home 所需的全部 WAL，并停止可能耗尽日志的新写。

因此安全复用条件不是“最新 superblock 已写入”，而是：**两份已持久化副本中的任意一份被选作恢复起点时，被复用区间都不再是恢复到已承诺状态所必需的**。只有单副本可读时不得主动推进复用边界；修复副本也必须遵守同样的持久化顺序。

checkpoint 可在崩溃前只完成任意一步。恢复选择合法 superblock 后，依靠未复用 WAL 仍可重放；不得根据一个高 generation 但 home 不完整的副本截断日志。

**checkpoint的空间与并发闭包**：允许`K<C`时，home只固定`<=K`的allocator/root视图，`>K`提交及并发COW继续留在WAL；预留必须同时覆盖旧/新home、free-space自身COW、overflow、并发事务和保留WAL，不能把`>K`分配或释放混入K。高水位在预留不足前暂停新业务而非越过R。盘满时，删除/缩容、orphan final-free、WAL和checkpoint仍可能需要元数据COW，故M0必须设置独立有限应急预留，只服务回滚、解链/最终回收和恢复checkpoint/epoch；禁止“删除等checkpoint、checkpoint又等删除”的递归，预留也不足时转只读并由离线fsck退出。T07/T09～T11/T20须验证`K<C`并发、abort/unknown/retry账目、盘满删除和安全点后实际再分配，而非只检查理论空闲数。

## 8. 系统调用与日志提交契约

- **write/mmap 写回**：普通返回不承诺掉电持久化。写回可提前写数据，但只有经过第 6 节顺序提交后，才具备持久化保证。
- **O_DIRECT**：第一阶段支持适用的直接读写；缓冲区地址、文件偏移和长度必须满足公开的文件系统/设备对齐约束，不支持或未对齐请求返回文档化的 `EINVAL/EOPNOTSUPP` 等适用错误，禁止静默降级为 buffered I/O。Direct I/O 本身不额外确认 durable，其数据、读取所需元数据、同步与累计错误语义由 T07/T09 按本节验证。
- **fsync(file)**：刷新目标文件全部必要脏数据和文件元数据，提交或等待目标及其 WAL 前序依赖到最后定界写持久化后返回。`fsync(file)` 与下述 `fdatasync(file)` 均在契约上不保证 create/link/rename 的父目录项 durable；即使共享事务偶然一并落盘，也不能替代父目录 fsync。
- **fdatasync(file)**：保证数据和读取数据必需的元数据（如大小、extent 与必要代际）持久化，可省略非必要时间戳；若与必要变化同处一个事务，可额外交付，不能为省略而破坏原子性，也不替代父目录同步。
- **O_SYNC/O_DSYNC**：每次成功写返回前，`O_SYNC` 持久化实际写入数据及该写修改的全部文件元数据，`O_DSYNC` 持久化实际写入数据及后续正确读取所需元数据；短写只覆盖实际返回部分。两者均不替代 create/link/rename 后的父目录 fsync。
- **msync**：只有 `msync(MS_SYNC)` 成功才确认相应共享脏页及后续正确读取所需元数据 durable；`MS_ASYNC`、其他不等待写回完成的调用和 `munmap` 均不是 durable 确认，也不替代父目录同步。
- **目录 fsync/syncfs**：目录 fsync 持久化该目录命名空间事务及前序依赖，不自动同步每个文件的数据。跨目录 rename 是单一事务，成功 fsync 源或目标任一父目录都必须刷入整个 rename 事务；syncfs 成功必须刷入该挂载的全部相关脏状态及整个 rename 事务，并报告相关累计写回、提交、flush 或降级错误。
- **rename 与安全替换**：源/目标目录项、inode链接/nlink、被移动目录`..`、所有受影响父目录nlink/时间及必要orphan记录必须属于一个事务，只能有一个原子提交边界；物理extent不在rename-over/unlink时立即释放，等待第4.4节持有闭包后的final-free。self/同inode硬链接no-op及ancestor、类型、`.`/`..`错误矩阵由T02冻结并由T07/T08验证，负dentry与目录cookie按001契约失效/保持。普通rename返回不等于掉电持久化，恢复只能看到改名前或改名后完整状态。安全替换须先写并`fsync(temp)`，rename后再fsync父目录；跨父目录时可成功fsync源或目标任一父目录，但文件内容同步与父目录命名空间同步不可互相替代。

fsync 等待目标序列也意味着其 WAL 前序已经持久化。并发后续写入不必被无意纳入，但实现若纳入，仍须满足相同顺序与错误语义。Direct I/O、`O_SYNC/O_DSYNC` 写、`msync(MS_SYNC)`、fsync/fdatasync/syncfs 均须传播相关 `EIO/ENOSPC/flush` 和累计写回错误，成功返回不得掩盖此前影响本次承诺的失败。

<a id="native-kernel-lifecycle"></a>
### 8.1 原生内核锁序、内存压力与挂载生命周期

以下均为M0待评审设计，须由[001的VFS分派矩阵](001-requirements-and-contracts.md#31-m0-vfs-入口分派与拒绝矩阵)逐入口落实；generic helper不得成为跳过RAFS锁序或错误验收的旁路。

- **唯一锁序图**：在VFS要求处，`s_umount`/freeze是外层生命周期门，禁止持inode/folio/RAFS锁反取；其后暂定依次为inode `i_rwsem`、mapping invalidate锁、folio锁、RAFS transaction预留锁、allocator锁、WAL空间/sequence锁，释放反向。事务不得持WAL/allocator锁等待folio、用户内存或workqueue；BIO完成回调只在更小私有锁下记账并排队。任何需要例外的DIO、page fault、writeback或checkpoint路径必须在M0图中另列并证明无环，T07/T08以lockdep/lockstat和故障压力验收。
- **workqueue与写回**：flush work、drain和同步等待均在最外层锁释放后执行；写回可按上述方向拿folio后进入transaction，但commit完成不得反向等待需要这些锁的任务。reclaim/evict只接受可`igrab`的活inode，处理`I_FREEING/I_WILL_FREE`，先在writeback/orphan/final-free之间转移持有，再在RCU grace period和最后内存引用后释放内存；不得从RCU回调直接执行递归RAFS分配或设备等待。
- **缓存一致性**：DIO重叠范围前后按001契约写回/失效，page fault拿folio后重检i_size；truncate、page_mkwrite、write_begin/end与writeback共用锁序和预留。orphan等待FD、VMA、在途DIO/BIO/writeback全部消失后才final-free，evict/umount不能冒充这些持有已经消失。
- **GFP/OOM**：writeback、reclaim和故障恢复路径使用`GFP_NOFS`或等效NOFS作用域，禁止递归进入RAFS分配；事务、bio、work item、orphan/final-free和恢复记录在进入commit前预分配。T05/T07/T08以failslab逐点及OOM验证commit前`ENOMEM`回滚、预留不泄漏、已提交状态不半发布；独立应急预留只供abort/必要应急提交（回滚记录、恢复栅栏、解链/final-free和安全checkpoint/epoch），不为普通写兜底或绕过全局fence，commit后不得再依赖可能失败的分配才能记账。
- **单卷写所有权**：设备holder与UUID/代际共同保证单卷只有一个RW allocator/WAL owner。VFS bind必须通过共享superblock得到同一实例、同一页缓存/锁/日志；同卷独立RW挂载必须`EBUSY`拒绝，不能创建第二allocator或WAL，设备别名/DM重复身份也须检测。独立RO若不能共享同一实例且需纯内存重放，其缓存一致性须单列，否则拒绝；不得以RO副本绕过唯一RW owner。
- **remount-ro与freeze**：正常remount-ro先拒绝新写、等待在途提交/写回和workqueue达到已知点，再发布RO；EIO/未知提交走紧急RO，保留全局fence和诊断，不伪报干净同步。内部freeze/remount共用VFS状态机，嵌套freeze/thaw按目标内核固定为受所有权计数或`EBUSY/EINVAL`拒绝，RAFS不得另设会失衡的计数；EIO/未知时freeze不得报告一致性点，thaw不清fence/sticky健康。首版候选不支持用户`fsfreeze(FIFREEZE/FITHAW)`，须稳定`EOPNOTSUPP`并做负向测试；若M0改为支持须补完整矩阵。无论选择如何，快照只能绑定已提交sequence和必要同步，**不得暗中依赖fsfreeze**，T26的应用quiesce也不等于该ioctl。
- **umount**：先阻止新入口并冻结提交，再等待/取消内部BIO、DIO、writeback、WAL定界和workqueue（取消只阻止未开始工作，已发BIO仍须等待完成），最后才关闭设备与销毁superblock。FD/VMA可继续持有已分离挂载，umount返回不等于它们消失；其inode/orphan和设备生命周期必须保持到最后释放，lazy/force/失败重试的M0语义分别验收，禁止UAF、提前final-free或在BIO完成后访问已销毁队列。
- T09～T11覆盖freeze/remount/umount与EIO/未知提交的组合和恢复后继续写，T12覆盖只读降级，T27覆盖挂载/解绑/重挂长稳；任一未知提交后，除受控恢复checkpoint/epoch外不得出现“为干净卸载而提交新业务序号”的旁路。

## 9. 恢复、回绕与幂等

### 9.1 有界扫描

1. 在不写盘的情况下校验两份 superblock，先做版本/feature 协商，再选择合法 home；任一未知 incompatible 位都阻止恢复写回。
2. 从该 home 的 `H` 和 WAL epoch/锚点开始，只扫描有界有效窗口。旧 epoch、错误 UUID、越界长度或错误 generation 的记录不能成为新状态。
3. 按 `H+1` 起逐条验证事务 ID、连续 commit sequence、前序链、payload 完整性和 checksum，并在连续前缀终点确定`P`。先构建事务级影子状态，遇到有效 commit 才整体合并；此处`H+1`仅为扫描起点，恢复续写后继按第9.2节的`P+1`确定。
4. 已包含在 home 的序列整体跳过，不重复减少引用或重复释放 extent；较高序列仅按连续顺序应用一次。
5. 第一个不完整或不合法记录定义恢复终点。物理位置靠后的旧记录或疑似新记录都不能用来跨过缺口。

### 9.2 异常尾部规则

- **日志回绕**：只允许覆盖已满足 `R` 条件的区域；epoch、锚点和序列共同排除旧记录。回绕处不能因物理地址变小而误判顺序。
- **坏尾/无 commit 的 payload**：忽略整个未提交事务，停在上一合法 commit sequence。
- **短写**：即使设备未报错但长度不足，也按不完整记录处理；不能默认剩余字节为零或旧值。
- **撕裂写**：任一组成块、边界或校验不符，则 commit 无效；不得接受其中已经完整的元数据片段。
- **checksum 不匹配**：停在最后合法前缀并报告损坏。不得跳到后续记录、自动选择“看起来合理”的状态或静默截断后写入。
- **合法记录之后出现矛盾的有效窗口/序列**：视为需要诊断的损坏或设备语义违例，保持只读或拒绝挂载，而非扩大扫描猜测。
- **重复恢复**：始终从相同 home 和已验证前缀得到相同末序列；重放不得重复增加/减少引用，不得复活已 checkpoint 删除的快照。

读写恢复在清理坏尾或开新 epoch 前，先按实际持久化记录确定已提交连续前缀末序号`P`，在恢复出的合法`K=P`上按第 7 节完成安全 checkpoint，并持久化新的 WAL 锚点；此时`C=P`且checkpoint后`H=P`。受控恢复器完成坏尾隔离、安全checkpoint、新epoch/锚点和双superblock发布后才能解栅，下一新事务使用`P+1`，不得以扫描起点的`H+1`或恢复前的`C+1`代替。这样恢复途中再次掉电不会复活旧事务或越过坏尾。纯只读恢复不得执行这些写操作。受控恢复器仍无法证明坏尾可完整重写、提交结果仍无法按实际记录判定或连续前缀存在歧义时，保持全局fence/只读，不得在扫描后顺便接受更晚业务记录。T09～T11对首个结果未知的事务`N`的两个分支分别断言：栅栏期间无关N+1失败，且既没有commit记录/可见状态也没有durable回应；若`N`实际完整持久化，则`P=N`，解栅后下一新事务为`N+1`；若`N`未持久化，则`P=N-1`，旧epoch完全隔离后，新epoch的下一新事务可使用`N`。禁止的是旧epoch内复用未知编号、同epoch重号或跳号，不是永久禁用一个从未提交的序号；原`N`调用仍为失败/未知，不得追溯改成功。

## 10. 模拟块设备与测试追踪

规划一个可控模拟块设备，记录逻辑写、短写、写完成、FLUSH、FUA 及错误返回，支持在指定阶段崩溃并保留故障前持久域。故障模型至少包括：写前失败、部分写后失败、短写、扇区级撕裂、flush/FUA 前后失败、已持久化但返回错误、陈旧块读取和重复恢复。

| 注入点 | 位置 | 核心断言 |
| --- | --- | --- |
| F01/F02 | 数据与 WAL payload 写/短写 | INV-ORDER、INV-ATOMIC；最后定界写前失败不得产生已确认 commit。 |
| F03/F04 | 普通写+FLUSH、PREFLUSH+FUA 两种定界模式 | preflush 覆盖全部相关写，FUA 只保证最后写自身持久化；任一屏障错误不得假成功。 |
| F05 | 多块 commit 最后定界写前/中/后与定界屏障 | INV-SEQ、INV-DURABLE；结果未知时只允许全有或全无，且不改变原错误返回。 |
| F06 | checkpoint home 写与两种定界屏障 | INV-CHECKPOINT；旧 home 和 WAL 仍能恢复。 |
| F07 | superblock A/B 写与持久化 | INV-RETAIN；单副本失败不得提前复用 WAL。 |
| F08 | WAL 回绕和旧区覆盖 | 不覆盖仍需恢复的记录，旧 epoch 不被重放。 |
| F09 | 恢复读错、坏尾和 checksum 错误 | 停在合法序列，禁止跳记录。 |
| F10 | 恢复、checkpoint、开新 epoch 后再次崩溃 | INV-REPLAY、INV-REF；重复恢复幂等。 |

以下是与 TODO 编号的**建议覆盖映射，并非测试完成声明**；M0 须将其与 TODO 中 T05～T11/T18/T20/T22/T27 的正式定义逐项对齐：

| 测试编号 | 规划覆盖 | 注入点与持久化 API |
| --- | --- | --- |
| T05 | failslab/OOM与模拟块设备基础 | 每个预分配/应急路径注点，证明无递归文件系统分配；保留故障持久域。 |
| T06 | 首版快照根、序号耗尽、表示边界与溢出引用格式 | 编解码正反例、固定向量、最大序号/LBA/offset/pgoff/d_off、migration guard、畸形输入与fuzz。 |
| T07 | POSIX/VFS数据路径、锁序、DIO、预留及引用生命周期 | 全入口/errno、目录图/dentry/readdir、mmap/truncate/fault零填充、对齐与禁止buffered降级、orphan/final-free和abort/retry账目。 |
| T08 | 原生通用/压力/并发闭环 | 支持功能零skip/xfail/exclude；lockdep、failslab/OOM、io_uring、readdir rewind/溢出、rename矩阵及重挂核对。 |
| T09 | ordered、同步接口、全局fence、两种定界与累计错误 | F01～F05；N失败后无关N+1拒绝、errseq/sticky健康、K<C并发预留、应急出口和根引用生命周期。 |
| T10 | 坏尾、短写、撕裂commit、checksum错误、rename原子性 | F03～F05、F09；N实际持久化/未持久化两分支均验无关N+1失败、无提交、无durable成功。 |
| T11 | checkpoint、双superblock、回绕/复用、解栅与最终回收 | F06～F08、F10；确定`P`后完成坏尾隔离、安全checkpoint/新epoch/双superblock，两分支均按`P+1`续写，orphan不泄漏不早释放，旧home/WAL保留。 |
| T18 | 完整用户快照创建、只读、COW 与持久化生命周期 | 在 T06/T07/T09/T11 首版格式验收之上验证用户功能，不反向推迟格式验收。 |
| T22 | 组合电源故障、重复恢复和恢复后继续写，以及格式协商回归 | F01～F10；同一场景至少连续恢复两次，再验证新提交。 |
| T27 | 平台/compat、挂载生命周期长稳和离线新镜像迁移 | 每步新旧二进制挂载、源哈希/fsck、目标RO验证后外部切换；RC支持项零排除。 |

每个测试报告应记录：初始 home/序列、故障点、设备持久域、系统调用返回、恢复末序列、可见目录树、extent 引用与空闲空间。FUSE 原型可复用故障脚本做语义对照，但 T09～T11/T22 的原生验收结论必须来自原生挂载路径；ext4 性能验收另需同机、同设备、同工作负载和同缓存条件的原生对照。

## 11. 格式升级与迁移

- 读取器先协商 major/minor 和 feature bits，再执行任何恢复、清理或 checkpoint 写操作；禁止“先按旧版试挂载，失败再换布局”。新增可安全忽略能力才使用compatible，阻止旧写入者安全写入使用read-only-compatible，改变核心解释/恢复规则使用incompatible；未知incompatible绝不打开或自动降级。
- **M0首版迁移决策候选固定为“离线写新镜像”，不是原地升级**：源先卸载并完成只读检查；若为操作便利挂载源，只能禁止恢复写的RO，且迁移前后整源哈希/设备内容抽样与逻辑全量哈希证明未变。目标镜像在完整写出前不发布、不提供服务，也不与源共享可写allocator/WAL。
- 工具逐对象复制并校验数据、目录/链接、xattr、时间/权限、快照根、引用和free-space，完成后运行独立fsck与数据/元数据全量哈希；再以新二进制RO挂载目标、重复恢复和fsck。只有全部通过才由人工/外部编排卸载源、切换挂载/设备并首次RW发布；**跨镜像切换不是块设备原子操作**，RAFS不得宣称掉电时源/目标对外身份原子互换，源在回滚保留期内保持未变。
- T06验证格式/guard及工具正反例，T27逐阶段验证：迁移前旧二进制RW/RO源与新二进制RO源；目标未发布时任何二进制不得RW；完成后新二进制RO/RW目标、旧二进制按feature协商RO或拒绝目标（新布局/incompatible必须拒绝）；每步保存源哈希、目标fsck/哈希、中断后源可重挂及重复恢复结果。失败只废弃未发布目标，不得修源或把半目标标为可写。
- 若未来确需原地迁移，必须另立ADR：先按普通持久化协议写入首版旧实现可识别的migration guard，使旧二进制先于任何布局写拒绝；再定义阶段日志、每步幂等恢复/回滚、双superblock与WAL交互及逐阶段旧/新二进制验证。未获该ADR批准前，不得实现或暗示原地迁移。
- dirty WAL与未知read-only-compatible并存时默认拒绝所有恢复视图；仅feature规范证明旧恢复器可安全纯内存重放并经T06/T27验证时才允许RO，禁止checkpoint/清位/写回。旧实现遇到更新格式只返回可诊断不兼容错误，未知位不得静默清除。

## 12. M0 待决策项与评审出口

以下均为待决策项，不应在实现中伪装成已经评审的常量或结论：

- superblock 固定位置、逻辑块大小、对齐、字节序和最大记录长度；
- UUID 生成方式、generation/事务 ID/commit/snapshot sequence 的宽度、最大值和只读迁移入口；耗尽不得归零或重用已是不可重开的契约；
- WAL epoch 的编码、更新与最大值；其位置已暂定为 superblock 后的专用记录，耗尽只读、不以新epoch重置其他序号；位置与禁止回绕决策不再重开；
- checksum 算法、校验范围编码、commit 链构造和多块 commit 编码；
- WAL 容量、单事务上限、组提交上限、checkpoint阈值，以及数据/COW/allocator/ref overflow/WAL预留闭包和有限应急预留的数值；
- inode、目录、extent、free-space树的详细节点布局、generation宽度、目录深度与cookie/d_off编码；
- 引用计数宽度、饱和标记、溢出对象布局、orphan/final-free与垃圾回收边界；
- 支持的内核/arch/PAGE_SIZE/sector/DM-MD-multipath矩阵，FLUSH/FUA探测与能力降级策略；
- VFS/helper/callback/errno全矩阵，inode/folio—transaction/allocator/WAL—s_umount/freeze/workqueue锁序及例外证明；
- remount-ro、用户fsfreeze是否支持、nested freeze/thaw、umount与reclaim/RCU/writeback的错误序列语义；
- 相邻文档链接名称、T05～T11/T20/T22/T27的正式需求标题和逐项验收阈值；
- 离线新镜像工具、源/目标哈希与外部切换手册；任何原地迁移另ADR，不在本次评审中放行。

评审出口至少包括：格式字段表、VFS/errno矩阵、原生锁序与挂载状态图、空间预留/应急账目、顺序图、恢复状态机和T05～T11/T20/T22/T27故障用例获得明确评审记录。在此之前，本文全部决策均保持“暂定”，不得标注为已批准或已验收。
