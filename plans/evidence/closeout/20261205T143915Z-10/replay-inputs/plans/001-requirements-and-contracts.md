# RAFS 需求与持久化契约

> **文档状态：规划草案，G0待评审**
> 本文是需求基线草案，不代表任何目标、ADR 或发布结论已经获批。所有“必须”均为拟议验收条件；G0 通过后才成为实现约束。
> 规范词：“必须”表示门禁条件，“不得”表示禁止项，“可以”表示可选项，“待冻结”表示不得提前宣称达标。

关联文档：[项目 README](README.md) · [执行清单 plans/TODO.md](TODO.md) · [证据登记](evidence/README.md) · [交付保证](006-delivery-assurance.md)
相关 ADR（G0 须逐项核对并记录批准状态）：

- [ADR-001：Linux 原生挂载路径与 FUSE 原型](adr/001-linux-native-and-fuse.md)——原生挂载、测试路径和发布范围。
- [ADR-002：磁盘格式、有界 WAL 与 COW 预留](adr/002-on-disk-format-and-wal.md)——格式/兼容、WAL 顺序、POSIX 接口和同步契约。
- [ADR-003：韧性、显式修复与可证明恢复](adr/003-resilience-and-recovery.md)——故障检测、批准范围内修复、降级、隔离和抢救。
- [ADR-004：COW 快照生命周期](adr/004-cow-snapshot-lifecycle.md)——快照根、COW、引用账目、保留与回收和崩溃一致性。
- [ADR-005：时间回溯与回滚](adr/005-time-travel-and-rollback.md)——只读历史、时间索引和离线回滚。
- [ADR-006：性能统计与发布门禁](adr/006-performance-and-release-gates.md)——对照方法、性能门槛和 G5/G6。

## 1. 目标、非目标与术语

### 1.1 目标

- **OBJ-01**：提供面向 agent 工作负载的 Linux 原生块设备文件系统，核心路径包含日志、校验和、flush 和崩溃恢复。
- **OBJ-02**：第一阶段实现本文矩阵内的文件、目录、链接、I/O、mmap、锁、xattr、权限和文件描述符语义；未列能力不得被暗示为完整 POSIX。
- **OBJ-03**：默认提供类似 ext4 `data=ordered` 的数据先于元数据可见的约束，并给出可测试的持久化和错误传播契约。
- **OBJ-04**：提供崩溃一致的只读快照和离线回滚，以及单盘故障下的只读降级、对象隔离和健康数据抢救能力。
- **OBJ-05**：以 T01 实测负载为唯一性能塑形依据，在默认安全特性全开时与 ext4 做原生挂载对照。

### 1.2 非目标

- 不以 FUSE 挂载结果作为性能或正式发布验收；FUSE 若存在，只能是开发/调试辅助路径。
- 不承诺连续时间点恢复（continuous PITR）、自动应用一致性、在线回滚或跨机器共享挂载。
- 不在第一阶段实现所有 POSIX/Linux 扩展、特殊文件、分布式锁语义或异地容灾。
- 不把校验和称为自动修复，不把 RAID、快照或同盘副本称为备份或整盘失效保障。
- 不以推测的 agent 文件大小、IOPS、时延、目录扇出、读写比例或 SQLite 配置替代测量。

### 1.3 术语

| 术语 | 本文定义 |
|---|---|
| 已提交事务 | 具有完整日志记录、合法序号和校验和，且其提交记录已按依赖顺序持久化的事务。 |
| durable / 已持久化确认 | 对指定对象执行本文规定的同步接口并成功返回；不是仅 `write`/`rename` 成功，也不是数据进入页缓存。 |
| 崩溃一致 | 恢复后只保留完整事务，元数据可自洽遍历，不暴露未初始化块、错代数据或半个目录事务。 |
| 应用一致 | 应用已 quiesce，并完成其 checkpoint/日志截断及必要同步；高于文件系统崩溃一致性。 |
| 快照 | 指向一个已提交日志序列点的只读、崩溃一致历史视图，不代表任意时刻都可恢复。 |
| 隔离 | 将受损对象、范围或整个卷标记为不可正常读写，防止错误扩散，同时保留可证明健康的读取路径。 |
| 抢救 | 从只读卷或快照复制校验通过的数据到另一健康介质；原卷不被当作修复后的可写卷。 |
| RPO / RTO | 可接受的数据丢失时间窗口 / 从故障到规定服务级别恢复的时间；必须注明故障类型和测量边界。 |
| M0 | T01—T04 的 G0 证据被接受，负载与按候选协议形成的正式 ext4 基线可复现；契约决策及全部强制 LIFE、容量、格式兼容、RPO/RTO、快照/长稳和性能协议的目标值、测量方法、负责人与证据经 T04 评审冻结，任何必填空缺均阻止 G0 的里程碑。 |

## 2. Agent 核心负载画像与 T01 实测要求

### 2.1 T01 必须采集的五类负载

| 负载 ID | 必须记录的事件与上下文 | 必须形成的可复现画像 |
|---|---|---|
| WL-EVT 事件追加 | 创建/打开标志、`O_APPEND`、单次及向量写、偏移与长度、追加批次、并发写者、截断、`fsync`/`fdatasync`、重命名、错误返回 | 追加速率与批量分布、同步依赖、并发度、保留/删除周期；全部来自轨迹 |
| WL-SMALL 小文件与元数据 | `create/open/close/read/write/stat/lstat/access/chmod/chown/utimens`、目录枚举、链接、xattr、删除及其时延和结果 | 文件大小与目录深度/扇出分布、元数据操作混合、热目录和生命周期 |
| WL-VEC 向量大对象 | 顺序/随机读写、读写位置与长度、访问步长、向量接口、mmap、截断、同步、并发读取者与回收 | 对象大小、访问局部性、读写比例、工作集和并发分布；不得预设“向量库一定顺序读” |
| WL-IDX 索引重写 | 临时文件创建、写/同步、重命名替换、目录同步、旧文件删除、重写期间读取、失败重试 | 原子替换协议、重写放大、临时空间峰值、读写重叠和 durable 点 |
| WL-SQL SQLite/mmap | SQLite 模式与 page 大小、事务边界、journal/WAL 文件、锁、`mmap/munmap/msync`、读写及同步调用 | 实际 journal 模式、锁竞争、页访问、映射大小、事务与同步顺序；按应用实例分别记录 |

### 2.2 采集方法与证据

- T01 必须保存脱敏原始轨迹、采集工具及版本、内核/发行版、CPU/内存/块设备、挂载参数、应用版本和配置、采集起止单调时钟及时钟源。
- 每条可关联事件至少含匿名对象 ID、操作、偏移、长度、标志、返回值/`errno`、开始/结束时间、线程/进程匿名 ID；跨操作依赖须能串联，不采集用户内容或凭证。
- 同时记录页缓存冷热条件、系统其他 I/O、块层吞吐/时延/队列信息和应用结果，避免仅汇总平均值而丢失 p99 与突发行为。
- 报告必须区分“实测值”“轨迹未覆盖”“实验假设”。缺失数据标为未知，不得填典型值、行业经验值或模型生成值。
- 每类负载须产出可重放脚本、数据生成器、随机种子策略和结果校验器；重放不得包含敏感原文，只保留可复现的形状与依赖。
- T01 输出 `workload manifest`：每类负载的版本、轨迹来源、主指标（吞吐或 IOPS）、p99 操作集合、冷热缓存方案和通过条件；后续 T03、T15—T17、T23 和 T27 必须引用同一版本或说明变更。
- T01 完成前只能提出待验证设计假设，不得据此宣称容量、RPO/RTO 或性能已达标。

## 3. 第一阶段 POSIX/Linux 支持矩阵

“支持”要求原生 VFS 路径的功能、错误码、并发和崩溃测试通过；“只读”表示只允许查询/读取；“不支持”须稳定返回文档化错误，不得静默降级。

