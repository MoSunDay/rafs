# 008：面向 AI 多 Agent 的写时复制分支与原生能力增补

> 状态：**架构增补基线（与纯 Rust 引擎 + FUSE3 原型/实时挂载协同演进）**
> 关联文档：[项目 README](README.md) · [002 架构与日志](002-architecture-and-journal.md) · [003 韧性与恢复](003-resilience-and-recovery.md) · [004 快照与时间回溯](004-snapshot-and-time-travel.md) · [ADR 007](adr/007-writable-cow-branches-and-ai-primitives.md)

## 1. 背景与核心缺口

`001—007` 基线奠定了 RAFS 的持久化格式、WAL、校验韧性与只读 COW 快照契约，但面对**高并发多 AI Agent 协作编程、评测、推理与实验探索**场景，仅具备只读快照与离线回滚仍存在三大核心缺口：

1. **多 Agent 并发拷贝瓶颈**：只读快照无法直接作为可写工作区。当 16—64 个 Agent 同时在同一个代码仓或数据集上并行试错时，传统方案只能不断 `cp -r` / `git clone`，造成严重的 I/O 放大、启动延迟与磁盘空间爆炸。
2. **并行探索后的审查与合入断层**：多个 Agent 在各自沙箱修改文件后，缺乏基于文件系统底层 COW 树的 O(changed) 结构化 Diff、基于最近共同祖先（LCA）的 3-Way Merge 及冲突原子保护。
3. **AI 场景安全防爆与可观测缺失**：缺乏针对失控 Agent 的分支独占配额（`EDQUOT`）、僵尸沙箱 Lease/TTL 自动回收、防篡改评测基线的只读护栏路径、步骤级语义 Checkpoint 与不可变审计事件流、以及内容哈希/语义标签快查索引。

## 2. 面向 AI 的八大补齐能力矩阵

| 编号 | 能力域 | 核心语义与接口 | 解决的 AI 痛点 |
| --- | --- | --- | --- |
| AI-01 | O(1) 可写 COW 分支（Branch Fork） | `branch fork <src_ref> <name>`；从任意快照或分支零数据拷贝派生独立可写树，支持多层分支 DAG、并发隔离、reset/promote/delete | 多 Agent 秒级启动隔离沙箱，彻底消除 `cp -r` |
| AI-02 | 文件与范围级 Reflink | `clone_file` / `clone_range` 及 Linux `copy_file_range` / `FICLONE` | 大模型权重、数据集、构建缓存按需写时复制 |
| AI-03 | O(changed) Merkle 结构化 Diff | 利用不可变目录/文件节点 `tree_hash` 剪枝跳过未变更子树，输出 JSON 变更路径与 4 KiB 块差异 | LLM/Orchestrator 毫秒级获知 Agent 改动，无需全树扫描 |
| AI-04 | LCA 3-Way Merge 与冲突裁决 | 基于分支 DAG 共同祖先做三方合入，支持 `abort`/`ours`/`theirs`，冲突零污染并自动保留合并前安全快照 | 多 Agent 并行改动安全合回主干 |
| AI-05 | 步骤级语义 Checkpoint 与审计流 | 绑定 `agent_id/task_id/step/tool/reason` 的轻量检查点与只追加变更流（`log` / `audit` / `changed-since`） | 防止 Agent 幻觉破坏环境，任意工具调用步秒级回溯 |
| AI-06 | 跨分支 SHA-256 块级去重与端到端校验 | 4 KiB Extent 双重校验（CRC32C + SHA-256），相同内容跨分支物理共享并精确维护引用计数 | 多 Agent 产生相同构建产物/依赖时大幅节省空间 |
| AI-07 | 独占 COW 配额、TTL 租约与只读护栏 | 分支独占字节与 Inode 限额（共享基线 0 计费，超限 `EDQUOT`）、TTL 自动 GC、glob 只读护栏（`eval/**` 返回 `EROFS`） | 防止单个失控 Agent 写爆磁盘或篡改评测脚本（reward hacking） |
| AI-08 | 元数据/标签/哈希快查与增量同步 | 按 glob/后缀/SHA-256/xattr 标签/变更基准毫秒查询；带链完整性校验的全量与增量 Delta `export`/`import` | 替代慢速递归 `find`/`stat`，支持多节点集群增量搬运 |

