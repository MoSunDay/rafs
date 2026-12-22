# ADR 007：纯函数式 COW 可写分支、AI 原生原语与零 C 依赖 FUSE3 挂载

> 状态：**架构增补决策（面向 RAFS AI-Native 可运行实现）**
> 关联：[008 AI-COW 增补规范](../008-ai-cow-and-multi-agent.md) · [ADR 001](001-linux-native-and-fuse.md) · [ADR 002](002-on-disk-format-and-wal.md) · [ADR 004](004-cow-snapshot-lifecycle.md)

## 1. 背景

在多 AI Agent 并发编程与实验场景中，只读快照（ADR 004）解决了时间回溯，但没有解决“32 个 Agent 同时从同一个项目派生可写沙箱且零数据拷贝”的核心痛点。此外，宿主机目标环境已具备 `rustc 1.100.1`、`/dev/fuse`（Linux FUSE ABI 7.34）与 `fusermount3`，但未预装 `libfuse3-dev` C 开发头文件。

## 2. 决策项

### 决策 A：纯函数式持久化 COW 树作为分支与快照统一底座

- **方案**：文件系统树采用不可变代数数据类型（`struct`/`enum`）配合 `Arc` 结构共享和模块级纯函数转换 `(FsTree, Storage) -> Result<(FsTree, Delta)>`，每个节点维护 Merkle `tree_hash`。
- **理由**：
  1. 快照与可写分支共享同一底层表达：创建快照或派生分支均为 O(1) 根引用克隆，零数据块复制。
  2. 任意写操作失败天然具备原子性（旧树引用未被修改，零半写污染）。
  3. Merkle `tree_hash` 直接支撑 O(changed) 结构化 Diff 与 LCA 3-Way Merge，避免扫描未变更子树。

### 决策 B：内容寻址 Extent 池（CRC32C + SHA-256）与双 Superblock + 有界 WAL

- **方案**：所有文件数据按 4 KiB 块切片存入单容器 Extent 池，每块绑定 CRC32C 与 SHA-256 摘要，并维护全局 `sha256 -> ExtentId` 去重索引与精确引用计数；元数据提交遵循 `data=ordered` 顺序写入有界 WAL 并交替更新双 Superblock（A/B Slot）。
- **理由**：在满足崩溃一致性、坏尾隔离与位腐检测的同时，天然赋予多 Agent 并发场景跨分支数据去重能力，并支持 `fsck` 精确引用对账与增量 Delta 导出。

### 决策 C：将 AI 治理原语下沉至文件系统引擎层

- **方案**：在引擎层统一实现分支独占 COW 配额（`EDQUOT`）、分支 TTL 租约自动回收、路径只读护栏（`EROFS`）、步骤级语义 Checkpoint、只追加审计流与元数据/标签快查索引。
- **理由**：相比在每个 Agent 框架外围用胶水脚本包装，将配额、护栏与审计内置到文件系统引擎层可对 CLI、API 与 FUSE 挂载的所有进程（含任意 Bash 子进程）强制生效，防止绕过。

### 决策 D：纯 Rust `/dev/fuse`（Linux ABI 7.34）直接协议实现

- **方案**：`rafs-fuse` 仅依赖 `libc` 直接实现 Linux 内核 `/dev/fuse` 协议 7.34，不依赖 `libfuse3-dev` 或外部 C 绑定；同时提供统一多分支挂载布局（`/main`、`/branches/*`、`/snapshots/*`）并支持 `FUSE_COPY_FILE_RANGE` 与 `FICLONE` ioctl。
- **理由**：消除系统 C 开发包依赖，实现全离线静态可构建，并让标准 POSIX 工具（`git`、`python3`、`cp --reflink=auto`、并发 Shell Agent）零改造接入 RAFS COW 分支。

## 3. 边界与权衡

- **与 ADR 001 一致**：FUSE3 挂载提供真实的 POSIX 可用性与多 Agent 并发验证，但不冒充远期 Linux 内核原生块设备模块的 G4/G5/G6 内核态性能签署。
- **文件与模块约束**：按 crate 与单一职责拆分模块，确保每个新增源码文件 `<= 400` 行，便于独立评审、单测与演进。