| ID | 能力 | 第一阶段契约 |
|---|---|---|
| P-FILE | 普通文件 | 支持创建、打开、读、写、定位读、截断、删除、`stat`；稀疏文件行为见 T02，不隐式承诺无限扩展属性。 |
| P-DIR | 目录 | 支持创建、删除、打开、枚举、查找、点/点点语义和目录 `fsync`；非空目录删除返回 `ENOTEMPTY`。 |
| P-LINK | 硬链接/符号链接 | 支持普通文件硬链接、符号链接创建/读取/跟随及循环检测；禁止目录硬链接，跨设备链接/重命名返回 `EXDEV`。 |
| P-IO | 数据 I/O | 支持 `read/write/pread/pwrite/readv/writev/lseek/truncate`；支持 `O_TRUNC`、`O_EXCL`、`O_CREAT`、`O_APPEND`、`O_DIRECT`、`O_SYNC/O_DSYNC`，直接 I/O 约束见下。 |
| P-MMAP | 内存映射 | 支持普通文件 `MAP_SHARED/MAP_PRIVATE`、读/写保护、`msync/munmap`；共享映射与读写看到同一页缓存，私有映射写时不复制回文件，持久化仅以 `msync(MS_SYNC)` 等明确同步成功为准。 |
| P-LOCK | 锁 | 支持进程间 advisory `flock` 和 POSIX `fcntl` 记录锁、冲突/解锁及关闭释放语义；不支持强制锁和 lease。 |
| P-XATTR | 扩展属性 | 支持普通文件、目录、符号链接适用接口上的 `user.*` 增删改查和列表，遵守长度/容量限制及 `ENODATA`；其余命名空间见不支持项。 |
| P-PERM | 身份与权限 | 支持 `uid/gid/mode`、umask、权限检查、`chmod/chown`、访问时间和修改时间的系统调用；只读快照禁止变更。 |
| P-FD | 打开文件描述语义 | `dup/fork` 共享打开文件描述偏移和状态，独立 `open` 不共享；最后关闭前，已 unlink/rename 的打开文件仍可通过原描述访问。 |
| P-SYNC | 同步 | 支持文件和目录 `fsync`、文件 `fdatasync`、挂载级 `syncfs`，并遵守第 4 节而非只提供系统调用占位。 |
| P-ERR | 常见错误 | 按接口返回 `EINVAL/EOPNOTSUPP/ENOENT/EEXIST/ENOTDIR/EISDIR/EBADF/EFBIG/ENOSPC/EDQUOT/EIO/EROFS/ENOTSUP` 等适用错误，不把失败改成成功。 |

### 3.1 M0 VFS 入口分派与拒绝矩阵

下表及其逐标志/逐错误展开是 **T02/E02 的 M0 阻塞交付**，由 T04/E04 冻结；T07/E07 实现，T08/E08 在目标内核原生路径逐行验收。每行必须记录“用户入口 → VFS 分派 → 候选 generic helper → 实际 RAFS callback → VFS 与 RAFS 各自责任 → 支持级别、精确 errno 和并发/持久化测试”。helper 只是候选：接入前必须证明其语义，不能因内核默认接管、缺 callback 或测试未触达而意外继承未验收行为。

| 用户入口 | VFS / generic helper / RAFS callback 审计点 | M0 必须冻结的支持与拒绝契约 |
|---|---|---|
| `statfs`、`statvfs`（libc 入口） | `vfs_statfs`/`s_op->statfs`；`simple_statfs` 是否足以填充 RAFS 字段 | 块/inode 总量、空闲和可用值及其与 allocator 的一致性，`f_bsize/f_frsize/f_namelen/f_flags/f_fsid`、只读和 `nosuid` 等标志、宽度/饱和及 `EOVERFLOW`；不得用魔法常量或把保留空间冒充可用空间。 |
| `llseek`/`lseek` | `vfs_llseek` → `f_op->llseek`；`generic_file_llseek[_size]` 的边界是否适用 | 普通文件与目录分别覆盖 `SEEK_SET/CUR/END/DATA/HOLE`、rewind、负偏移、EOF、文件/ABI 上限及 `EINVAL/ESPIPE/EOVERFLOW/ENXIO`；未实现洞定位不得由 helper 暗示稀疏支持。 |
| `getdents/getdents64`/`readdir` | `iterate_dir` → `f_op->iterate_shared`；`dcache_readdir` 等helper与RAFS持久cookie的适配 | 点/点点、cookie/d_off、缓冲边界、窄化、rewind及下文静止/并发语义；非目录、坏fd及不可表示位置的稳定错误。 |
| `open/openat/openat2`、`creat` | `build_open_flags`、路径/创建/`atomic_open`/`open`/`lookup` 各callback | 逐位覆盖读写模式、`O_CREAT/EXCL/TRUNC/APPEND/DIRECT/SYNC/DSYNC/RSYNC/NONBLOCK/NDELAY/ASYNC/NOFOLLOW/DIRECTORY/CLOEXEC/LARGEFILE/NOCTTY/NOATIME/PATH/TMPFILE`、`O_FSYNC`等别名和 `openat2` flag/mode/resolve组合；VFS处理项与RAFS责任分列，未知或不支持组合返回矩阵规定的 `EINVAL/EOPNOTSUPP/ELOOP/ENOTDIR` 等，不得静默忽略。 |
| `preadv2/pwritev2`及向量I/O | `vfs_readv/vfs_writev` → `read_iter/write_iter`；generic helper及 `ki_flags`/RWF转换 | 目标内核全部RWF位（至少`RWF_NOWAIT/APPEND/DSYNC/SYNC/HIPRI/DONTCACHE`）和保留位分别验收或拒绝，`RWF_SUPPORTED` 必须真实；`NOWAIT` 不得暗中阻塞、`APPEND` 保持定位加写原子、同步RWF遵守第4节，高低32位offset合成和溢出均检查。 |
| `splice/vmsplice/tee/sendfile` | pipe与文件两侧的 `splice_read/splice_write`、generic splice/filemap helper及sendfile复用路径 | 逐方向、offset、partial/zero-copy与页缓存一致性明确支持级别；不支持返回稳定的 `EOPNOTSUPP/EINVAL`，不得经默认copy或错误callback伪装成已验收zero-copy。 |
| `io_uring` 全入口 | opcode到 `read_iter/write_iter/fsync/openat/statx/splice` 等复用路径，及独立 `uring_cmd` | M0给出opcode×flags×linked/IOSQE/registered-file allowlist；复用已验接口不等于整个opcode已验收。不支持opcode/标志按入口约定稳定返回 `EINVAL/EOPNOTSUPP`，未实现 `uring_cmd` 明确拒绝；不得以io-wq阻塞fallback冒充`NOWAIT`/直发能力。 |

未列入口及高级功能默认可明确不支持，但拒绝必须发生在可证明的安全点、无状态副作用且 errno 稳定；**T08 对声明支持的入口和功能不得 skip、xfail、exclude 或以配置屏蔽，排除项只能用于经M0明确不支持且另有负向测试的功能**。T07/T08还须覆盖generic helper版本差异、短操作、并发和重挂，T27对支持矩阵做RC全量回归。

补充可执行语义：