## 3. 核心架构与纯函数式持久化模型

### 3.1 结构共享 COW 树与 Extent 池

- **不可变节点结构共享**：文件数据切分为 4 KiB 对齐 Extent（存入容器 Extent Pool 并携带 CRC32C 与 SHA-256 摘要）；目录与 Inode 通过不可变持久化树组织，节点自带 Merkle `tree_hash`。
- **O(1) 快照与分支派生**：创建只读快照或可写 COW 分支时，只复制树根句柄并持久化元数据提交记录，不复制任何数据 Extent；任何文件覆盖写仅复制受影响的 4 KiB 块与祖先路径节点。
- **跨分支去重（Content-Addressed Dedup）**：写入 Extent 时若 SHA-256 命中现有有效块，直接复用 `ExtentId` 并递增引用计数，在多 Agent 并发构建场景中显著降低写放大与空间占用。

### 3.2 多 Agent 并发与隔离语义

- **读写并发**：不可变快照与已提交 Extent 为只读不可变对象，支持任意数量 Agent 无锁/共享并发读取；不同可写分支拥有独立状态根，写操作在分支内纯函数式生成新树并经序列化 WAL 屏障原子提交。
- **统一多分支 FUSE3 视图**：Linux `/dev/fuse`（ABI 7.34）实时挂载支持单分支直挂与统一多分支视图：
  - `/main`：主干可写工作区；
  - `/branches/<branch>`：各 Agent 独立可写 COW 沙箱目录；
  - `/snapshots/<snapshot>`：只读不可变历史视图（任何写/删返回 `EROFS`）；
  - `/.rafs/status.json`：卷健康、分支/快照数量与空间统计只读视图。

### 3.3 计费、护栏与崩溃一致性不变量

- **INV-COW-ISO**：任意分支 `B1` 的写、截断、重命名或删除不得改变其基准快照或兄弟分支 `B2` 的任意字节与元数据。
- **INV-QUOTA-EXCL**：分支配额仅计费分支独占 COW 字节（相对所有基准快照与其他活跃分支的私有物理块）及该分支 Inode 数；超限必须原子拒绝返回 `EDQUOT` 且零残留脏块。
- **INV-GUARD-ENFORCE**：命中只读护栏规则（含通过父目录重命名、硬链接或目标覆盖绕过尝试）的所有写/删/改名操作均返回 `EROFS`/`EACCES` 并追加审计事件。
- **INV-WAL-DURABLE**：数据 Extent 必须先于引用它的 WAL 事务提交记录与双 Superblock（A/B 交替代次 + CRC32C）落盘并执行 `fsync`；坏尾截断或单份 Superblock 损坏可通过最高合法代次与连续前缀安全恢复。
- **INV-NO-SILENT-CORRUPT**：读取 Extent 强制校核 CRC32C 与 SHA-256；一旦发现位腐，立即报错并将卷健康状态锁存为 `DegradedReadOnly`，通过 `scrub` 定位受影响分支/路径，经 `salvage` 仅抢救已校验健康文件。

## 4. 与既有 G0—G6 路线的关系

- 本文定义的 Rust 引擎、CLI 与纯 Rust `/dev/fuse` 实时挂载为 **RAFS AI-Native 可运行实现与语义/故障验证平台**，不篡改或替代 [001—007](README.md) 中针对远期 Linux 内核原生块设备模块定义的 G0—G6 门禁及 `T01—T27` 状态声明。
- 所有磁盘格式、COW 语义、WAL 崩溃恢复、位腐检测与多 Agent 并发基准均在宿主机真实落盘镜像与真实 `/dev/fuse` 挂载上实测验收，并以可复现测试日志与基准报告留存证据。