- 每次 `O_APPEND` 写必须把“定位到当前 EOF + 写入”作为一个运行时原子操作；普通重叠写由内核串行化，持久化仍以第 4 节为准。
- 第一阶段支持 `O_DIRECT` 的适用读写接口。用户缓冲区地址、文件偏移和 I/O 长度必须满足文件系统及设备公开的对齐约束，T02 必须冻结约束的查询方式、逐接口边界和错误矩阵；未对齐或不在支持组合内的请求必须明确返回 `EINVAL`、`EOPNOTSUPP` 等文档化的适用错误，不得静默降级为 buffered I/O，也不得以 buffered 重试伪补未完成的直接 I/O。
- 洞、unwritten extent、部分块未写区域及truncate扩展区在普通读、mmap和DIO下都必须读零；新分配/重分配块在长度或映射可见前完成必要清零，跨对象注入旧canary验证绝不泄露。discard只在最终引用释放提交并满足旧home/WAL保留条件后允许发出，且**绝不作为读零保证**；首版候选明确不支持`FITRIM`（`EOPNOTSUPP`）和mount `discard`（挂载时明确拒绝而非静默忽略）。
- `mmap` 访问已截断到 EOF 之外的页按 Linux 规则产生 `SIGBUS`；只有 `msync(MS_SYNC)` 成功才确认相应共享脏页及后续正确读取所需元数据 durable，`MS_ASYNC`、其他不等待写回完成的调用和 `munmap` 均不是 durable 确认；`fsync`/`syncfs` 的成功范围另见下表。
- **目录缓存与枚举**：negative dentry 必须随 create/link/rename 的运行时原子发布失效，正dentry也须随unlink/rename及别名变化正确去散列/重验；同一实例在成功返回后的后续lookup不得因旧负缓存继续`ENOENT`，并发热路径由T07/T08用回退、失败和bind共享superblock场景验证。目录cookie必须有完整代际/位置语义，正常项不得编码为rewind专用的0，也不得截断、溢出归零或重用；无法表示时按矩阵失败而非环绕。
- 对未并发修改的目录，从open或`lseek(fd,0,SEEK_SET)` rewind后完整扫描，以及seek到合法已返回cookie后继续扫描，必须使相对该起点应枚举的每项至多一次且无遗漏（`.`/`..`是否计入由矩阵固定）；静止性须以目录枚举generation证明（纯atime变化不算结构修改）。并发增删改名只允许受影响项按M0冻结的宽松规则出现、消失、重复或漏报，新增项不保证本次可见，删除后已复制名称可继续存在；不得返回伪造名称、越界cookie或拼接世代，且不得以并发用例替代静止不重复/不遗漏断言。
- **时间与挂载默认值（M0冻结项）**：候选默认为`relatime`、关闭`lazytime`；`strictatime/atime`、`relatime`、`noatime`及`lazytime`的组合、优先级、remount和只读行为必须逐项固定。`relatime`采用目标Linux的mtime/ctime较新或atime超过24小时规则，`noatime`不主动维护读atime但不禁止显式`utimens`，`strictatime`按每次适用访问更新，`lazytime`仅延迟内存时间写回且明确其崩溃丢失窗口；`fsync/syncfs`是否等待由各自durable范围决定，不得暗中切换成`noatime`或提高持久化承诺。
- **mtime/ctime**：实际写入在缓冲写/DIO完成时更新mtime和ctime，共享mmap在首次可写fault/`page_mkwrite`成功路径更新而非`mmap`本身，失败或零长度无修改不得伪造更新；实际大小变化的truncate同时更新两者。link/unlink更新链接inode ctime和受影响父目录mtime/ctime，rename更新源/目标相关inode及父目录时间，目录移动的`..`与全部父目录时间同事务；chmod/chown/xattr等属性变化至少更新ctime。无op rename不写时间，setid清理与引起它的写/truncate/chown原子生效。
- 新目录继承父目录setgid和gid，setgid目录中新对象按VFS规则继承gid且子目录继续继承setgid；sticky目录的unlink/rename执行所有者/`CAP_FOWNER`检查，`nosuid`执行不得从setid位获得特权。非特权write/mmap/truncate及chown的setuid/setgid清理由VFS helper与RAFS共同验证，禁止自行弱化组执行位、用户命名空间或能力规则。
- 时间格式候选为**有符号64位秒＋32位纳秒（0..999999999）**；M0须冻结实际上下界和粒度，低精度一律规范化后向过去截断而非四舍五入，负秒先按floor规范纳秒。显式覆盖负时间、1970、2038前后和最大/最小值，用户ABI不可表示返回`EOVERFLOW`，运行时越界不得2038回绕。uid/gid持久宽度、用户命名空间映射和overflow ID须固定为32位可验证契约，`-1`仅作系统调用“不变”哨兵；未映射/不可表示ID不得静默替换。
- 名称、路径、链接数、xattr、单文件与目录深度必须在LIFE-CAP给出数值及超限错误；候选符号链接目标最长`PATH_MAX-1`字节且不含NUL，创建超限`ENAMETOOLONG`且不得截断，readlink短缓冲按Linux规则返回复制长度。目录深度在mkdir/link/rename全路径检查，不能借rename绕过；`ELOOP/ENAMETOOLONG/EMLINK/EOVERFLOW`的优先级由T02矩阵固定。
- 锁不跨机器提供，崩溃后锁随旧实例消失；锁本身不构成数据持久化，持锁应用仍须执行同步协议。
- 第一阶段明确不支持：块/字符设备、FIFO、socket 的文件系统对象，DAX、强制锁、lease、POSIX ACL、文件 capability、`trusted.*`/`security.*`/`system.*` 用户可写扩展属性、跨卷原子 rename 和 FUSE 正式发布验收。
- **T02 未决项**：`O_TMPFILE`、`O_PATH`、`statx`、稀疏文件与 `fallocate/punch hole`、`copy_file_range`、OFD 锁、`RENAME_NOREPLACE/EXCHANGE`、时间戳粒度、32 位 ABI、文件名/链接数/xattr 的精确上限。T02 必须逐项给出支持级别、错误码、测试和 ADR 更新；关闭前不得标为支持。

## 4. 默认持久化契约（类似 ext4 `data=ordered`）

### 4.1 总体顺序与确认

- **DUR-01**：任何会暴露新分配块、增长后长度或新块映射的元数据事务，必须等相应数据及其完整性信息到达稳定介质后才能提交；恢复后不得读到旧块、未初始化数据或其他对象的数据。
- **DUR-02**：日志记录含对象/位置/代际、长度、序号和校验和；仅以完整提交记录界定可重放事务。坏尾、回绕或设备重排序不得使无完整依赖的提交生效。
- **DUR-03**：运行时可见不等于 durable。`write`、`mmap` 写、`close`、普通 `rename` 成功本身均不承诺断电后保留；只有明确的同步成功才产生对应承诺。
- **DUR-04**：在设备未发生后续不可读坏扇区或整盘失效的故障域内，已返回成功的 durable 确认不得因断电、短写、撕裂写、日志坏尾/回绕或时钟回拨而丢失。介质后来损坏时必须报错/隔离，不得返回伪造成功或静默错数据。

### 4.2 同步接口

| 接口 | 成功返回时必须保证 | 明确不替代的操作 |
|---|---|---|
| `fsync(file_fd)` | 截至调用点该文件已完成的全部数据和全部文件元数据均持久化，包括长度、块映射、模式/属主及已修改时间戳；覆盖共享映射脏页并检查先前写回错误。 | 不保证新建/链接/rename 后父目录项持久化，不能替代父目录 `fsync`。 |
| `fdatasync(file_fd)` | 持久化数据及后续正确读取所需元数据（至少长度、块映射和必要代际）；可以不等待纯粹附属时间戳。实现多持久化允许，不得少于此集合。 | 不保证非必要属性或父目录命名空间；新建文件仍须按目录协议同步。 |
| `fsync(dir_fd)` | 持久化截至调用点该目录已完成的新建、删除、链接、unlink、rename 等命名空间事务及其提交依赖。 | 不自动等同于对每个文件执行数据 `fsync`；数据 durability 仍需文件同步或 `syncfs`。 |
| `syncfs(fs_fd)` | 等待该描述符所属 RAFS 挂载的全部脏数据、目录项、元数据和日志提交到稳定介质，并报告此前积累的写回/flush 错误；跨目录 rename 作为整个事务持久化。 | 不表示其他挂载、应用远程副本或异机备份已完成。 |
| `O_SYNC` 写 | 每次成功 `write/pwrite/writev` 返回前，实际写入的数据及该写修改的全部文件元数据均持久化，包括后续正确读取所需的长度、块映射和必要代际；短写只承诺实际返回部分。 | 不保证 create/link/rename 的父目录项 durable，不能替代父目录 `fsync`。 |
| `O_DSYNC` 写 | 每次成功写返回前，实际写入的数据及后续正确读取所需元数据均持久化，至少包括长度、块映射和必要代际；可省略纯粹附属时间戳。 | 不保证非必要属性或父目录命名空间，不能替代父目录 `fsync`。 |
| `msync(MS_SYNC)` | 相应共享映射脏页及后续正确读取所需元数据在成功返回前持久化，并报告相关累计写回/flush 错误。 | `MS_ASYNC`、不等待写回完成的调用及 `munmap` 均不确认 durable，也不替代父目录同步。 |

`O_DIRECT` 只规定直接 I/O 路径，本身不额外赋予 durable 保证；其数据、读取所需元数据、同步标志和错误传播仍按本表及第 4.5 节执行。`fsync/fdatasync(file)` 在契约上不保证 create/link/rename 的父目录项 durable；共享事务偶然把目录项一并落盘，不替代父目录同步，也不得被测试当成契约。

- `close` 可以返回已发现的错误，但成功 `close` 不是持久化确认；`fflush` 等用户态刷新也不能替代上述内核接口。
- `sync` 不作为单文件/单目录精确承诺的验收接口；RAFS 契约测试使用 `fsync/fdatasync/syncfs`、`msync(MS_SYNC)` 及带同步标志的 Direct/Buffered I/O。

### 4.3 目录项与 rename

- 新文件达到“名称和数据均可恢复”的标准序列为：写文件 → `fsync(file)` → 如需原子换名则 `rename` → 对父目录 `fsync`；只同步目录不自动补齐文件数据承诺。
- rename 仅限同一挂载，运行时必须原子：并发观察者看到完整旧名状态或完整新名状态，不得看到拼接目录项。覆盖目标时也不得出现两个名称指向事务半成品。
- 未同步 rename 在崩溃后可整体保留旧状态或整体呈现新状态；不得出现半个事务。rename-over/unlink的原子提交只包括命名空间解链、旧对象nlink变化及必要orphan记录，**不得把物理extent最终释放混入该命名空间提交**。
- 移动目录时，源/目标目录项、被移动目录的`..`、被覆盖对象及所有受影响父目录的nlink、mtime/ctime必须在同一可恢复事务原子提交；源目标同父目录也须验证净nlink与时间语义。失败和崩溃只能看到完整旧图或完整新图，不能出现双父、错误`..`、nlink漂移或只更新一侧时间。
- M0错误矩阵至少固定：最终分量非`.`/`..`且已存在的同一dentry self rename，以及源/目标为同一非目录inode的两个硬链接，均成功no-op、名称/nlink/时间/磁盘状态不变；把目录移入自身或真后代返回`EINVAL`且全图不变；源或最终目标为`.`/`..`返回`EINVAL`；普通文件/符号链接覆盖目录为`EISDIR`，目录覆盖非目录为`ENOTDIR`，覆盖非空目录为`ENOTEMPTY`，源缺失为`ENOENT`，跨挂载为`EXDEV`，根/挂载点及权限/sticky冲突按VFS的`EBUSY/EACCES/EPERM`验收。若支持renameat2，`NOREPLACE/EXCHANGE`另列组合、优先级和无副作用断言；不支持则稳定拒绝，不能靠VFS前置检查替代RAFS崩溃测试。
- 同目录 rename 后成功 `fsync` 该目录，新名称状态必须 durable。跨目录 rename 必须是单一事务；成功 `fsync` 源父目录或目标父目录中的任一个，都必须持久化整个 rename 事务及其前序依赖，不能只提交一侧；`syncfs` 成功亦必须刷入整个 rename 事务。测试须覆盖源、目标分别同步及 `syncfs`。
- 崩溃后若呈现尚未文件同步的新名称，其 inode 和块映射仍须完整且数据符合 DUR-01；允许内容处于该文件先前 durable 状态，不允许垃圾数据或元数据与数据代际错配。
- 标准安全替换协议为：在同父目录执行 `write(temp) → fsync(temp) → rename(temp,target) → fsync(该父目录)`；跨父目录时在 rename 后成功 `fsync` 源或目标任一父目录。文件同步确认已写内容，父目录同步确认整个命名空间事务，二者不得互相替代；序列全部成功后，恢复必须得到新名称及已同步内容，故障注点覆盖每一步前后。create/link 同理须分别满足文件数据与父目录项的同步要求。
- **orphan与最终回收**：nlink降至0且仍有FD、VMA、在途DIO/BIO或writeback持有时，inode/extent进入已提交orphan集合，原描述符和映射按契约继续可用；只有所有运行时持有消失、命名空间解链已durable且旧home/WAL/快照引用均可释放后，才能提交final-free并允许allocator复用。崩溃后无运行时持有可继承，恢复器依据orphan记录幂等完成或延后回收，既不能泄漏也不能提前复用；T07/T09～T11/T20必须覆盖FD/VMA/DIO/writeback交错、重试和最终实际再分配。

### 4.4 崩溃可见性与部分操作

- 恢复只重放完整且依赖闭合的已提交事务；未提交事务可整体存在或整体不存在，但不得部分可见。日志坏尾之后的较新世代不得越过缺口重放。
- 普通 `write` 不承诺逐系统调用断电原子性；但不得因部分元数据重放而暴露未初始化/错代块。返回短写的调用只承诺实际返回字节数，未返回部分不得被伪造为成功。
- 每个已确认的事务必须能由持久化序号解释；恢复选择唯一一致前缀/快照点，不能混用不同世代 superblock、日志和分配状态。
- **页缓存/DIO一致性**：buffered I/O与`MAP_SHARED`共用同一folio/页缓存视图。DIO读写进入重叠范围前必须写回相关脏folio并使旧缓存失效，DIO写完成后再次失效并等待在途I/O，且与truncate、fault及写回按锁序串行；任何路径不得让旧页重新覆盖DIO数据或让DIO读到陈旧页。T07/T08/T09以重叠范围、partial I/O、并发mmap/fsx及故障注入验证。
- **truncate/fault/部分失败**：`write_begin/write_end`、块分配、COW和`page_mkwrite`必须作为一个可回滚准备闭包；短写或任一阶段失败只发布已初始化部分，撤销未用预留，不把i_size、unwritten状态或脏位推进到未初始化区。扩展和重分配在长度可见前清零，缩小对EOF所在页尾部清零；fault取得folio锁后必须重检i_size和映射，与truncate竞争时 wholly-beyond-EOF 按Linux规则`SIGBUS`，其他fault错误按Linux `VM_FAULT`语义映射并保留ENOMEM/ENOSPC/EIO诊断与errseq，不得恢复已截断页或笼统吞错。
- 部分`write_end`/fault失败、truncate扩展后缩回、unmap再映射及崩溃重挂均须核对零填充、旧canary、mtime/ctime、errseq和空间账目；允许Linux规定的短写/fault错误，但不允许静默成功、半页旧数据、重复释放或无法最终回收。
- **错误锁存**：`errseq_t`按打开文件描述的`seen`游标报告并只消费相应通知，RAFS卷/文件sticky健康位另存且记录首个错误与范围；推进seen不得清健康位。无关I/O成功、另一描述符报告或重复同步不得擅自清除/重置健康错误；若锁存状态使本次durable条件不成立，重复同步仍须失败，不能因“已经seen”返回0。健康位只能经明确恢复协议和管理员/修复证据解除。

### 4.5 flush、EIO 与 ENOSPC

- 所有定界持久化只允许两种模式：**普通写+FLUSH**，即同一提交边界的全部相关普通写完成后执行设备 `FLUSH` 并等待成功；或 **PREFLUSH+FUA 定界写**，即最后的定界写在发出时同时携带 `PREFLUSH+FUA`，其中 preflush 覆盖同一 commit/superblock 之前的全部相关写（包括多块 commit 的先前分块），FUA 只保证最后写自身。最后定界写完整完成且其 FLUSH 或 PREFLUSH+FUA 成功后，才可确认。
- 多块 commit、A/B superblock、checkpoint 和 WAL 空间复用均须逐个定界遵守上述两种模式；不能假设设备缓存不易失，测试设备必须验证 preflush 覆盖范围和屏障顺序。任一相关写或屏障失败，不得确认提交、推进 superblock/home 或复用其恢复所需 WAL。
- 数据写回、直接 I/O、日志写入或 flush/FUA 失败时，依赖该操作的提交不得确认，相关 `fsync/fdatasync/syncfs`、`msync(MS_SYNC)` 及 `O_SYNC/O_DSYNC` 写必须返回 `EIO`（已有更精确错误时可保留并映射报告）。先前缓冲写成功不能掩盖稍后同步失败。
- Direct I/O、`O_SYNC/O_DSYNC` 写、`msync(MS_SYNC)` 与 `fsync/fdatasync/syncfs` 均纳入 `EIO/ENOSPC/flush` 及累计写回错误契约。错误必须按文件及挂载记录并传播给后续相关同步调用；影响所请求耐久性的空间或写回失败不得返回 0，未重写成功、未完成恢复或未管理员介入时，不得仅因再次调用而清除。
- 失败或结果未知的提交不向调用方确认 durable，也不追溯撤销已返回的错误。恢复必须按实际持久化记录确定已提交连续前缀及闭合依赖，设其末序号为`P`：对首个结果未知的事务`N`，`N`已完整持久化时完整纳入且`P=N`，未持久化时完全不纳入且`P=N-1`，不得任意二选一或部分存在；原`N`调用仍为失败/未知，不得借恢复结果追溯宣称成功，也不得跳过缺口或拼接不同世代。
- **全局WAL提交栅栏**：坏尾无法按协议完整重写，或任一commit的写/FLUSH/PREFLUSH+FUA结果未知时，必须在整个RAFS实例锁存fence，而非只停止相关业务。解栅前禁止分配或发布任何更晚sequence、禁止所有后续业务提交及任何后续durable成功（包括无关文件的N+1、fsync/syncfs/O_SYNC/O_DSYNC/msync），并停止checkpoint越点和WAL复用；仅受控恢复器可确定`P`、隔离坏尾、在`K=P`安全checkpoint并开新epoch，确认双superblock发布和引用闭包后才能显式解栅，否则保持只读/拒绝写。解栅后的下一新事务使用`P+1`：若`N`实际完整持久化，则下一为`N+1`；若`N`未持久化，则旧epoch完全隔离后，新epoch的下一新事务可使用`N`。禁止的是旧epoch内复用未知编号、同epoch重号或跳号，不是永久禁用一个从未提交的序号；原`N`调用的失败/未知结果不因此改变。T09～T11必须对两个恢复分支均证明：栅栏期间无关N+1失败，且无记录、无运行时/恢复可见状态、无durable成功；解栅后均从`P+1`继续，分别验证`N+1`与`N`两种后继。
- `ENOSPC` 的预留闭包必须包含数据、最大COW元数据、目录/树分裂、orphan/final-free、allocator/free-space自身COW、ref overflow对象及WAL记录/定界写；证明free-space COW递归的有界不动点后才可发布。abort只在I/O静止后原子释放未用账目，未知结果不得提前释放或重用，retry使用新事务并防止双重记账；组提交逐事务可解释。写不出任何字节时返回`-1/ENOSPC`，允许Linux短写且只承诺实际字节。
- checkpoint到`K<C`时须为并发`>K`提交保留旧/新根和WAL，不得混入home或饿死恢复；盘满时unlink/truncate、orphan最终回收、WAL提交与checkpoint自身仍需COW/日志空间，禁止“为腾空间删除→删除需checkpoint→checkpoint需空间”的无界递归。M0须固定独立、有限的应急预留和出口，只供回滚/必要应急提交、解链/最终回收及恢复checkpoint/epoch，不供普通写且不得绕过全局fence；不足时进入只读并依赖离线fsck。T07/T09～T11/T20须在安全点前后验证实际最终回收和再分配，不能只看空闲计数。
- 空间恢复后须由显式重试/恢复流程取得新的成功确认，不能追溯把此前失败改成已确认 durable；恢复后事务完整存在也不改变原调用的失败或未知结果。
- 日志空间不足与数据空间不足分别计量和注入；恢复、只读挂载和健康数据读取不得依赖先获得大量新写空间。

## 5. 故障模型与检测边界

| ID / 故障 | 必须假设与检测 | 恢复/传播要求 |
|---|---|---|
| F-POWER 断电/内核崩溃 | 任意未 flush 易失缓存丢失，设备可在任意写边界停止 | 已确认 durable 状态保留；仅恢复完整事务，重挂载必须通过一致性检查。 |
| F-SHORT 短写 | 设备仅写部分请求却可能返回错误，不能假定剩余字节不变 | 以长度、序号、校验和和提交点识别；不提交、不确认，向上传播错误。 |
| F-TEAR 撕裂写 | 单个逻辑写只落盘一部分，或同块混合新旧字节 | 日志/元数据提交不能被误判完整；数据校验失败返回 `EIO` 并隔离，不拼成有效对象。 |
| F-TAIL 日志坏尾/回绕 | 尾部截断、垃圾记录、旧世代记录、序号回绕后残片 | 提交记录含代际和可防回绕混淆的序号；停在最后完整连续提交点，禁止跳过坏洞继续重放。 |
| F-BIT 位翻转 | 数据、日志或元数据静默改变但设备仍返回成功 | 校验和/代际检测，读返回 `EIO` 并记录证据；校验和只检测，不凭空修复。 |
| F-MIS 错位写 | 正确字节写到错误对象、偏移或旧代际位置 | 校验上下文绑定对象、逻辑位置和代际；命中即拒绝使用，不仅校验字节内容。 |
| F-SECTOR 单盘坏扇区 | 永久或间歇读/写失败，可影响数据、日志或关键元数据 | 返回 `EIO`，按影响范围隔离并进入第 6 节流程；不得把不可读块当零填充或健康数据。 |
| F-DISK 整盘失效 | 全卷不可读、设备消失或不可信 | 本盘无法保证恢复；只依赖异盘或异机备份，执行恢复演练并如实计算 RPO/RTO。 |
| F-FULL ENOSPC | 数据、inode、xattr 或日志空间耗尽，可能发生在写回而非写调用时 | 按 DUR 错误契约传播，保持已提交状态可恢复，不覆盖健康数据换取表面成功。 |
| F-CLOCK 时钟回拨 | wall clock 可回拨、跳变或跨机不可比 | 日志排序、代际和快照先后使用持久化单调序号，不用 mtime/墙钟决定提交；时间戳只作元数据。 |

- 校验和命中正确只能证明“与所存校验信息一致”，不能证明业务内容绝对正确；校验和失败也没有足够信息重建原值。
- 只有存在独立、经校验且代际正确的副本时，T13 才可在 M0 批准的冗余范围内选择它修复；没有合格副本时必须报告不可恢复。校验和本身只检测，不得无证据选择“看起来较新”的副本。
- T10 必须覆盖关键 I/O 故障，T14 必须覆盖完整损坏矩阵；二者均为每类负责故障提供可重复注点、错误码、卷状态、日志证据和恢复断言，T12 验证传播与隔离，不能只验证进程不崩溃。

## 6. 单盘降级、隔离、抢救与整盘恢复

- **RES-01 只读降级**：日志、superblock、核心分配元数据写失败或 flush 失败时，必须停止新写并自动或经明确管理操作切为 `EROFS` 只读；不得继续写可能扩大损坏的范围。
- **RES-02 数据错误隔离**：单个数据对象校验失败/坏扇区可先隔离到对象或范围，访问返回 `EIO`；若无法证明隔离不影响全局元数据/日志，则升级为整卷只读。健康路径能否继续必须由测试证明。
- **RES-03 证据保留**：记录设备、逻辑范围、匿名对象、代际、错误类型、首次/最近单调事件序号和处置状态；不得在原盘“修复”中覆盖唯一证据。
- **RES-04 抢救**：提供离线只读扫描/导出，逐个复制校验通过且依赖闭合的文件、目录和快照引用到健康介质；输出成功、跳过、不可读清单并核验副本，不声称抢救了损坏对象。
- **RES-05 备份边界**：整盘失效只能从异盘或异机备份恢复；备份必须独立故障域、定期校验并演练恢复。快照仍依赖原卷，不单独满足此要求。
- RAID 只可能改善特定设备故障下的可用性，不会自动修正所有静默损坏，也不能替代独立备份；RAFS 第一阶段不宣称 RAID 自愈或跨盘自动修复。

## 7. 快照 MVP 与回滚边界

- **SNAP-01 保留点**：MVP 只保留离散、命名/编号的快照级回溯点；不记录任意时间点连续历史，不承诺在两个快照之间任意 PITR。
- **SNAP-02 只读历史**：成功创建的快照不可原地修改，其文件、目录、xattr 和权限视图固定；历史读取与当前可写 HEAD 有明确代际隔离。
- **SNAP-03 崩溃一致**：快照绑定唯一已提交日志序列及依赖，创建元数据成功返回前必须持久化。崩溃后只能出现完整快照或没有该快照，不能出现可枚举但缺块/缺引用的半成品。
- **SNAP-04 未同步数据**：普通页缓存中的未提交写不必进入快照；需要包含时，应用必须先执行明确同步/checkpoint。快照创建成功不能追溯使先前未确认写获得 durable 承诺。
- **SNAP-05 应用一致**：数据库等应用须先 quiesce 写入，执行其 checkpoint/日志切换与文件系统同步，再创建快照，最后恢复写入；未执行该协议只承诺崩溃一致，不承诺应用事务完整。T26 的 freeze/snapshot/export/thaw 钩子必须验证顺序、幂等、超时和失败回滚，参考驱动不得冒充真实应用验收。
- **SNAP-06 离线回滚**：回滚仅允许卷卸载且无活动映射/描述符时执行；工具先验证目标快照，再把可写 HEAD 原子切换到目标代际。切换后的写入不出现在 HEAD，既有只读快照不自动删除，失败时保持原 HEAD 或完整新 HEAD；目标不明、仍挂载或前置检查失败必须拒绝。
- **SNAP-07 容量与备份**：快照会保留数据并消耗容量，其保留/删除必须可观测；快照不是异盘备份，不扩大第 4 节对坏盘/整盘失效的承诺。
- T18—T22 必须覆盖创建并发写、创建/COW/删除/GC/索引/回滚各阶段崩溃、快照后删除/重写、空间耗尽和损坏目标拒绝，并独立执行 fsck 与数据核对；T23 必须在快照实现合入后重新执行全部核心性能门禁。

## 8. 性能验收契约

- **PERF-01 路径**：只在 Linux 原生内核挂载的 RAFS 与同机原生 ext4 上验收；FUSE、用户态模拟、内存盘替代目标设备或绕过 flush 的结果均不计入门禁。
- **PERF-02 配置**：RAFS 默认日志、数据/元数据校验和及必要 flush 全部开启；ext4 使用 `data=ordered` 并记录实际挂载/格式化参数、设备缓存策略和内核版本。不得为 RAFS 关闭安全特性取得比值。
- **PERF-03 核心负载**：T15/T16 对 T01 manifest 中 WL-EVT、WL-SMALL、WL-VEC、WL-IDX、WL-SQL 逐项运行。每项预先指定吞吐或 IOPS 为主指标，p99 必须对应同一已定义操作集合，不得测后挑指标。
- **PERF-04 门槛**：每一核心负载均须满足 `RAFS 吞吐或 IOPS / ext4 吞吐或 IOPS >= 1.00`，且 `RAFS p99 / ext4 p99 <= 1.00`；不能用多负载平均、最佳单次或某一项优势抵消另一项失败。
- **PERF-05 公平性**：使用等价数据、工作集、并发、缓存冷热流程和空间占用条件，避免设备磨损/位置偏差；原始结果包含每轮测量、方差/区间、异常和失败，不只提交比值。
- **PERF-06 正确性优先**：性能运行同时执行结果与持久化校验；任何静默错数据、跳过同步或错误未传播都使该轮无效，不能计为性能通过。
- **PERF-07 快照后重测**：T23 必须在快照及回滚代码合入目标分支后，以默认配置、约定快照数量/年龄和 COW 工作集重跑 T15—T17 冻结的 G4 全套场景；沿用合入前结果不能通过 G5，T27 还须执行 RC 性能回归。
- **PERF-08 M0 正式协议**：T02 须在 M0 形成候选性能协议，逐 `case_id` 固定主指标、p99 操作集合、最少样本数/轮次、缓存冷热流程、QD/并发、Direct/Buffered 类型、噪声控制与无效轮判定规则，以及数据校验和、完整 RAFS `fsck`/ext4 `e2fsck` 的执行与通过条件；协议还须记录环境、数据集和原始证据格式。任何必填字段为空或仍为 TBD/TBC，G0 均不通过，不得测后补规则或丢弃不利轮次。
- T03 必须按上述候选协议建立正式 ext4 基线并由 T04 确认。若 T04 的 ADR 评审改变协议任一字段，必须按修订协议重跑 T03、更新 E03，并再次完成 T04 确认后才可通过 G0；不得沿用变更前的基线。
- 除上述门槛比值外，本文不预填吞吐、IOPS、p99 或提升百分比；实际数值只能来自可复核报告。

## 9. M0 必须冻结的可验证目标

以下均为 **M0 候选基线**，不是已批准结论；须在 M0 填齐并经 T04 确认，G0 通过后才冻结。每项强制 LIFE 目标（包括容量、格式兼容和各类 RPO/RTO）及 PERF-08 均须附目标值/边界、适用故障域、测量方法、具名负责人和可复核的 M0 证据链接；后续测试证据可另增，但不能替代 M0 基线记录。任何必填值、方法、负责人或证据为空、仍标 TBD/TBC 或仅写“待冻结”，**空缺即 G0 不通过**，不得推迟到 G6 补填，也不得伪造未评审数值。

| ID | M0 交付物 | 验证方法与禁止误解 |
|---|---|---|
| LIFE-RPO-CRASH | 崩溃/断电 RPO：已成功 durable 操作不得丢失；未同步操作不作零丢失承诺 | T10/T14 在同步边界故障注入并比对持久化状态；这是正确性契约，不等于整盘备份 RPO。 |
| LIFE-RPO-DISK | 整盘失效 RPO 目标值及备份最大间隔 | 用异盘/异机备份时间戳、可恢复序列点和恢复演练验证；不得由快照数量推导。 |
| LIFE-RTO-MOUNT | 崩溃后自动恢复到只读/可写挂载的 RTO 目标 | 在 M0 冻结的容量、日志长度和故障集上计时，从故障发生到规定服务可用，报告分布。 |
| LIFE-RTO-RESTORE | 整盘失效后恢复服务的 RTO 目标及数据规模 | 包含发现、准备介质、恢复、校验和应用启动，不只测文件复制时间。 |
| LIFE-CAP | 最大/最小卷、文件、inode、目录项、链接、xattr、映射、日志和快照数；支持容量与实测容量分别列出 | 边界值和超限错误测试；另测高占用、快照保留、碎片和 ENOSPC 下恢复，不能用理论字段宽度冒充实测支持。 |
| LIFE-FORMAT | 磁盘格式版本、必选/可选 feature bit、校验和算法与升级兼容矩阵 | 旧版读写、未知必选特性安全拒绝、可选特性降级、失败升级及工具版本测试；未评审前不宣称稳定格式。 |
| LIFE-UPGRADE | 软件升级/回退策略及是否允许旧内核挂载新格式 | 只有明确列入矩阵的组合才算支持；不支持必须拒绝挂载或只读，不得静默改写格式。 |
| LIFE-BACKUP | 备份一致性、保留、加密/敏感信息边界、恢复校验及异故障域要求 | 定期抽样与完整恢复演练；RAID/同盘快照不计为独立备份。 |
| LIFE-SNAPSHOT | M5 使用的无快照基线 `S0=0`、日常快照保留量 `S1` 和设计上限 `S2` 的候选值/边界、保留年龄与容量条件 | M0 填齐 `S1/S2` 并经 T04 确认，T20/T23 按 `S0/S1/S2` 验证；不得以理论字段上限冒充实测设计上限。 |
| LIFE-SOAK | M6 长稳正式时长的候选值、负载/故障组合、采样间隔和中止/无效轮规则 | M0 填齐并经 T04 确认，T27 按冻结协议报告完整时长、故障和校验证据；不得用短测外推。 |
| LIFE-SLO | 支持的部署矩阵、资源上限、可观测指标和支持周期 | 在声明的内核、架构、块设备和容量矩阵实测；未覆盖项标未知而非默认支持。 |

**M0运行时与平台终态矩阵（LIFE-CAP/LIFE-FORMAT/LIFE-SLO，T02/E02、T04/E04）**还必须冻结：

- generation、WAL epoch、commit sequence、snapshot sequence及对象代际的宽度、初值和最大值；扫描起点`H+1`和恢复后继`P+1`在最大值处均不得计算成0。任一运行时序号耗尽后相关对象/卷进入明确只读终态，要求离线扩宽迁移，checkpoint、新epoch、重挂或重试均不得静默归零/重用；恢复遇到越界后继视为损坏并停在合法前缀。
- `LBA+len`、逻辑/物理块换算、`offset+len`、`i_size`、`pgoff+pages`、cookie/d_off及内核到用户ABI窄化全部先checked-add/convert再执行；分别固定`EINVAL/EFBIG/EOVERFLOW/ENOSPC/EIO/EROFS`，任何失败均不改变位置或发布部分元数据。T06/T07/T08覆盖最大扇区、文件尾、PAGE_SIZE边界、32/64位`dirent`及sequence末值。
- 支持矩阵逐行列出内核版本、架构、内核PAGE_SIZE（4K/16K/64K等）、磁盘固定little-endian与主机转换、RAFS块长、logical/physical sector、DIO地址/偏移/长度对齐及查询接口；未测组合标不支持而非推定。32位用户ABI在64位内核的compat测试与32位内核是两条独立行，分别验收off/time/ino/d_off/iovec/ioctl布局，不能相互替代。
- 裸盘、DM、MD和multipath分别记录FLUSH/FUA/PREFLUSH传播、cache模式和路径切换：FLUSH可用可验时接受普通写+FLUSH，FUA另可验时才接受PREFLUSH+FUA；不能证明前置刷新覆盖的组合拒绝RW，只可在纯内存恢复且无需写盘时RO，否则reject。多路径任一成员能力不一致或运行中降级须停止RW并重新验证，不能只信逻辑设备一个flag。
- **迁移首选并作为首版唯一候选路径**：源卸载（或禁止恢复写的只读挂载）并保持哈希不变，离线写入未发布的新目标镜像，完成全量结构/fsck、数据/元数据哈希和新旧二进制挂载矩阵后，由人工或外部编排卸载源并切换目标；不宣称跨镜像块设备切换本身原子。T06/T27覆盖迁移每步的旧二进制读源/按feature协商目标（新布局或incompatible必须拒绝）、新二进制读源/RO验证目标/切换后RW，及源哈希、目标fsck和重复恢复。任何原地迁移必须另立ADR，先持久化首版旧实现能识别的migration guard，再定义逐阶段恢复；不得借本计划预先许可。
- 未知read-only-compatible位遇到dirty WAL时默认连恢复视图也拒绝；只有该feature规范明确证明旧恢复器可安全纯内存重放且通过对应测试才允许RO，不能checkpoint、清位或写回。clean视图仍须满足该位可忽略契约。

M0 评审必须引用 T01 实测画像、T02 决策记录、按候选协议形成的 E03 和 T04 ADR 记录；任何数值或协议变化都须更新验证方法、负责人、证据、追踪表和发布说明。T04 改变性能协议时，重跑 T03 并更新 E03 是 G0 前置条件；不得倒填“已批准”或把计划中的数值写成实测结论。

## 10. 门禁与需求追踪

### 10.1 G0—G6 定义

| 门禁 | 必备出口证据 |
|---|---|
| G0 / M0 规划与基线 | E01—E04：T01 可重放负载、T02 可测试契约/RPO-RTO 及全部 M0 候选基线、T03 按候选协议形成可独立复现的正式 ext4 基线、T04 六份 ADR 与候选基线评审均被接受；所有强制目标/方法/负责人/证据无空缺或 TBD/TBC，协议变更后的 T03/E03 重跑条件已满足，阻塞异议已关闭。 |
| G1 / M1 核心文件系统闭环 | E05—E08：构建/工具/模拟块设备、格式编解码与 fuzz、核心 POSIX、xfstests/fsx/fsstress 及写入—卸载—fsck—重挂—核对闭环通过。 |
| G2 / M2 WAL 与基础恢复 | E09—E11：WAL 写序、sync、两种定界持久化模式和关键 I/O 故障契约通过；fsck 对故障镜像可重复检查/修复，无静默损坏或虚假成功。 |
| G3 / M3 韧性与损坏恢复 | E12—E14：校验/EIO/只读/隔离、批准范围内冗余/scrub/salvage 和完整损坏矩阵通过，不可恢复场景明确失败关闭。 |
| G4 / M4 Linux 原生性能 | E15—E17：T01 全场景在原生 RAFS/ext4 路径达到 PERF-04，逐次结果和离散度可复核，G4 基线被冻结供 T23。 |
| G5 / M5 快照与回滚 | E18—E23：快照根/COW、只读历史/时间索引、retention/GC、离线回滚和全阶段崩溃通过；T23 快照后原生性能重测通过。 |
| G6 / M6 异盘恢复与发布 | E24—E27：异盘完整/增量及断链、新盘 RPO/RTO、agent 钩子、长稳/升级/手册/RC 回归通过；发布评审明确批准。 |

### 10.2 T01—T27 追踪表

任务编号、依赖和交付物以 [plans/TODO.md](TODO.md) 为执行索引；下表不新增任务，只给出需求锚点与证据槽位。**E01—E27 均为待产生证据，链接槽位不代表完成。** 任一门禁失败须按 TODO 增加 `FIX-Mx-序号`，修复复验前不得进入下一阶段。

| 任务 / 证据 | 需求锚点 | 门禁 | 最低可追踪证据 |
|---|---|---|---|
| T01 / E01 | 五类 WL、LIFE-CAP 输入 | G0 | 脱敏轨迹/生成参数、场景 ID、环境、重放与覆盖缺口；无臆测数值。 |
| T02 / E02 | 第 3—9 节全部契约 | G0 | 本文、VFS入口/helper/callback/errno矩阵、目录/时间/平台/序号终态与迁移决策、故障矩阵、RPO/RTO口径、全部M0候选值/方法/负责人/证据及PERF-08正式协议。 |
| T03 / E03 | PERF-02/03/05/08、五类 WL | G0/G4 输入 | 按 M0 候选协议执行的正式 ext4 基线：环境 manifest、mkfs/mount、数据集、逐次原始结果、完整校验/e2fsck 与独立复现。 |
| T04 / E04 | OBJ、全部 ADR 关联需求及 M0 基线 | G0 | 六份 ADR 备选/后果/延期记录、需求—ADR—任务—证据关系及候选基线确认；若改变协议，须附重跑后的 E03。 |
| T05 / E05 | OBJ-01、F-* 注入基础 | G1 | 干净构建、mkfs/mount/fsck、CI 和短 I/O/EIO/掉电/写序模拟设备。 |
| T06 / E06 | LIFE-FORMAT/LIFE-CAP、F-BIT、首版快照/引用格式 | G1 | superblock/checksum、序号耗尽/窄化、平台编码、快照根/描述符、溢出引用对象的固定向量与fuzz，以及feature/migration guard/离线镜像迁移边界。 |
| T07 / E07 | 第3节P-*、F-FULL、DUR rename及页缓存/orphan/引用生命周期 | G1 | VFS全入口、目录图/dentry/readdir、mmap/DIO/truncate/fault零填充、O_DIRECT、同步语义、预留闭包、ref/orphan/final-free及ENOSPC测试。 |
| T08 / E08 | P-*、VFS并发、DUR崩溃可见性 | G1 | xfstests/fsx/fsstress及helper/io_uring/readdir/rename/mmap-DIO定向原日志、支持功能零skip/xfail/exclude证明，及压力后fsck/重挂/数据核对。 |
| T09 / E09 | DUR-01—04、同步/rename/Direct I/O、全局fence与预留 | G2 | WAL边界/重放/checkpoint、两种定界模式、全部同步接口、errseq/sticky健康、无关N+1拒绝及N双分支、预留/回滚和逻辑时钟证据。 |
| T10 / E10 | F-POWER/SHORT/TEAR、DUR错误传播与全局fence | G2 | WAL/数据/元数据/checkpoint的EIO、短写、撕裂、flush、掉电矩阵；N持久化/未持久化两分支均证无关N+1失败、不提交且不报durable成功。 |
| T11 / E11 | 第4.4—4.5节、[002第7/9节](002-architecture-and-journal.md)、F-POWER/SHORT/TEAR、LIFE-RTO-MOUNT | G2 | 只读检查、连续前缀`P`确定、坏尾隔离、安全checkpoint/新epoch/双superblock后解栅、两分支按`P+1`续写、重复恢复、orphan/final-free及旧home/WAL引用不提前释放；不可安全修复明确报错。 |
| T12 / E12 | F-BIT/SECTOR、RES-01/02、EIO/EROFS及sticky健康 | G3 | 端到端校验、errseq按seen报告与健康锁存分离、只读降级、对象隔离和健康访问边界。 |
| T13 / E13 | 校验修复边界、RES-03/04/05 | G3 | 批准范围内冗余、scrub、salvage、审计和不可恢复升级；无凭空修复。 |
| T14 / E14 | 第 5 节全部 F-*、LIFE-RPO-CRASH | G3 | 位腐/撕裂/陈旧/错位写等镜像与发现—处置—fsck/scrub/salvage 路径。 |
| T15 / E15 | PERF-01—06、五类 WL | G4 | 原生性能矩阵、逐次吞吐/IOPS/p99、资源利用与瓶颈归因。 |
| T16 / E16 | PERF-03—06、LIFE-CAP 水位 | G4 | T01 全场景及顺序/随机/元数据/混合/并发/容量矩阵，无场景遗漏。 |
| T17 / E17 | PERF-04/05/06 | G4 | 独立阈值复核、离散度、已知回归、二进制/环境哈希和冻结 G4 基线。 |
| T18 / E18 | SNAP-01/02/03/04/07 | G5 | 完整用户快照创建、只读视图、引用、COW、持久化生命周期及无悬空引用测试；不替代 T06/T07/T09/T11 的首版格式与恢复验收。 |
| T19 / E19 | SNAP-01/02/04/05 | G5 | 快照操作、只读历史、时间索引和未提交数据边界测试。 |
| T20 / E20 | SNAP-07、LIFE-CAP/LIFE-SNAPSHOT | G5 | 按 M0 的 `S0=0/S1/S2` 验证 retention/GC/配额/并发、空间耗尽、历史保留与可观测性。 |
| T21 / E21 | SNAP-06 | G5 | 卸载状态目标确认、WAL/后续快照处置、新副本回滚及 fsck/哈希核对。 |
| T22 / E22 | SNAP-03/06、DUR 崩溃可见性 | G5 | 创建/COW/删除/GC/索引/回滚全阶段崩溃矩阵及独立 fsck。 |
| T23 / E23 | PERF-07/08、LIFE-SNAPSHOT、五类 WL | G5 | 在 M0 的 `S0=0/S1/S2` 快照数量/年龄与 COW 工作集下按正式协议重测 G4 全场景，保存原始比值及完整校验。 |
| T24 / E24 | RES-05、LIFE-BACKUP/LIFE-RPO-DISK | G6 | 异盘完整/增量流、manifest、链身份、新增/删改及完整恢复哈希。 |
| T25 / E25 | LIFE-RPO-DISK/LIFE-RTO-RESTORE、RES-05 | G6 | 非实现者新盘演练、逐次 RPO/RTO、缺失/损坏/乱序增量断链。 |
| T26 / E26 | SNAP-05 | G6 | freeze/quiesce、snapshot/export、thaw/resume 的顺序/幂等/超时/失败协议。 |
| T27 / E27 | LIFE-FORMAT/UPGRADE/SLO/SOAK、全部发布需求 | G6 | 按M0冻结时长执行长稳混合故障、离线新镜像迁移逐步新旧二进制/源哈希/fsck、平台/compat矩阵、手册、RC全量（支持功能零排除）与T23性能回归及发布结论。 |

### 10.3 G0 评审清单

- [ ] README、TODO 与六份适用 ADR 的链接、编号和责任边界已核对，无重复任务或孤立需求。
- [ ] T01 能覆盖五类核心负载，所有画像字段均可由实测取得，未把假设写成结论。
- [ ] 第一阶段支持/不支持项及全部 T02 未决项已有明确处理，无“完整 POSIX”笼统声明。
- [ ] VFS入口/helper/callback/errno、目录图与dentry/readdir、时间/权限/限制、平台/compat/序号终态和离线新镜像迁移均形成可执行M0矩阵；声明支持功能在T08/T27没有skip/xfail/exclude。
- [ ] sync、Direct I/O、同步标志写、`msync`、rename、目录项、崩溃可见性、两种定界持久化模式及 flush/EIO/ENOSPC 均有可故障注入的断言。
- [ ] 全局WAL fence期间N/N+1双分支均禁止后续业务提交/durable成功、解栅后按P+1续写，完整预留/应急出口、orphan最终回收、mmap/DIO/truncate/fault一致性及errseq/sticky健康分离均映射T06～T12/T20/T27，无仅靠设计文字豁免的发布阻塞项。
- [ ] 单盘降级、抢救和整盘异介质恢复边界清晰；校验和、RAID、快照均未被误述为万能修复/备份。
- [ ] 所有强制 LIFE/容量/格式兼容/RPO/RTO 目标及测量方法、负责人、M0 证据均已填齐，`S0=0/S1/S2`、长稳时长和 PERF-08 候选协议已经 T04 确认；任何空缺或 TBD/TBC 均阻止 G0。
- [ ] T03 使用候选协议形成正式基线；T04 若改动协议，E03 已来自重跑后的 T03。快照 MVP、性能比值可验证，快照合入后重测为不可豁免门禁。
