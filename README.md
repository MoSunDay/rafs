# RAFS — AI-Native Copy-on-Write & Snapshot Filesystem

RAFS 是面向 **AI 多 Agent 并发工作负载**设计的纯函数式 Rust 写时复制（COW）与快照文件系统。它在崩溃一致快照底座之上，原生补齐了多 Agent 并发所需的 **O(1) Base-Overlay 零拷贝可写分支与批量派生 (`fork-batch`)**、**文件级 Reflink**、**O(changed) 结构化 Diff**、**LCA 3-Way Merge**、**步骤级语义 Checkpoint & 审计流**、**跨分支 SHA-256 块级去重**、**分支独占 COW 配额（`EDQUOT`）与 TTL 自动回收**、**只读护栏路径（`EROFS`）**、**元数据/标签/哈希快查**、**多线程并行 `fsck`/`scrub`/`salvage` 韧性闭环**、**增量 Delta 跨节点同步**，以及 **零 C 依赖纯 Rust 多线程 Linux `/dev/fuse`（ABI 7.34）实时多分支挂载**。

> **与远期内核路线的诚实边界**：当前已交付并实测验收的是纯 Rust 存储/COW 引擎、统一 `rafs` CLI 与 Linux `/dev/fuse` 实时挂载平台（规范见 [`plans/008-ai-cow-and-multi-agent.md`](plans/008-ai-cow-and-multi-agent.md) 与 [`plans/adr/007-writable-cow-branches-and-ai-primitives.md`](plans/adr/007-writable-cow-branches-and-ai-primitives.md)）。[`plans/README.md`](plans/README.md) 中针对远期 Linux 原生内核块设备模块定义的 `T01—T27` / `G0—G6` 状态声明保持不变。

## 核心能力一览

1. **崩溃一致不可变快照与回滚**：双 Superblock（A/B 交替代次 + CRC32C）+ `data=ordered` 有界 WAL（坏尾 Fence 隔离与 `P+1` 续写）+ `RBIN3` 分段二进制检查点（支持 O(1) 直读元数据摘要、兼容 `RBIN2`/JSON，旧检查点 2 代后自动回收）+ 只读快照时间/序号索引、Pin、Retention、GC 与自动保留安全快照的在线/离线回滚。
2. **O(1) Base-Overlay 可写 COW 分支 & 文件级 Reflink**：从任意快照或分支零数据拷贝派生独立可写 Agent 沙箱，支持 `branch fork-batch` 单命令毫秒级批量派生数十个 Agent 分支；支持单文件/块范围 Reflink 与 Linux `copy_file_range(2)` 零拷贝。
3. **O(changed) Merkle Diff 与 LCA 3-Way Merge**：利用不可变树节点 `tree_hash` 跳过未变更子树直接输出结构化 Diff；基于共同祖先做三方合入（`abort` / `ours` / `theirs`），双向检测祖先目录删除与子节点修改冲突并执行目标分支护栏与配额校验。
4. **AI 步骤级语义 Checkpoint 与不可变审计流**：绑定 `agent_id / task_id / step / tool / reason` 毫秒级打检查点、按步骤回溯并追踪全链路文件变更事件流。
5. **跨分支 SHA-256 块级去重 + 端到端校验 + 16 分片 ExtentCache**：4 KiB Extent 双重校验（CRC32C + SHA-256），热读路径走 16 分片无锁 `ExtentCache` + 快速 CRC32C，`fsck`/`scrub`/`salvage` 绕过缓存全核 `rayon` 并行全量双校验，发现位腐即锁存 `DegradedReadOnly` 并精准抢救健康数据。
6. **多 Agent 资源防爆与只读护栏**：分支独占 COW 配额（`BranchUsageCache` O(1) 快速路径 + 去重命中 0 独占计费，超限返回 `EDQUOT`）、TTL 租约自动回收、glob 只读护栏（如 `/eval/**` 与 `/**/*.pem`，含防父目录重命名/删除绕过及 `open(2)` 即时拒绝，返回 `EROFS`）。
7. **纯 Rust 多线程 Linux FUSE3 统一多分支挂载**：4–32 线程 `/dev/fuse` 并发池 + 崩溃一致 WAL Group Commit + 栈缓冲零分配小回复 + 释放卷锁后的无锁读路径 + 快照 `FOPEN_KEEP_CACHE`，单卷暴露 `/main`、`/branches/<agent>`、`/snapshots/<snap>`（只读）与 `/.rafs/status.json`，完整支持 `O_APPEND`、`O_EXCL`、`renameat2`（`RENAME_NOREPLACE`/`RENAME_EXCHANGE`）、`utimensat` 及 `open -> unlink -> write/read`。

## 模块结构

| Crate | 职责 |
| --- | --- |
| `crates/rafs-core` | 公共不可变 ADT、POSIX `errno` 错误映射、双 Superblock / Extent / WAL 二进制格式与校验 |
| `crates/rafs-storage` | 单容器文件管理、`AHashMap` 内容寻址去重 Extent 池、16 分片 `ExtentCache`、O(1) Delta 追踪、精确引用计数 + Freelist 复用、有界 WAL 与只读/读写恢复 |
| `crates/rafs-engine` | 结构共享持久化 COW 树、Base-Overlay 记账、`RBIN3` 分段二进制检查点、WAL Group Commit、POSIX 语义、Reflink、快照/分支 DAG（含 `fork-batch`）、Diff/Merge、Checkpoint/Audit、配额/TTL/护栏/快查、全核并行 `fsck`/`scrub`/`import-dir`、`RAFSDELTA2` 全核并行增量 `export`/`import` 与并行 `export-dir` |
| `crates/rafs-fuse` | 零 C 依赖纯 Rust 多线程 `/dev/fuse`（Linux ABI 7.34）服务端与多分支统一挂载 |
| `crates/rafs-cli` | 统一 `rafs` 命令行工具（27 个子命令，默认人类可读输出，全量支持 `--json`） |

## 快速开始

```bash
# 1. 初始化卷并并行导入现有项目目录
rafs --volume /tmp/ai.rafs mkfs
rafs --volume /tmp/ai.rafs import-dir --src /path/to/repo

# 2. 创建基线快照并锁定评测目录护栏
rafs --volume /tmp/ai.rafs snapshot create base-v1 --pin
rafs --volume /tmp/ai.rafs guard add --id protect-eval --pattern "/eval/**"

# 3. 单命令 O(1) 零拷贝批量派生 32 个独立可写 Agent 分支（带 1 MiB 独占配额与 1h TTL）
rafs --volume /tmp/ai.rafs branch fork-batch base-v1 --prefix agent- --count 32 --max-bytes 1048576 --ttl-secs 3600

# 4. 实时挂载统一多分支视图（/mnt/rafs/main, /mnt/rafs/branches/*, /mnt/rafs/snapshots/*）
rafs --volume /tmp/ai.rafs mount --mountpoint /mnt/rafs --fast-fuse

# 5. O(changed) Diff、3-Way Merge 与全核并行校验
rafs --volume /tmp/ai.rafs --json diff base-v1 agent-00
rafs --volume /tmp/ai.rafs --json merge agent-00 --into main --strategy abort
rafs --volume /tmp/ai.rafs --json fsck
```

## 实测基准（node03, Linux 6.8.0-149, 36 核, 1,001 文件 / 31.25 MiB × 32 并发 Agent）

运行 `python3 scripts/bench_multi_agent.py` 的 Round-2 真机实测与 Round-1 / `cp -a` 对比：

| 基准场景 | Round-1 基线 | Round-2 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 32 副本磁盘占用（vs `cp -a` 1,000.00 MiB） | 45.22 MiB (22.11x) | **42.28 MiB** (Fork 新增 Extent = 0) | **23.65x 空间节省** |
| 32-Agent Fork（`fork-batch` vs R1 CLI / `cp -a`） | 1,501.64 ms (2,260.18 ms cp) | **18.28 ms** (0.571 ms/分支) | **82.1x vs R1 / 123.6x vs cp** |
| FUSE Quota 并发写 `pwrite`（320×4 KiB，含护栏） | 357.9 ops/s (894.16 ms) | **8,455.6 ops/s** (37.84 ms) | **23.63x** |
| FUSE Quota 并发写 `create+write+close`（320×4 KiB） | 357.9 ops/s (894.16 ms) | **5,264.3 ops/s** (60.79 ms) | **14.71x** |
| FUSE 并发读 `pread`（1,600×32 KiB = 50 MiB） | 90.7 MiB/s (502.89 ms) | **2,093.0 MiB/s** (22.40 ms) | **23.08x** |
| FUSE 快照并发 `open+read+close`（`FOPEN_KEEP_CACHE`） | 90.7 MiB/s (502.89 ms) | **1,185.2 MiB/s** (42.19 ms) | **13.07x** |
| FUSE 32-Agent 混合读/COW 写/护栏/去重压测 | 357.51 ms | **26.82 ms** | **13.33x** |
| `rafs import-dir`（1,001 文件 / 31.25 MiB） | 496.36 ms | **107.60 ms** | **4.61x** |
| `rafs fsck` 全盘并行校验（8,324 Extents） | 510.11 ms | **47.09 ms** (`ok=true`) | **10.83x** |
| `rafs scrub` 全盘并行位腐扫描（8,324 Extents） | 500.00 ms | **37.61 ms** | **13.29x** |
| `rafs diff base-v1 agent-00`（O(changed) 剪枝） | 34.37 ms | **15.01 ms** (visited=18, pruned=167) | **2.29x** |

- 护栏/只读快照 32/32 并发拦截均返回 OS `EROFS`，卸载零 stderr 噪音，跨分支去重命中 **637 次**（节省 **2,548.0 KiB**）。

### Round-3 真机实测（控制面批处理、并行传输、`RBIN3` 摘要快开、前缀剪枝与默认持久化 FUSE WAL Group Commit）

运行 `python3 scripts/bench_round3.py` 的 Round-3 真机实测（对比 Round-2 基线，同步完成 `R3-BUG-01`—`R3-BUG-08` 全部 8 项缺陷修复与回归锁死）：

| Round-3 基准场景 | Round-2 基线 | Round-3 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 引擎 `RBIN3` 摘要快开 vs 全量打开（4k Extents, release） | 2,178 us | **24 us** | **90.8x** |
| 引擎 `R3-BUG-08` O(subtree) 前缀 `query`（2,000 文件 / 40 目录） | 655 us | **26 us** | **25.2x** |
| `rafs snapshot retention`（64->2 删除 62 快照，8k Extents） | 523.22 ms | **32.43 ms** | **16.13x** |
| 默认持久化 FUSE3 32 并发写（`320×4 KiB`，无 `--fast-fuse`） | 344.63 ms (928.5 ops/s) | **37.24 ms** (8,592.0 ops/s) | **9.25x** |
| 默认持久化 FUSE3 64 并发写（`640×4 KiB`，无 `--fast-fuse`） | 928.5 ops/s | **7,755.4 ops/s** (82.52 ms) | **8.35x** |
| `rafs export` 全量 31.25 MiB（`RAFSDELTA2` 零分配并行导出） | 539.24 ms | **75.54 ms** | **7.14x** |
| CLI 冷启动 `rafs stats`（`RBIN3` 头部直读摘要） | 13.44 ms | **2.04 ms** | **6.59x** |
| `rafs rollback`（8,000 独立 Extents，36 核并行预检） | 288.43 ms | **45.55 ms** | **6.33x** |
| `rafs import` 全量 31.25 MiB（`RAFSDELTA2` 并行校验批量写入） | 753.72 ms | **125.25 ms** | **6.02x** |
| CLI 冷启动 `rafs branch list`（`RBIN3` 头部直读摘要） | 13.53 ms | **2.25 ms** | **6.01x** |
| `rafs export-dir`（1,000×32 KiB 全核并行导出至宿主机） | 289.50 ms | **53.28 ms** | **5.43x** |
| `rafs lease reap`（批量清理 128 个过期分支） | 89.77 ms | **27.42 ms** | **3.27x** |
| CLI 冷启动 `rafs diff`（只读打开跳过 `dedup_index` 构建） | 11.91 ms | **10.01 ms** | **1.19x** |

- 同步回归 `python3 scripts/bench_multi_agent.py` 全部 Round-2 指标零退化且进一步提速（`fsck` **41.70 ms / 12.23x**、`scrub` **35.88 ms / 13.93x**、FUSE 50 MiB `pread` **2,113.9 MiB/s / 23.31x**、冷启动 `stats` **2.82 ms / 7.12x**），导入与持久化 FUSE 卸载后 `fsck ok=true`。

### Round-4 真机实测（O(log F) Freelist + O(1) Dedup 批量回收、并行 Coalesced Salvage、FUSE3 `fsync` 修复、1 MiB 窗口与 `RWAL2` 增量 WAL）

运行 `python3 scripts/bench_round4.py` 的 Round-4 真机实测（对比 Round-3 基线，同步完成 `R4-BUG-01`—`R4-BUG-09` 全部 9 项缺陷修复与引擎/Linux `/dev/fuse` 实测回归锁死，含 `R4-BUG-09` 消除 `RBIN3`/JSON 检查点按 `tree_hash` 错误合并独立 `FsNode` 缺陷）：

| Round-4 基准场景 | Round-3 基线 | Round-4 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 持久化 FUSE3 `50× pure fsync(fd)`（8k-Extent 卷，修复 `R4-BUG-08`） | 525.95 ms | **2.80 ms** | **187.84x** |
| `rafs branch delete`（释放 8,000 独立 Extents，O(log F) Freelist） | 488.33 ms | **16.28 ms** | **30.00x** |
| `rafs snapshot delete`（释放 8,000 独立 Extents，批量回收） | 441.83 ms | **17.00 ms** | **25.99x** |
| `rafs lease reap`（释放 8,000 独立 Extents，O(1) `dedup_dups`） | 453.23 ms | **17.48 ms** | **25.93x** |
| 持久化 FUSE3 `50× (4 KiB pwrite + fsync)`（8k-Extent 卷） | 842.65 ms | **37.25 ms** | **22.62x** |
| 持久化 FUSE3 `16 MiB` 顺序写（`RWAL2` 增量 WAL + 1 MiB 窗口 + 批量落盘） | 975.77 ms | **120.11 ms** (133.2 MiB/s) | **8.12x** |
| `rafs salvage`（1,000×32 KiB / 8k Extents 全核并行 + 连续读合并全校验） | 304.50 ms | **52.98 ms** | **5.75x** |
| `--fast-fuse` `16 MiB` 顺序写（1 MiB FUSE + 并行 Prehash + 零克隆 COW） | 483.20 ms | **86.89 ms** (184.2 MiB/s) | **5.56x** |
| `--fast-fuse` `1,024×4 KiB` 流式追加（`4->8 MiB`，64-block 增量 Merkle 消除 O(B^2)） | 2,404.37 ms | **434.01 ms** | **5.54x** |
| `--fast-fuse` `1,024×4 KiB` 流式追加（`0->4 MiB`） | 957.25 ms | **408.42 ms** | **2.34x** |
| 冷缓存 `16 MiB` FUSE3 顺序读（1 MiB 预读 + 连续 `pread` 合并 + `writev`） | 48.26 ms | **44.99 ms** (355.6 MiB/s) | **1.07x** |
| 持久化 FUSE3 32 线程并发流式写（`2,048×4 KiB`，`RWAL2` Group Commit） | — | **508.21 ms** (4,029.9 writes/s) | — |

- 同步回归 `python3 scripts/bench_round3.py` 与 `python3 scripts/bench_multi_agent.py` 零退化且多项指标再创新高（默认持久化 FUSE3 64 并发写 **9,170.8 ops/s / 9.88x**、FUSE Quota `pwrite` **9,994.4 ops/s / 27.93x**、`rafs fsck` **37.05 ms / 13.77x**、`rafs scrub` **36.84 ms / 13.57x**），全部实测卷 `fsck ok=true`。

### Round-5 真机实测（O(1) LtHash512 增量目录哈希、O(M) 批量 Merge、全核并行 RWAL2 重放、分页 Readdir + `FOPEN_CACHE_DIR` 与 O(1) Unlink Detach）

运行 `python3 scripts/bench_round5.py` 的 Round-5 真机实测（对比 Round-4 3,000 文件单目录基线，同步完成 `R5-BUG-01`—`R5-BUG-08` 全部 8 项缺陷修复与引擎/Linux 6.8 `/dev/fuse` 实测回归锁死）：

| Round-5 基准场景 | Round-4 基线 | Round-5 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| `--fast-fuse` 20× `os.listdir`（3,500 文件，热缓存 Best-of-3） | 2,227.96 ms | **20.85 ms** | **106.86x** |
| `--fast-fuse` 20× `os.listdir`（3,500 文件，变更后冷启动） | 2,227.96 ms | **43.35 ms** | **51.39x** |
| `--fast-fuse` 500× `unlink`（3,500 -> 3,000 单目录，O(1) Detach） | 2,786.15 ms | **83.73 ms** | **33.28x** |
| `rafs merge`（3,000 文件单目录合并 500 变更文件，O(M) 就地合并） | 960.62 ms | **35.40 ms** | **27.14x** |
| 1,001 帧未 checkpoint `RWAL2` 重放（`rafs ls` / `rafs fsck`） | 477.40 / 495.83 ms | **33.47 / 35.29 ms** | **14.26x / 14.05x** |
| `--fast-fuse` 500× `create`（3,000 -> 3,500 单目录，LtHash512） | 2,198.42 ms | **167.72 ms** | **13.11x** |
| `--fast-fuse` 500× `write` 4 KiB（`O_TRUNC` + 写，3,500 目录） | 4,742.31 ms | **379.57 ms** | **12.49x** |
| 默认持久化 FUSE3 200× `create`（3,000 文件单目录） | 937.27 ms | **178.99 ms** | **5.24x** |
| `rafs export --from`（3,000 文件卷 1 文件 Merkle 剪枝增量导出） | 34.70 ms | **24.10 ms** | **1.44x** |
| `rafs fsck` / `scrub`（3,000 文件卷） | 33.16 / 26.17 ms | **29.42 / 25.42 ms** | **1.13x / 1.03x** |
| 16,000-Extent（64 MiB）合并并行 `fsck` / `scrub` | — | **70.90 / 68.37 ms** (902.7 / 936.1 MiB/s) | — |
| 只读快照 2,000× 缓存 `stat`（TTL=3600s） | — | **12.17 ms** (6.08 us/op) | — |

- 同步回归 `bench_round4.py`、`bench_round3.py` 与 `bench_multi_agent.py` 全部零退化且大幅提速（FUSE Quota `pwrite` **23,034.7 ops/s / 64.36x**、`create+write+close` **10,425.2 ops/s / 29.13x**、默认持久化 FUSE3 32T/64T **11,178.0 / 10,888.3 ops/s**、持久化 `50× pure fsync` **2.62 ms / 200.74x**），全部实测卷 `fsck ok=true`。

### Round-6 真机实测（`RWAL2` 全 POSIX 增量 WAL Tag 3/4/5、零全卷 Checkpoint、零克隆就地 Dir/Reflink 与 FUSE3 O(1) Rename/Rmdir）

运行 `python3 scripts/bench_round6.py` 的 Round-6 真机实测（对比 Round-5 3,000 文件单目录基线，同步完成 `R6-BUG-01`—`R6-BUG-08` 全部 8 项缺陷修复与引擎/Linux 6.8 `/dev/fuse` 实测回归锁死，彻底移除 `commit_checkpoint_change` / `branch_tree_and_own` / `commit_node_change`）：

| Round-6 基准场景 | Round-5 基线 | Round-6 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 持久化 FUSE3 `50× hardlink`（3k 目录，`RWAL2` Tag 5） | 1,503.17 ms | **43.41 ms** | **34.63x** |
| 持久化 FUSE3 `50× rename`（3k 目录，`RWAL2` Tag 4） | 1,268.04 ms | **45.06 ms** | **28.14x** |
| 持久化 FUSE3 `50× setxattr`（3k 目录本身，`RWAL2` Tag 3） | 657.28 ms | **33.52 ms** | **19.61x** |
| 持久化 FUSE3 `50× chmod`（3k 目录本身，`RWAL2` Tag 3） | 679.46 ms | **36.86 ms** | **18.43x** |
| 持久化 FUSE3 `50× mkdir`（3k 目录，零克隆 + `RWAL2`） | 589.43 ms | **44.23 ms** | **13.33x** |
| `--fast-fuse` `500× rmdir`（3k 目录，O(1) Detach） | 836.66 ms | **83.20 ms** | **10.06x** |
| `--fast-fuse` `500× setxattr`（3k 目录，就地元数据） | 627.83 ms | **67.19 ms** | **9.34x** |
| `--fast-fuse` `500× removexattr`（3k 目录，就地元数据） | 564.64 ms | **63.98 ms** | **8.83x** |
| `--fast-fuse` `500× utime`（3k 目录，就地元数据） | 571.57 ms | **65.39 ms** | **8.74x** |
| `--fast-fuse` `100× hardlink`（3k 目录，零克隆就地） | 284.28 ms | **35.88 ms** | **7.92x** |
| `--fast-fuse` `500× rename`（3k 目录，O(1) Rebind） | 1,233.32 ms | **164.19 ms** | **7.51x** |
| `--fast-fuse` `500× chmod`（3k 目录，就地元数据） | 614.15 ms | **109.67 ms** | **5.60x** |
| `--fast-fuse` `500× mkdir`（3k 目录，零克隆 + TTL=1s） | 839.38 ms | **162.17 ms** | **5.18x** |
| `--fast-fuse` `500× symlink`（3k 目录，零克隆 + TTL=1s） | 732.12 ms | **163.54 ms** | **4.48x** |
| `--fast-fuse` `100× copy_file_range`（3k 目录，零克隆 Reflink） | 222.87 ms | **84.06 ms** | **2.65x** |
| 持久化 FUSE3 `50× rmdir` / `chmod(file)` / `symlink` / `copy_file_range` | 84.03 / 86.57 / 90.76 / 158.80 ms | **33.65 / 35.17 / 43.51 / 100.00 ms** | **2.50x / 2.46x / 2.09x / 1.59x** |

- 未 checkpoint 502 帧持久化混合 `RWAL2` 操作（含 100× 3k 目录 `chmod`/`setxattr` + `rename`/`hardlink`/`mkdir`/`rmdir`/`symlink`/`copy_file_range`）WAL 总量仅 **156.4 KiB**（均帧 **319 B**），冷崩溃快照重放 `rafs fsck` **46.33 ms**（`ok=true`）。
- 同步回归 `bench_round5.py`、`bench_round4.py`、`bench_round3.py` 与 `bench_multi_agent.py` 全部零退化且多项指标再创新高（`--fast-fuse` 20× `os.listdir` **20.37 ms / 109.37x**、500× `unlink` **69.74 ms / 39.95x**、500× `create` **146.20 ms / 15.04x**、默认持久化 FUSE3 64T **9,350.1 ops/s / 10.07x**、FUSE 50 MiB `pread` **2,377.0 MiB/s / 26.21x**），全部实测卷 `fsck ok=true`。

### Round-7 真机实测（FUSE3 Writeback Cache + `KILLPRIV_V2`、`FUSE_READDIRPLUS`、跨引用零拷贝 Reflink、`RWAL2` Tag 6 检查点与非空 WAL 摘要快开）

运行 `python3 scripts/bench_round7.py` 的 Round-7 真机实测（对比 Round-6 基线，同步完成 `R7-BUG-01`—`R7-BUG-08` 全部 8 项引擎与 Linux 6.8 `/dev/fuse` 缺陷修复及回归锁死，涵盖硬链写/截断/Reflink/元数据兄弟同步与 `RWAL2` 对称重放、覆写硬链减 `nlink`、跨分支 `inode_id` 合并重映射与 `chown` Merkle 哈希、`FUSE_ACCESS`/`FUSE_FALLOCATE`/`O_TRUNC` 护栏及 Writeback `O_APPEND` 一致性）：

| Round-7 基准场景 | Round-6 基线 | Round-7 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| `--fast-fuse` `2,000× 64B os.write`（Writeback + `KILLPRIV_V2`） | 718.65 ms | **6.19 ms** | **116.10x** |
| `--fast-fuse` `500× 64B write+flush`（FUSE3 Writeback Cache） | 166.45 ms | **1.62 ms** | **102.75x** |
| `--fast-fuse` `1,024× 4 KiB os.write`（4 MiB 小写合并） | 354.41 ms | **9.35 ms** | **37.90x** |
| `--fast-fuse` 10× 跨引用（snapshot->branch）64 MiB `copy_file_range` | 1,249.05 ms | **60.66 ms** | **20.59x** |
| 持久化 FUSE3 冷 4k 快照 `scandir` 后 `stat`（`FUSE_READDIRPLUS`） | 359.83 ms | **27.02 ms** | **13.32x** |
| 16k-Extent 卷 `20× rafs checkpoint create`（`RWAL2` Tag 6 + 零解码快写） | 434.05 ms | **67.71 ms** | **6.41x** |
| 持久化 FUSE3 冷 4k 快照 `scandir + stat` 总耗时（`FUSE_READDIRPLUS`） | 374.10 ms | **60.26 ms** | **6.21x** |
| 16k-Extent 非空 WAL（60 帧）冷 CLI `rafs stats`（`RBIN3`+WAL 叠加） | 15.15 ms | **2.90 ms** | **5.22x** |
| `--fast-fuse` `open+read+close` 3k 快照（零锁 `fh=0` + `KEEP_CACHE`） | 807.20 ms | **163.72 ms** | **4.93x** |
| 16k-Extent 非空 WAL（60 帧）冷 CLI `rafs checkpoint list` / `branch list` / `snapshot list` | 14.33 / 14.32 / 13.37 ms | **2.93 / 2.97 / 3.01 ms** | **4.89x / 4.82x / 4.44x** |
| `--fast-fuse` 10× 同分支 64 MiB `copy_file_range`（批量 Refcount） | 355.58 ms | **81.11 ms** | **4.38x** |
| 持久化 FUSE3 冷 `30×50` 多目录 `walk + stat`（`FUSE_READDIRPLUS`） | 174.13 ms | **40.12 ms** | **4.34x** |
| `--fast-fuse` `open+read+close` 3k 分支（`KEEP_CACHE`） | 762.67 ms | **263.05 ms** | **2.90x** |
| `--fast-fuse` 20× 64 MiB `truncate -> 0`（O(1) 截断 + 批量释放） | 159.41 ms | **62.53 ms** | **2.55x** |
| `--fast-fuse` `200× create+write4k+close`（3k 目录，Writeback） | 137.96 ms | **109.21 ms** | **1.26x** |

- 跨引用（snapshot -> branch）64 MiB `copy_file_range` 新增物理 extents 严格为 **0**（100% 零拷贝）；引擎进程内 20× `RWAL2 create_step_checkpoint` **10.53 ms**，8k-Extent 非空 WAL `open_volume_summary_readonly` 相对全量开卷 **18.6x**（冷 CLI `20× snapshot create` **59.46 ms**、`20× branch fork` **72.94 ms**）。
- 同步回归 `bench_round6.py`、`bench_round5.py`、`bench_round4.py`、`bench_round3.py` 与 `bench_multi_agent.py` 全部 5 轮基准零退化且多项指标被 Writeback Cache 与新优化大幅拉高（Round-4 `--fast-fuse` `1,024×4 KiB` 流式写 `4->8 MiB` 飙升至 **6.08 ms / 395.46x**、`16 MiB` 顺序写 **23.96 ms / 667.8 MiB/s / 20.17x**；Round-5 `--fast-fuse` 20× `os.listdir` **20.09 ms / 110.90x**；Round-2 FUSE Quota `pwrite` **19,144.9 ops/s / 53.49x**、`pread` **2,146.4 MiB/s / 23.66x**），全部实测卷卸载后 `fsck ok=true`。

### Round-8 真机实测（`BlockMap` 持久化共享、`RWAL2` Tag 7/8/9/10、`MetaPolicy` 零解码治理与 `RBIN3` 免 Extent 惰性树读）

运行 `python3 scripts/bench_round8.py` 的 Round-8 真机实测（对比 Round-7 基线及同卷全量开卷，同步完成 `R8-BUG-01`—`R8-BUG-08` 全部 8 项引擎与 Linux 6.8 `/dev/fuse` 缺陷修复及回归锁死，涵盖跨路径硬链统一 `st_ino`/页缓存、目录改名/覆盖导出 `nlink` 校准、跨引用部分尾块配额、`promote_branch` 容量配额、原生 `FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE`、`FUSE_ACCESS` 非 root 权限、`statvfs` O(1) 实时容量与 `File -> Dir` 合并 `inode_id` 递归重映射）：

| Round-8 基准场景 | 基线（R7 / 全量开卷） | Round-8 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 持久化 FUSE3 `10×` 跨引用 64 MiB `copy_file_range`（`RWAL2` Tag 7 + `BlockMap Arc`） | 303.40 ms | **7.87 ms** | **38.55x** |
| 65k-Extent 卷冷 CLI `rafs diff`（`RBIN3` 免 Extent + 惰性按文件块水合 vs 全量开卷） | 82.24 ms | **3.70 ms** | **22.23x** |
| 65k-Extent 卷冷 CLI `rafs ls`（`RBIN3` 跳过 Extent 与块表 vs 同卷全量开卷） | 82.24 ms | **3.81 ms** | **21.59x** |
| 65k-Extent 卷冷 CLI `rafs query`（零块树读 vs 同卷全量开卷） | 82.24 ms | **3.94 ms** | **20.87x** |
| 16k-Extent 卷冷 CLI `10× guard add`（`RWAL2` Tag 9 + 零解码快写） | 435.34 ms | **27.98 ms** | **15.56x** |
| 16k-Extent 卷冷 CLI `10× quota set`（`RWAL2` Tag 9 + 零解码快写） | 427.96 ms | **27.71 ms** | **15.44x** |
| 16k-Extent 卷冷 CLI `20× snapshot pin/unpin`（`RWAL2` Tag 9 + 零解码快写） | 880.76 ms | **58.43 ms** | **15.07x** |
| 16k-Extent 卷冷 CLI `10× branch reset`（`RWAL2` Tag 9 + 零解码快写） | 431.64 ms | **28.71 ms** | **15.03x** |
| `--fast-fuse` `10×` 跨引用 64 MiB `copy_file_range`（`BlockMap Arc` 共享） | 60.66 ms | **4.15 ms** | **14.62x** |
| 16k-Extent 卷冷 CLI `branch fork-batch 64`（单帧 Tag 9 + 零解码快写） | 42.13 ms | **3.90 ms** | **10.80x** |
| 16k-Extent 卷冷 CLI `10× overlay branch delete`（零解码 WAL 追加） | 263.16 ms | **32.39 ms** | **8.12x** |
| `--fast-fuse` `20×` 64 MiB `truncate -> 0`（`BlockMap` O(1) 释放） | 62.53 ms | **9.70 ms** | **6.45x** |
| 持久化 FUSE3 `10×` 部分截断 `64 -> 32 MiB`（`RWAL2` Tag 8 + 共享前切） | 224.18 ms | **58.58 ms** | **3.83x** |
| 持久化 FUSE3 `10×` 归零截断 `32 MiB -> 0`（`RWAL2` Tag 8） | 66.59 ms | **19.19 ms** | **3.47x** |
| 16k-Extent 4k 文件冷 CLI `diff` / `ls` / `query` | 22.32 / 22.91 / 23.02 ms | **10.51 / 10.69 / 10.27 ms** | **2.12x / 2.14x / 2.24x** |

- 跨引用 64 MiB `copy_file_range` 新增物理 extents 严格为 **0**，持久化 40 次 64/32 MiB 操作 WAL 溢出 **0 次**；原生 `fallocate(PUNCH_HOLE | KEEP_SIZE)` `10× 32 MiB` `--fast-fuse` **58.82 ms**、持久化 + `kill -9` 崩溃重放 **65.80 ms**（`fsck ok=true`）；非空 WAL（63 帧）冷 CLI `stats` / `guard list` 仅 **2.77 / 3.02 ms**。
- 同步回归 `bench_round7.py`、`bench_round6.py`、`bench_round5.py`、`bench_round4.py`、`bench_round3.py` 与 `bench_multi_agent.py` 全部 6 轮历史基准零退化且多项指标再创新高（Round-7 `--fast-fuse` 10× 跨引用 64 MiB `copy_file_range` **3.99 ms / 313.05x vs R6**、10× 同分支 **3.01 ms / 118.13x**、20× 64 MiB `truncate -> 0` **7.62 ms / 20.92x**；Round-4 `branch delete` 释放 8k extents **4.42 ms / 110.48x**、`--fast-fuse 16 MiB` 顺序写 **16.88 ms / 948.1 MiB/s**；Round-3 默认持久化 FUSE3 64T **11,065.2 ops/s / 11.92x**、`rollback` **46.66 ms / 6.18x**；Round-2 32-Agent `fork-batch` **3.67 ms / 409.5x vs R1 / 652.7x vs cp -a**、FUSE Quota `pwrite` **31,418.7 ops/s / 87.79x**），全部实测卷 `fsck ok=true`。

### Round-19 真机实测（11 项深层 FUSE3/引擎缺陷清零含 3 项 P0、Ov→Ov Tag 2 极速导入、Post-Clone FULL Retention、Promote/2nd-Merge 安全快照删除、压实跨切片 Tag 2 导出与 `--no-dedup` 零水合 Diff 7.8x–130.7x 提效与全栈 E2E 补齐）

运行 `python3 scripts/bench_round19.py` 的 Round-19 真机实测（`65k-ext` 256 MiB 唯一块 `weights.bin` + 20 JSON 卷、真实 0-WAL 全压实对比 Round-18 基线，同步完成 `R19-BUG-01`—`R19-BUG-11` 全部 11 项深层缺陷修复与回归锁死，涵盖 FUSE3 `readdir`/`readdirplus` 非目录与游离 inode `ENOTDIR`/`ENOENT` 前置校验、`open` 未知 inode `O_DIRECTORY` 返回 `ENOENT` / 快照目录写打开返回 `EISDIR` / `create` `O_DIRECTORY` 校验、`link` 快照→分支返回 `EXDEV`、**P0** `tree_reader` 硬链接 sibling unlink 提前移除惰性块切片致静默读零根治、**P0** `merge` 替换/删除目录时外部硬链接 `nlink` 递归重算、`vol_import_host_dir` 目录前置校验与符号链接覆写配额回补、快/慢双路径空或含 NUL `tag` key 校验、**P0** `summary_wal::flush_snap_cache_refs` WAL 快照缓存 ABA 指针复用导致引用计数错乱与 live extent 误删根治、`fast_clone_reset` 漏报 `replayed_wal_frames` 修复、`snapshot::inspect_snapshot`/`ref_metrics` 叠加快照克隆基块误计 `exclusive_bytes` 修复、`fast_retention_tree` 补齐快照叠基保护对齐 `active_ancestor_snapshot_seqs` 以及 `fast_full_snap` 大文件克隆覆写 `unique_extents` 修复与 `has_free_slots_delta` 精确追踪）：

| Round-19 基准场景 (65k-ext 256 MiB 唯一块 + 20 JSON，5 次中位数，真 0-WAL 压实) | Round-18 基线 | Round-19 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| `E4` `rafs import` Ov→Ov Tag 2 snapshot（65k ext 零水合归并） | 615.66 ms | **4.71 ms** | **130.7x** |
| `HOP2` 2-hop Ov→Ov 覆写 blk 0 + 删除中间快照 `s_c`/`s_ov` | 539.03 ms | **5.12 ms** | **105.3x** |
| `ND` `--no-dedup` Ov→Ov Tag 2 导入（65k ext） | 539.03 ms | **5.35 ms** | **100.7x** |
| `E3` `rafs import` Ov→Ov Tag 2 `--as-branch`（65k ext 零水合归并） | 539.03 ms | **5.56 ms** | **97.0x** |
| `P2a` post-clone+merge `retention` 删安全快照 | 351.40 ms | **4.29 ms** | **81.9x** |
| `P2b` post-clone+merge `retention` 删 WAL FULL `s_m2` | 356.91 ms | **5.35 ms** | **66.7x** |
| `B7` post-main-clone `retention` 删 WAL FULL `s_mc` | 255.60 ms | **5.63 ms** | **45.4x** |
| `P3b` post-promote 删安全快照 → `inspect main` / `inspect s_base` / `quota main` | 161.10 / 161.10 / 130.99 ms | **4.03 / 4.38 / 3.99 ms** | **40.0x / 36.8x / 32.8x** |
| `P8b` post-main-clone 真 0-WAL 压实后跨切片 Tag 2 导出（`495 B`） | 242.63 ms | **6.56 ms** | **37.0x** |
| `P4b` 2nd-merge 删双安全快照 → `inspect main` / `quota main` | 145.87 / 130.99 ms | **4.43 / 4.09 ms** | **32.9x / 32.0x** |
| `A7` / `A7b` `--no-dedup` 256M 零水合 `diff` / `checkpoint changed-since` | 95.40 ms | **3.19 / 3.23 ms** | **29.9x / 29.5x** |
| `C1` 真 0-WAL 压实后 256M `pwrite` 跨切片 Tag 2 导出（**`4.6 KiB` vs `2.88 MB`，体积缩小 625x**） | 197.69 ms | **6.64 ms** | **29.8x** |
| `C3` 真 0-WAL 压实后 `--no-dedup` 256M 跨切片 `diff` | 95.40 ms | **5.20 ms** | **18.3x** |
| `C2` 真 0-WAL 压实后 256M `pwrite` 跨切片 `diff` | 43.16 ms | **5.52 ms** | **7.8x** |

- **全栈 5 套新增 Round-19 测试与 18/18 全历史基准零退化**：新增 `r19_fuse_bugfixes.rs`、`r19_bugfix_regressions.rs`、`r19_fast_paths.rs`、`cli_e2e_r19.rs` 与真实 `/dev/fuse` `live_fuse_r19_e2e.rs`（`ZERO_LINGERING_FUSE_MOUNTS`），全工作区 **72 suites / 263 tests 100% PASS（0 warning）**；18 项 Round-19 实测中位数提升 **36.9x**（最高 **130.7x**），全部 **18/18** `scripts/bench_*.py`（均 AST `0 class`）真机实测 100% PASS（Round-18 26/26 中位数 **32.9x / 最低 11.0x**，Round-16 20/20 中位数 **21.2x / 最低 17.4x**），全部实测卷与真 0-WAL 压实 ground-truth 字节级对拍 + `rafs fsck ok=true`。

### Round-18 真机实测（7 项深层 FUSE3/引擎缺陷清零、256 MiB 大文件 Clone 零水合追踪、Merge+Del Retention、Covering-Snap Inspect、Delta3 Tag 2 全场景与零水合 Diff 12.2x–144.7x 提效与全栈 E2E 补齐）

运行 `python3 scripts/bench_round18.py --iters 5` 的 Round-18 真机实测（`node03`，`65k-ext` 256 MiB 唯一块 `weights.bin` + 50 JSON 卷对比 Round-17 实机基线；同步完成 **`R18-BUG-01`—`R18-BUG-07`** 共 7 项深层缺陷清零与回归锁死：FUSE3 `handle_open`/`handle_create` 在快照与 `O_TRUNC` 前拦截符号链接返 `ELOOP`、`handle_copy_file_range` 在 `len==0` 前校验目录/符号链接/缺失节点、`handle_setattr` 拦截非法纳秒 `EINVAL` / 符号链接 `FATTR_SIZE` `EINVAL` 及护栏/降级只读下仅改 `atime` `EROFS`；引擎层 **P0 `R18-BUG-04`** 修复 `<= 64 KiB` 多块 checkpoint 文件局部写漏填未修改块 SHA 导致 Merkle/`fsck` 静默损坏、**P0 `R18-BUG-05`** 修复 `tree_reader` `WriteFileBlocks` 重放后硬链兄弟延迟切片丢更新、`R18-BUG-06` 修复 `--no-dedup` 同内容覆写 `diff` 误报，以及 `R18-BUG-07` 统一 7 处引擎文件操作对符号链接返回 `InvalidArgument` 而非 `IsADirectory`）：

| Round-18 基准场景（`65k-ext` 256 MiB 唯一块 + 50 JSON，`iters=5` 中位数） | Round-17 基线 | Round-18 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 65k-ext post-merge+snap+del-ag1 `rafs snapshot retention`（keep 10 / del safety / del BOTH） | 323.11 / 301.94 / 301.94 ms | **2.23 / 2.70 / 3.05 ms** | **144.7x / 112.0x / 99.0x** |
| 65k-ext post-256M-pw+clone / post-clean-clone `rafs export`（`RAFSDELTA3` Tag 2 跨路径同源切片） | 348.10 / 229.47 ms | **4.33 / 3.58 ms** | **80.5x / 64.1x** |
| 65k-ext post-256M-pw+clone / post-clean-clone `rafs snapshot retention --keep-last 10` | 282.83 / 271.79 ms | **3.57 / 3.45 ms** | **79.2x / 78.8x** |
| 65k-ext 分叉 Ov→Ov `export ag2 from ag1` / 导入 Ov→Ov `export b_imp from s_imp`（Tag 2） | 206.32 / 214.00 ms | **3.18 / 4.63 ms** | **64.8x / 46.2x** |
| 65k-ext post-clean-clone+merge `branch inspect main` / `retention` / `stats` | 169.00 / 139.96 / 140.08 ms | **3.68 / 3.65 / 3.67 ms** | **45.9x / 38.4x / 38.2x** |
| 65k-ext post-clone+reset `stats` / `retention --keep-last 10` | 115.78 / 114.82 ms | **3.58 / 3.58 ms** | **32.4x / 32.1x** |
| 65k-ext post-256M-pw+clone `branch inspect ag1` / `stats` | 109.41 / 85.30 ms | **3.57 / 3.64 ms** | **30.6x / 23.4x** |
| 65k-ext post-clean-clone `quota show ag1` / `branch inspect ag1` / `stats` | 97.45 / 91.26 / 85.97 ms | **3.53 / 3.39 / 3.41 ms** | **27.6x / 26.9x / 25.2x** |
| 65k-ext post-main-pw `snapshot inspect s_base`（覆盖 `excl=0` / 未覆盖 `excl=4096`） | 84.33 / 84.33 ms | **3.21 / 3.37 ms** | **26.3x / 25.0x** |
| 65k-ext 零水合 `rafs diff ag1 ag2`（2×256 MiB Ov vs Ov）/ `checkpoint changed-since` / `diff s_base ag1` | 78.00 / 39.50 / 38.49 ms | **3.07 / 3.02 / 3.17 ms** | **25.4x / 13.1x / 12.2x** |
| 65k-ext `--no-dedup` `export ag1` / `export s_nd1`（Tag 2 单遍扫描） | 192.64 / 163.52 ms | **9.54 / 8.53 ms** | **20.2x / 19.2x** |

- **全量 26 项场景达成 12.2x–144.7x 提效（中位数 32.2x）**，每项均校验精确语义、256 MiB 读回 SHA-256 与 `rafs fsck ok=true`；全部 **17/17** 套基准脚本（`bench_round18.py`—`bench_round3.py` 及 `bench_multi_agent.py`，全部 AST `0 class`）串行复测 **17/17 PASS** 零退化。
- **全栈 E2E 补齐**：新增 `crates/rafs-fuse/tests/r18_fuse_bugfixes.rs`、`crates/rafs-engine/tests/r18_bugfix_regressions.rs`、`crates/rafs-engine/tests/r18_fast_paths.rs`、`crates/rafs-cli/tests/cli_e2e_r18.rs` 与真机 `/dev/fuse` `crates/rafs-fuse/tests/live_fuse_r18_e2e.rs`；全工作区 `cargo build --release --workspace` 0 警告、`cargo test --workspace -- --test-threads=1` 100% PASS，卸载后零 FUSE 挂载残留、零 `/tmp/rafs_*` 残留。

### Round-17 真机实测（7 项 FUSE3/引擎缺陷清零、256 MiB 连续写与 `RAFSDELTA3` Tag 2 块级补丁、安全快照/FULL 分支/`main` 覆写后删快照 19.9x–99.8x 提效与全栈 E2E 补齐）

运行 `python3 scripts/bench_round17.py --iters 5` 的 Round-17 真机实测（`65k-ext` 256 MiB 唯一块 `/weights.bin` + 200 JSON 卷对比 Round-16 基线，同步完成 `R17-BUG-01`—`R17-BUG-07` 全部 7 项深层缺陷修复与回归锁死：FUSE3 `O_DIRECTORY -> ENOTDIR` 与游离文件 `readlink -> EINVAL`、9 处目录项入口名严格校验、symlink `fallocate -> ENODEV`/`open(W) -> ELOOP`、`--no-dedup` 与 lazy write 的 `i64::MAX` 溢出校验、`import-dir` 覆写独享配额快慢一致扣减、以及 `clone_range`/`truncate` `i64::MAX` 溢出 -> `FileTooLarge`）：

| Round-17 基准场景 (65k-ext 256 MiB 唯一块卷, iters=5) | Round-16 基线 | Round-17 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 65k-ext 脏 WAL `rafs snapshot retention` 删除未钉住 `safety-promote-main` | 271.65 ms | **2.72 ms** | **99.8x** |
| 65k-ext 脏 WAL `rafs snapshot retention` 删除未钉住 `safety-merge-main` | 244.80 ms | **2.67 ms** | **91.8x** |
| 65k-ext `main` 覆写 pre-ckpt 文件建快照后脏 `rafs snapshot retention` | 238.19 ms | **2.72 ms** | **87.6x** |
| 65k-ext 删除 post-merge FULL `ag2` 后脏 `rafs snapshot retention` | 238.01 ms | **2.78 ms** | **85.7x** |
| 65k-ext 256 MiB 局部写后 `rafs import --as-branch`（`RAFSDELTA3` Tag 2 块级补丁） | 397.17 ms | **5.55 ms** | **71.6x** |
| 65k-ext 256 MiB 局部写后 `rafs export --from s_base`（`RAFSDELTA3` Tag 2，归档 4.6 KiB） | 256.70 ms | **3.73 ms** | **68.8x** |
| 65k-ext 256 MiB 局部写合并后 `rafs branch inspect main`（`LazyBlockRef::Overlay` 零水合） | 163.95 ms | **3.62 ms** | **45.3x** |
| 65k-ext 删除 FULL `ag2` 后 `rafs branch inspect main` / `snapshot inspect s_base` | 79.63 / 82.41 ms | **2.26 / 2.36 ms** | **35.2x / 35.0x** |
| 65k-ext 删除 `safety-merge` / `main` 覆写删快照 / 删除 FULL `ag2` 后 `rafs stats` | 72.43 / 72.11 / 72.63 ms | **2.26 / 2.30 / 2.34 ms** | **32.1x / 31.4x / 31.1x** |
| 65k-ext 256 MiB 局部写 `main` 后 `rafs quota show main` / `branch inspect main` | 105.98 / 110.12 ms | **3.34 / 3.53 ms** | **31.8x / 31.2x** |
| 65k-ext 256 MiB 局部写 `ag1` 后 `rafs branch inspect ag1` / `quota show ag1` | 107.58 / 96.30 ms | **3.59 / 3.55 ms** | **30.0x / 27.1x** |
| 65k-ext 256 MiB 第 2 次连续局部写 `ag1` / `main`（WAL-on-WAL `Overlay` + `RCH1`） | 128.19 / 117.11 ms | **5.50 / 5.34 ms** | **23.3x / 21.9x** |
| 65k-ext 删除 `safety-merge` 后 `rafs branch inspect main`（含 pre-ckpt 删除安全守卫） | 78.59 ms | **3.66 ms** | **21.5x** |
| 65k-ext `main` 覆写删快照后 `snapshot inspect s_base` / `branch inspect main` | 75.98 / 78.09 ms | **3.59 / 3.93 ms** | **21.2x / 19.9x** |

- **全量 21 项场景均达成 19.9x–99.8x 提效（中位数 31.8x）**，每项均通过 compacted ground-truth `stats`/`branch inspect`/`quota show`/`snapshot inspect` 逐字段一致性、256 MiB 整文件读回 SHA-256 校验与 `rafs fsck ok=true`；全量 16 套基准脚本（`bench_round17.py`—`bench_round3.py` 及 `bench_multi_agent.py`，全部 AST `0 class`）顺序复测 **16/16 PASS** 零退化。
- **全栈 E2E 补齐**：新增 `crates/rafs-fuse/tests/r17_fuse_bugfixes.rs`、`crates/rafs-engine/tests/r17_bugfix_regressions.rs`、`crates/rafs-engine/tests/r17_fast_paths.rs`、`crates/rafs-cli/tests/cli_e2e_r17.rs` 与真机 `/dev/fuse` `crates/rafs-fuse/tests/live_fuse_r17_e2e.rs`；卸载后零 FUSE 挂载残留、零 `/tmp/rafs_*` 残留。

### Round-16 真机实测（8 项深层缺陷含 P0 检查点覆写修复、Post-Ckpt 全量快照/成对删快照/覆写 `import-dir`/FULL 源配额合并与 256 MiB `RCH1` 局部写 20x–92x 提效与全栈 E2E 补齐）

运行 `python3 scripts/bench_round16.py --iters 5` 的 Round-16 真机实测（`node03`，`65k-ext` 256 MiB 唯一块 `weights.bin` + 200 JSON 卷对比 Round-15 实机基线；同步完成 **`R16-BUG-01`—`R16-BUG-08`** 共 8 项深层缺陷清零与回归锁死：FUSE3 `handle_setattr` 对 `O_RDONLY` fd `FATTR_FH|FATTR_SIZE` 返回 `EINVAL` 且 `handle_copy_file_range` 目标可写性与 `i64::MAX` 溢出 `EFBIG` 校验前置于 `len==0`/游离 EOF、`symlink` 空目标返回 `ENOENT`、`opendir` 非目录/虚拟文件/游离文件返回 `ENOTDIR`；引擎层全量分支 `CloneFile` 同步更新 `full_branch_post`、`ResetBranch` 回落存活基快照继承 `Some(root_base)`、`try_open_volume_summary_tree_dirty` 释放槽位校验、`apply_reset_branch_to_wal_maps` 清理过期 `full_branch_post`，以及 P0 级 **`R16-BUG-08`** 修复 `write_checkpoint_blob` 严禁复用已序列化进自身 `free_slots` 的空闲槽位，彻底消除重开首写覆写活 RBIN3 检查点风险；同时通用化 `pre_ckpt_full_snaps` 与 `has_surviving_snap_covering_root`，使 `mkfs -> import-dir -> snapshot create s_base -> fork` 无需强制检查点压缩即可全链路命中快路径）：

| Round-16 基准场景（`65k-ext` 256 MiB 唯一块 + 200 JSON，`iters=5` 中位数） | Round-15 基线 | Round-16 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 65k-ext post-snap-on-main 脏 WAL `rafs snapshot retention`（成对删全量快照） | 256.78 ms | **2.78 ms** | **92.3x** |
| 65k-ext post-delete-`s_main_new` 脏 WAL `rafs snapshot retention` | 234.69 ms | **2.91 ms** | **80.6x** |
| 65k-ext post-delete-`s_main_new` 脏 WAL `rafs lease reap`（`ag_exp`） | 239.48 ms | **3.29 ms** | **72.7x** |
| 65k-ext `rafs import-dir` 覆写已有 `/meta/cfg_0001.json`（`ag1` / `main`） | 219.10 / 211.48 ms | **5.05 / 4.97 ms** | **43.4x / 42.6x** |
| 65k-ext post-delete-`s_main_new` / post-snap `rafs snapshot inspect s_base` | 80.80 / 81.44 ms | **2.43 / 2.67 ms** | **33.2x / 30.5x** |
| 65k-ext post-delete-`s_main_new` `rafs stats` | 68.04 ms | **2.35 ms** | **28.9x** |
| 65k-ext post-main-rollback `rafs snapshot inspect safety-rollback-main` | 74.39 ms | **2.84 ms** | **26.2x** |
| 65k-ext `rafs write` 4 KiB 局部写 256 MiB `/weights.bin`（`RCH1` 尾标，`ag1` / `main`） | 130.40 / 127.80 ms | **5.38 / 5.41–5.83 ms** | **24.2x / 21.9x–23.6x** |
| 65k-ext `rafs merge main --into ag2` WITH `--max-bytes`（FULL->overlay / FULL->FULL） | 105.47 / 107.86 ms | **4.47 / 4.79 ms** | **23.6x / 22.5x** |
| 65k-ext post-delete-`s_main_new` `branch inspect ag1` / `branch inspect main` | 81.18 / 76.99 ms | **3.69 / 3.69 ms** | **22.0x / 20.9x** |
| 65k-ext post-fork-from-`s_main_new` `branch inspect br_from_m` / `quota show br_from_m` | 80.04 / 74.16 ms | **3.66 / 3.67 ms** | **21.9x / 20.2x** |
| 65k-ext post-snap-on-main `rafs snapshot inspect s_main_new` | 82.13 ms | **3.79 ms** | **21.7x** |
| 65k-ext post-merge / post-promote `rafs snapshot inspect safety-*` | 74.37 / 73.18 ms | **3.61 / 3.71 ms** | **20.6x / 19.7x** |

- 同步补齐 `crates/rafs-fuse/tests/r16_fuse_bugfixes.rs`、`crates/rafs-engine/tests/r16_bugfix_regressions.rs`、`crates/rafs-engine/tests/r16_fast_paths.rs`、`crates/rafs-cli/tests/cli_e2e_r16.rs` 与真机 `/dev/fuse` `crates/rafs-fuse/tests/live_fuse_r16_e2e.rs`；串行回归全部 14 个历史基准（`bench_round15.py`—`bench_round3.py` 与 `bench_multi_agent.py`）**15/15 PASS** 零退化、零残留挂载、全卷 `fsck ok=true`。

### Round-15 真机实测（7 项深层缺陷清零、Rollback/多轮 Merge/Import-Delta3/全量与 Overlay 配额链路 13x–72x 提效与全栈 E2E 补齐）

运行 `python3 scripts/bench_round15.py --iters 5` 的 Round-15 真机实测（`node03`，`65k-ext` 256 MiB 唯一块 `weights.bin` + 200 JSON 卷对比 Round-14 实机基线；同步完成 **`R15-BUG-01`—`R15-BUG-07`** 共 7 项深层缺陷清零与回归锁死：FUSE3 `fallocate`/`write`/`setattr` `O_RDONLY` `EBADF` 与 `i64::MAX` 溢出 `EFBIG` 校验、`getxattr` 空 key `EINVAL`、`read` 负偏移/`O_WRONLY`（非 writeback）`EBADF`、分离 fd `ftruncate` 自动推进 `mtime` 与 `write_detached_fh_checked` 溢出返回 `EFBIG`；引擎层慢速 `import_host_dir` 补齐祖先护栏与中间父目录 inode 配额计数、快速 `import` `RAFSDELTA3` 多引用复用块按引用次数累计 `reused_extents`、`maybe_evict_wal_dedup_on_dec` 修复 WAL 活块 `2->1` 降引用后误逐去重索引以及部分块 RMW 读回 `wal_upserted`/磁盘有序表）：

| Round-15 基准场景（`65k-ext` 256 MiB 唯一块 + 200 JSON，`iters=5` 中位数） | Round-14 基线 | Round-15 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 65k-ext post-rollback 脏 WAL `rafs snapshot retention`（`fast_rollback_chain.rs`） | 231.02 ms | **3.22 ms** | **71.7x** |
| 65k-ext post-main-rollback 脏 WAL `rafs lease reap`（`ag_q`） | 210.71 ms | **3.66 ms** | **57.6x** |
| 65k-ext post-rollback `rafs snapshot inspect s_base` | 84.15 ms | **1.79 ms** | **46.9x** |
| 65k-ext post-main-rollback `rafs stats` | 72.83 ms | **1.81 ms** | **40.2x** |
| 65k-ext `main` 全量分支 `--max-bytes` 配额 `rafs import-dir`（`fast_quota_full.rs`） | 195.70 ms | **5.73 ms** | **34.2x** |
| 65k-ext post-rollback `rafs stats` | 55.82 ms | **1.92 ms** | **29.1x** |
| 65k-ext post-merge-into-ag2 `rafs branch inspect ag2`（overlay 转 full） | 85.67 ms | **3.80 ms** | **22.5x** |
| 65k-ext post-2nd-merge `rafs branch inspect main`（精确 `FullPostMap`） | 85.13 ms | **3.81 ms** | **22.4x** |
| 65k-ext post-main-rollback `rafs branch inspect main` | 76.58 ms | **3.43 ms** | **22.3x** |
| 65k-ext `rafs merge ag1 -> main` WITH `main --max-bytes`（单遍快路径） | 107.07 ms | **4.81 ms** | **22.3x** |
| 65k-ext `rafs branch promote ag1 --into ag2` WITH `--max-bytes` | 92.02 ms | **4.43 ms** | **20.8x** |
| 65k-ext `rafs merge ag1 --into ag2` WITH `--max-bytes` | 86.57 ms | **4.18 ms** | **20.7x** |
| 65k-ext post-2nd-merge `rafs quota show main` / post-rollback `branch inspect ag1` | 77.28 / 70.60 ms | **3.87 / 3.52 ms** | **20.0x / 20.0x** |
| 65k-ext post-import-delta3 分支 `br_d3` `quota show` / `branch inspect` | 74.49 / 75.68 ms | **3.73 / 3.84 ms** | **19.9x / 19.7x** |
| 65k-ext `merge + write-main` / `write-main + merge` `branch inspect` & `quota` | 73.45 / 73.02 / 70.98 ms | **3.70 / 3.82 / 3.61 ms** | **19.9x / 19.1x / 19.7x** |
| 65k-ext `rafs branch promote ag1 -> main` WITH `main --max-bytes` | 92.40 ms | **4.79 ms** | **19.3x** |
| 65k-ext post-rollback `rafs quota show ag1` | 66.66 ms | **3.77 ms** | **17.7x** |
| 65k-ext `main` `--max-bytes` `write` / post-rollback `write` / `br_d3` 配额 `write` | 85.74 / 77.02 / 77.19 ms | **5.87 / 5.61 / 5.74 ms** | **14.6x / 13.7x / 13.4x** |

- 同步补齐 `crates/rafs-fuse/tests/r15_fuse_bugfixes.rs`、`crates/rafs-engine/tests/r15_bugfix_regressions.rs`、`crates/rafs-engine/tests/r15_fast_paths.rs`、`crates/rafs-cli/tests/cli_e2e_r15.rs` 与真机 `/dev/fuse` `crates/rafs-fuse/tests/live_fuse_r15_e2e.rs`；串行回归全部 13 个历史基准（`bench_round14.py`—`bench_round3.py` 与 `bench_multi_agent.py`）**14/14 PASS** 且零残留挂载、全卷 `fsck ok=true`。

### Round-14 真机实测（8 项深层缺陷清零、Merge/Promote/Full-Branch/Clone/Reset/`--no-dedup` 全链路 16x–92x 提效与全栈 E2E 补齐）

运行 `python3 scripts/bench_round14.py --iters 5` 的 Round-14 真机实测（`node03`，`65k-ext` 256 MiB 唯一块 `weights.bin` + 200 JSON 卷对比 Round-13 实机基线；同步完成 **`R14-BUG-01`—`R14-BUG-08`** 共 8 项深层缺陷清零与回归锁死：FUSE3 `copy_file_range` 负偏移 `EINVAL`/`off+len > i64::MAX` `EFBIG`/`O_APPEND`·`O_RDONLY`·`O_WRONLY` 写/读权限 `EBADF` 前置于 `len==0`，`setxattr`/`removexattr` 空 key `EINVAL` 与 `rmdir` `open_gate.write()` 互斥；引擎层 `DedupProbe` 封堵 WAL `TruncateFile`/`PunchHole`/`ResetBranch` 后过期 RBIN3 去重索引复用导致的静默 `missing_extents` 丢块、`--no-dedup` `try_fast_write_file` 追踪 `ImportDirBatch`/`ImportDelta3` 防 `ExtentId`/磁盘偏移覆盖、`fast_retention_dirty` 穷举 `WalMutation` 追踪安全快照与 `RollbackBranch` 祖先保护、`fast_export` 补齐 8 类引用共享变体检测、`fast_wal_cli` 修复 `tail.empty_overlay_snaps` 与 `RollbackBranch` 重放、`fast_export`/`fast_quota_inspect` 修正未变更重复块去重计数与过期去重索引配额一致校验）：

| Round-14 基准场景（`65k-ext` 256 MiB 唯一块 + 200 JSON，`iters=5` 中位数） | Round-13 基线 | Round-14 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 65k-ext post-merge 脏 WAL `rafs snapshot retention`（安全快照零递减不变量） | 254.08 ms | **2.76 ms** | **91.9x** |
| 65k-ext post-promote 脏 WAL `rafs lease reap`（`ag_q`） | 244.74 ms | **3.48 ms** | **70.4x** |
| 65k-ext post-dirty-reset `rafs branch inspect ag1`（精确 `ResetBranch` 追踪） | 81.10 ms | **2.20 ms** | **36.9x** |
| 65k-ext post-dirty-reset `rafs quota show ag1` | 84.16 ms | **2.29 ms** | **36.8x** |
| 65k-ext post-dirty-reset `rafs snapshot inspect s_base` | 76.03 ms | **2.11 ms** | **36.0x** |
| 65k-ext post-promote `rafs snapshot inspect s_base` | 84.17 ms | **2.39 ms** | **35.3x** |
| 65k-ext post-merge `rafs snapshot inspect s_base` | 84.15 ms | **2.44 ms** | **34.5x** |
| 65k-ext post-merge `rafs stats` | 76.92 ms | **2.50 ms** | **30.8x** |
| 65k-ext post-promote `rafs stats` | 69.86 ms | **2.91 ms** | **24.0x** |
| 65k-ext post-merge 全量分支 `rafs branch inspect main`（`fast_full_inspect`） | 88.82 ms | **3.83 ms** | **23.2x** |
| 65k-ext post-clone `rafs quota show ag1`（`fast_clone_reset` 精确追踪） | 87.27 ms | **3.77 ms** | **23.1x** |
| 65k-ext post-promote 全量分支 `rafs branch inspect main` | 85.04 ms | **3.69 ms** | **23.1x** |
| 65k-ext post-merge 全量分支 `rafs quota show main` | 88.14 ms | **3.89 ms** | **22.7x** |
| 65k-ext post-clone `rafs snapshot inspect s_base` | 83.21 ms | **3.75 ms** | **22.2x** |
| 65k-ext post-clone `rafs branch inspect ag1` | 84.28 ms | **3.86 ms** | **21.8x** |
| 65k-ext post-merge `rafs branch inspect ag1` | 85.24 ms | **3.97 ms** | **21.5x** |
| 65k-ext `--no-dedup` `rafs import`（`RAFSDELTA3` 快照，零全表解码） | 130.00 ms | **6.17 ms** | **21.1x** |
| 65k-ext post-promote 全量分支 `rafs quota show main` | 77.43 ms | **3.71 ms** | **20.9x** |
| 65k-ext post-promote `rafs quota show ag1` | 73.91 ms | **3.57 ms** | **20.7x** |
| 65k-ext post-write 全量分支 `rafs quota show main` | 80.23 ms | **3.90 ms** | **20.6x** |
| 65k-ext post-clone `rafs write` 覆盖写（`/meta/cfg_0002.json`） | 103.29 ms | **5.19 ms** | **19.9x** |
| 65k-ext `--no-dedup` `rafs import --as-branch`（`RAFSDELTA3`） | 130.00 ms | **6.60 ms** | **19.7x** |
| 65k-ext post-clone `rafs stats` | 75.60 ms | **3.86 ms** | **19.6x** |
| 65k-ext post-write 全量分支 `rafs branch inspect main` | 79.00 ms | **4.21 ms** | **18.8x** |
| 65k-ext post-promote `rafs branch inspect ag1` | 70.12 ms | **3.78 ms** | **18.5x** |
| 65k-ext `--no-dedup` 增量 `rafs export`（`RAFSDELTA3`，单遍 L2 融合扫描） | 132.53 ms | **10.33 ms** | **12.8x** |

- 全栈 E2E 与单元测试补齐：`crates/rafs-engine/tests/r14_bugfix_regressions.rs`（7/7）与 `crates/rafs-engine/tests/r14_fast_paths.rs`（4/4）严锁全部 8 项缺陷回归与快/慢路径语义字节级一致；`crates/rafs-cli/tests/cli_e2e_r14.rs`（4/4）实测 `merge`/`promote` 后脏 `retention`·`reap`·`main inspect`/`quota`、`clone`+`reset` 全链路、`--no-dedup` `export`/`import` 跨卷往返与 `rollback` 保护回归；`crates/rafs-fuse/tests/live_fuse_r14_e2e.rs`（3/3）在真实 Linux `/dev/fuse` 验证 `copy_file_range` 边界错误码（`EINVAL`/`EFBIG`/`EBADF`）与大区间克隆、`setxattr`/`removexattr` 空 key `EINVAL`、`rmdir` 与游离已打开文件句柄并发及 FUSE+CLI 混合读写 `fsck ok=true`。
- 全量回归：`cargo test --workspace -- --test-threads=1` 全工作区 100% PASS（0 警告、0 残留挂载）；全部 **12/12** 历史基准（`bench_round13.py` 至 `bench_round3.py` 及 `bench_multi_agent.py`）串行 100% PASS 零退化；`bench_round14.py` 全部 26 项基准及卷 `fsck ok=true`。

### Round-13 真机实测（9 组 15 处深层缺陷清零、脏 WAL 摘要/回收/嵌套 Overlay 16x–87x 提效与 SIGKILL/位腐韧性 E2E）

运行 `python3 scripts/bench_round13.py --iters 5` 的 Round-13 真机实测（`node03`，`65k-ext` 256 MiB 唯一块 `weights.bin` + 200 JSON 卷对比 Round-12 实机基线；同步完成 **`R13-BUG-01`—`R13-BUG-09`** 共 9 组 15 处深层缺陷清零与回归锁死，涵盖 FUSE3 6 处游离已打开 fd 绕过 `degraded_ro` 只读降级门禁、可写分支 `opendir` 误设 `FOPEN_CACHE_DIR|FOPEN_KEEP_CACHE`、`create` 目录+护栏返回 `EISDIR`、游离 fd `mtime_ms` 推进与 `fallocate` 负参数 `EINVAL`；引擎层 `fast_import_dir` 祖先段护栏/符号链父目录与 inode 配额/0 字节 inode 复用、`fast_wal_cli` `RollbackBranch`/`CloneFile` 过期 `live_extents`、`summary_wal` 负 `refcount_deltas`、**`tree_reader` 硬链 `SetNodeMeta`/`ApplyNode`/`Hardlink` 兄弟路径静默丢块损坏**、`tree_reader` 全 8 变体与 `own_extents_delta` 状态同步，以及 Live `SIGKILL` E2E 实战揪出的**重大静默 WAL 数据丢失缺陷 `R13-BUG-09`**：同 WAL epoch 槽位合法复用误触发 `bad_tail_detected` 截断后续已提交帧）：

| Round-13 基准场景（`65k-ext` 256 MiB 唯一块 + 200 JSON，`iters=5` 中位数） | Round-12 基线 | Round-13 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 65k-ext 脏 Overlay `rafs snapshot retention`（删除脏快照，零解码 + 精确 `GcReclaimStats`） | 259.34 ms | **2.98 ms** | **86.93x** |
| 65k-ext 嵌套脏子分支 `rafs lease reap`（`ag_child` 继承精确 `own_extents`） | 306.74 ms | **4.76 ms** | **64.41x** |
| 65k-ext `--max-bytes` 独占配额分支 `rafs import-dir`（5 小文件，原子配额校验） | 235.00 ms | **5.54 ms** | **42.46x** |
| 65k-ext 脏 WAL `rafs stats`（RBIN3 排序 Extent 定点二分 + `FreeSlotIndex` 增量追踪） | 69.05 ms | **2.08 ms** | **33.15x** |
| 65k-ext 脏 WAL `rafs snapshot list`（Tag 1–12 零解码元数据投影） | 80.37 ms | **2.45 ms** | **32.75x** |
| 65k-ext 脏 WAL `rafs checkpoint list`（零解码元数据投影） | 66.20 ms | **2.03 ms** | **32.67x** |
| 65k-ext 脏 WAL `rafs branch list`（零解码元数据投影） | 70.00 ms | **2.29 ms** | **30.56x** |
| 65k-ext 脏 WAL `rafs snapshot at --seq 1`（零解码元数据投影） | 68.46 ms | **2.28 ms** | **29.99x** |
| 65k-ext 脏 WAL `rafs guard list`（零解码元数据投影） | 70.00 ms | **2.40 ms** | **29.18x** |
| 65k-ext 脏 WAL `rafs log`（零解码元数据投影） | 70.95 ms | **2.47 ms** | **28.68x** |
| 65k-ext 脏 Overlay `rafs snapshot inspect`（`s_ag1_dirty`） | 91.41 ms | **3.78 ms** | **24.21x** |
| 65k-ext 嵌套脏子分支 `rafs snapshot inspect`（`s_c`） | 79.52 ms | **3.74 ms** | **21.24x** |
| 65k-ext 嵌套脏子分支 `rafs quota show`（`ag_child`） | 76.76 ms | **3.75 ms** | **20.49x** |
| 65k-ext 去重命中写后 `rafs quota show`（`ag_a`，鸽巢定理 #2） | 76.69 ms | **3.76 ms** | **20.42x** |
| 65k-ext 去重命中写后 `rafs branch inspect`（`ag_a`，鸽巢定理 #2） | 81.13 ms | **4.11 ms** | **19.76x** |
| 65k-ext 嵌套脏子分支 `rafs branch inspect`（`ag_child`） | 71.47 ms | **3.73 ms** | **19.15x** |
| 65k-ext 嵌套脏子分支 `--max-bytes` `rafs write`（miss + `data=ordered` 双刷盘） | 80.00 ms | **4.96 ms** | **16.13x** |

- 全栈 E2E 补齐：`crates/rafs-cli/tests/cli_e2e_advanced.rs` 覆盖 `--wal-mb 1` 55+ 次操作多代 75% WAL→RBIN3 滚转压缩、两层嵌套脏 overlay 链（含配额 `import-dir` / 脏 `retention` / 脏 `reap` / `--force` 强制物化）与硬链 `tag set` + 兄弟读取；`crates/rafs-fuse/tests/live_fuse_resilience_e2e.rs` 在真实 Linux `/dev/fuse` 验证 `rafs mount` `SIGKILL` 崩溃 WAL 零丢失恢复与重挂、真实位腐 → FUSE `EIO` → `run_scrub` 锁存 `DegradedReadOnly` → 游离 fd 全返 `EROFS`、跨分支 `rename`/`link` `EXDEV` 及稀疏打洞 `export-dir`/`import-dir` 闭环。
- 全量回归：`cargo test --workspace` 全工作区 100% PASS（0 警告、0 残留挂载）；全部 **11/11** 历史基准（`bench_round12.py` 至 `bench_round3.py` 及 `bench_multi_agent.py`）100% PASS 零退化；65k-ext 实测卷 `rafs fsck ok=true`（245.63 ms）。

### Round-12 真机实测（12 项缺陷清零、零全表解码 `RAFSDELTA3 import` / `import-dir` / 脏 WAL 全控制面 / 配额写 / 脏 Overlay 回收，以及 27 子命令 + 实机 FUSE3 全栈 E2E）

运行 `python3 scripts/bench_round12.py` 的 Round-12 真机实测（`65k-ext` 256 MiB 唯一块 `weights.bin` + 200 JSON 卷对比 Round-11 基线，同步完成 `R12-BUG-01`—`R12-BUG-12` 全部 12 项 FUSE3 / 引擎 / 存储缺陷修复与回归锁死，涵盖 FUSE3 `O_CREAT|O_TRUNC` 清除 `FOPEN_KEEP_CACHE`、游离未链接文件 `/proc/self/fd/N` 重开、MultiBranch `/main` `..` 父 inode 与 `access` 非法掩码校验、`apply_refcount_deltas` 释放槽位回收到 `free_index`、快写 `data=ordered` 落盘屏障与预检 WAL 容量、批量 `lease reap` 全帧预编码原子容量校验、`fast_wal_cli` `live_extents` 失效、不存在分支先于护栏返回 `NotFound`、`tree_reader` `RollbackBranch` 同步 `overlay_base_snap`、`fast_export_wire` 同 `tree_hash` 不同 `inode_id` 防错链、`state.rs` `ImportDelta3`/`ImportDirBatch` WAL 并行 CRC32C 校验，以及 `persist_degraded_ro` 保留磁盘检查点 `commit_seq` 防未检查点 WAL 无法抢救）：

| Round-12 基准场景 (65k-ext 256 MiB 唯一块 + 200 JSON) | Round-11 基线 | Round-12 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 65k-ext 脏 overlay `rafs lease reap`（1 个过期脏分支，单批合并写 + 精确 `GcReclaimStats`） | 306.74 ms | **4.27 ms** | **71.84x** |
| 65k-ext `rafs import`（`RAFSDELTA3 --as-branch`，`RWAL2` Tag 11 零全表解码） | 298.99 ms | **5.92 ms** | **50.51x** |
| 65k-ext `rafs import`（`RAFSDELTA3` snapshot，`RWAL2` Tag 11） | 258.03 ms | **5.13 ms** | **50.30x** |
| 65k-ext post-WAL `rafs snapshot inspect`（`base` 精确增减界追踪，零树解码） | 89.01 ms | **2.18 ms** | **40.83x** |
| 65k-ext `rafs import-dir`（5 小文件导入 `/added`，`RWAL2` Tag 12 批量写入） | 233.63 ms | **7.23 ms** | **32.31x** |
| 65k-ext 脏 WAL `rafs branch inspect`（`Arc::ptr_eq` 增量 diff + 精确下界计数） | 101.51 ms | **3.98 ms** | **25.51x** |
| 65k-ext 脏 WAL `rafs quota show`（`Arc::ptr_eq` 增量 diff） | 87.72 ms | **3.69 ms** | **23.77x** |
| 65k-ext 脏 WAL `rafs branch delete`（零拷贝跳过大块数组 + 64 KiB 预读 WAL） | 104.54 ms | **4.99 ms** | **20.95x** |
| 65k-ext `--max-bytes` 配额分支 `rafs write`（4 KiB dedup-hit，0 独占配额计费） | 79.43 ms | **4.02 ms** | **19.76x** |
| 65k-ext 脏 WAL `rafs branch reset` | 98.26 ms | **5.18 ms** | **18.97x** |
| 65k-ext post-WAL-merge `rafs clone`（`tree_reader` Merge 保留惰性块切片） | 115.75 ms | **6.43 ms** | **18.00x** |
| 65k-ext 脏 WAL `rafs snapshot create` | 102.40 ms | **5.76 ms** | **17.78x** |
| 65k-ext 脏 WAL `rafs checkpoint create` | 94.91 ms | **5.48 ms** | **17.32x** |
| 65k-ext `--max-bytes` 配额分支 `rafs write`（miss + `R12-BUG-05` `data=ordered` 双屏障） | 79.43 ms | **4.99 ms** | **15.92x** |
| 65k-ext 脏 WAL `rafs branch fork-batch`（8x，单次合并写 WAL 帧） | 96.40 ms | **6.08 ms** | **15.86x** |
| 65k-ext 脏 WAL `rafs branch fork`（单次合并写 WAL 帧） | 80.64 ms | **5.29 ms** | **15.24x** |

- **全栈 E2E 补齐**：新增 `crates/rafs-cli/tests/cli_e2e_lifecycle.rs`、`crates/rafs-cli/tests/cli_e2e_resilience.rs` 与 `crates/rafs-fuse/tests/live_fuse_e2e.rs`，进程级 100% 覆盖全部 **27 个 CLI 子命令**（含真实 `rafs mount` MultiBranch / SingleBranch `--fast-fuse`、8-Agent 并发 POSIX 混合操作、实盘 bitrot `scrub`/`DegradedReadOnly`/`fsck`/`salvage` 含未检查点 WAL 抢救、torn WAL 只读 `fsck` 与 epoch `P+1` 自愈、多跳增量传输篡改/断链拒绝）。
- **全 10 轮历史基准零退化**：顺序运行 `bench_round11.py`—`bench_round3.py` 及 `bench_multi_agent.py` 全部 **10/10 PASS（0 失败）**，全量基准卷 `rafs fsck ok=true`。

### Round-11 真机实测（零解码 `Retention` / 分支到分支 `Fork`、活跃 WAL 全控制面投影、`RBIN3` 落盘排序 Dedup 索引写与 `RAFSDELTA3` Merkle 剪枝增量导出）

运行 `python3 scripts/bench_round11.py` 的 Round-11 真机实测（`65k-ext` 256 MiB 唯一块 `weights.bin` + 200 JSON 卷对比 Round-10 基线，同步完成 `R11-BUG-01`—`R11-BUG-08` 全部 8 项 FUSE3 / 引擎 / 存储 / 救援 / 快路径缺陷修复与回归锁死，涵盖 FUSE3 可写目录 `access(W_OK)` 修复与游离 inode `access`、`FUSE_DESTROY`/`stop_fuse_mount` 卸载 `--fast-fuse` 落盘屏障与非 root `hdr.uid`/`hdr.gid` 属主保留、`scrub_salvage` 按偏移排序/EOF 非对齐读界修复与权限恢复、`append_wal_mutation` 非持久写屏障、`truncate_io` 异常分支 `abort_delta_tracking`、`fast_wal_cli` `RollbackBranch` 悬空 overlay 修复、`fast_wal_r10` `safety_name` 碰撞检测及 `fast_read_tag`/`tree_reader` 全量 delta 追踪与 `RenamePath`/`Hardlink`/`CloneFile` 惰性块切片同步）：

| Round-11 基准场景 (65k-ext 256 MiB 唯一块卷) | Round-10 基线 | Round-11 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 65k-ext `rafs snapshot retention`（idle / 0 删除） | 181.87 ms | **2.20 ms** | **82.67x** |
| 65k-ext `rafs snapshot retention`（删 1 个空 overlay 快照） | 190.40 ms | **3.26 ms** | **58.40x** |
| 65k-ext `rafs branch fork main <NEW>`（分支到分支，复用 base 快照） | 156.76 ms | **3.66 ms** | **42.83x** |
| 65k-ext `rafs branch fork main <NEW>`（分支到分支，首次双帧自动建 base） | 156.76 ms | **3.79 ms** | **41.36x** |
| 65k-ext 活跃 WAL `rafs branch fork <SNAP>`（含写入 WAL 投影） | 99.55 ms | **2.62 ms** | **38.00x** |
| 65k-ext 活跃 WAL `rafs branch fork <BRANCH>`（含写入 WAL 投影） | 104.65 ms | **2.91 ms** | **35.96x** |
| 65k-ext 活跃 WAL `rafs branch delete`（含写入 WAL 投影） | 94.95 ms | **2.74 ms** | **34.65x** |
| 65k-ext 活跃 WAL `rafs lease set`（含写入 WAL 投影） | 90.74 ms | **2.76 ms** | **32.88x** |
| 65k-ext 活跃 WAL `rafs lease renew`（含写入 WAL 投影） | 92.63 ms | **2.85 ms** | **32.50x** |
| 65k-ext 活跃 WAL `rafs snapshot pin/unpin`（含写入 WAL 投影） | 90.61 ms | **2.88 ms** | **31.46x** |
| 65k-ext `rafs export --from base`（`RAFSDELTA3` Merkle 剪枝增量导出） | 118.77 ms | **4.08 ms** | **29.11x** |
| 65k-ext 活跃 WAL `rafs quota set`（含写入 WAL 投影） | 87.37 ms | **3.02 ms** | **28.93x** |
| 65k-ext 默认 `--dedup` `rafs write`（4 KiB dedup-hit，排序尾段插值窗查找） | 86.23 ms | **4.12 ms** | **20.93x** |
| 65k-ext 默认 `--dedup` `rafs write`（4 KiB dedup-miss，零解码写） | 94.95 ms | **4.58 ms** | **20.73x** |
| 65k-ext 默认 `--dedup` `rafs write`（覆写已有小文件 `/cfg_001.json`） | 93.11 ms | **4.87 ms** | **19.12x** |

- `RAFSDELTA3` 增量归档体积仅 **11,116 B**（相对 `RAFSDELTA2` `2,921,181 B` 缩减 **262.8x**），目标 65k 卷实机 `import` 回放 `267.06 ms` 且源/目标卷 `fsck ok=true`；分支到分支 `fork-batch`（8 分支自动建 base）仅 **3.39 ms**；小文件覆写独立单项实测 **4.22 ms（22.1x）**；全部 6 组实测卷 `rafs fsck ok=true`。
- 同步顺序回归 `bench_round10.py`、`bench_round9.py`、`bench_round8.py`、`bench_round7.py`、`bench_round6.py`、`bench_round5.py`、`bench_round4.py`、`bench_round3.py` 与 `bench_multi_agent.py` 全部 9 轮历史基准 100% PASS 零退化（Round-10 `lease reap` idle **2.19 ms / 83.48x**、`quota show` overlay **2.29 ms / 83.91x**、`snapshot inspect` **2.15 ms / 77.41x**、`clone` 256 MiB **4.96 ms / 50.13x**、`branch promote` **4.10 ms / 57.28x**；Round-9 冷 FUSE 64 MiB 读 **70.96 ms / 2.00x**；Round-8 持久化 `10× cfr` **7.98 ms / 38.02x**；Round-7 `--fast-fuse 10×` 跨引用 64 MiB `cfr` **3.48 ms / 358.92x**；Round-4 持久化 `50× pure fsync` **2.43 ms / 216.44x**、`branch delete` 8k **3.81 ms / 128.17x**；Round-3 默认持久化 FUSE3 64T **11,686.9 ops/s / 12.59x**；Round-2 FUSE Quota `pwrite` **43,291.3 ops/s / 120.96x**、32-Agent `fork-batch` **3.90 ms / 619.3x vs cp -a**），全部实测卷 `fsck ok=true`。

### Round-10 真机实测（`CloneFile`/`PromoteBranch`/`MergeBranch` `RWAL2` Tag 9、零解码 `Lease Reap`、`RBIN3 RefMetrics` 瞬时 Quota/Inspect 与 `--no-dedup` 极速写）

运行 `python3 scripts/bench_round10.py` 的 Round-10 真机实测（`65k-ext` 256 MiB 唯一块 `weights.bin` + 200 JSON 卷对比 Round-9 基线，同步完成 `R10-BUG-01`—`R10-BUG-08` 全部 8 项 FUSE3 / 引擎 / 存储 / 快速 WAL 缺陷修复与回归锁死，涵盖游离打开多 GiB 稀疏文件免 OOM 块表与 POSIX `nlink=0`、`handle_open` `open_gate` 锁竞态与虚拟目录 `EISDIR`、`try_fast_set_tag` WAL 满静默丢标签修复、`merge_branches` 目标 `max_exclusive_bytes` 字节配额、错误路径 `abort_delta_tracking` 防泄漏、`fast_wal_cli` overlay 继承与 75% WAL 阈值检查及 `summary_wal` Hardlink 失效同步）：

| Round-10 基准场景 (65k-ext 256 MiB 唯一块卷) | Round-9 基线 | Round-10 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 65k-ext `rafs quota show`（overlay 分支，含兄弟分支 WAL 写入） | 192.16 ms | **2.21 ms** | **86.95x** |
| 65k-ext `rafs lease reap`（idle / 0 过期分支） | 182.82 ms | **2.34 ms** | **78.13x** |
| 65k-ext `rafs snapshot inspect`（`base` 快照，ckpt） | 166.43 ms | **2.17 ms** | **76.70x** |
| 65k-ext `rafs branch inspect`（overlay 分支，含兄弟分支 WAL 写入） | 166.93 ms | **2.23 ms** | **74.86x** |
| 65k-ext `rafs lease reap`（1 过期空 overlay 分支） | 261.89 ms | **3.54 ms** | **73.98x** |
| 65k-ext `rafs quota show`（`main` 分支，ckpt） | 160.01 ms | **2.21 ms** | **72.40x** |
| 65k-ext `rafs branch promote`（`ag_prom -> main`，`RWAL2` Tag 9） | 234.84 ms | **4.31 ms** | **54.49x** |
| 65k-ext `rafs clone`（256 MiB 65k-blk `weights.bin`，`RWAL2` Tag 9） | 248.66 ms | **4.57 ms** | **54.41x** |
| 65k-ext `rafs merge`（clean disjoint `m_i -> main`，`RWAL2` Tag 9） | 262.30 ms | **5.67 ms** | **46.26x** |
| 65k-ext `rafs clone`（小文件 `cfg_001.json`，`RWAL2` Tag 9） | 172.23 ms | **4.31 ms** | **39.96x** |
| 65k-ext `--no-dedup` `rafs write`（4 KiB 新文件零解码写） | 90.51 ms | **5.11 ms** | **17.71x** |

- `--no-dedup` 4 KiB 写入同卷 full-open 对照 `94.57 ms -> 5.11 ms`（**18.51x**，独立单项实测 `4.41 ms` = **22.09x**）；首轮 clean merge **5.27 ms**（**49.77x**）；全部 5 组实测卷 `rafs fsck ok=true`。
- 同步顺序回归 `bench_round9.py`、`bench_round8.py`、`bench_round7.py`、`bench_round6.py`、`bench_round5.py`、`bench_round4.py`、`bench_round3.py` 与 `bench_multi_agent.py` 全部 8 轮历史基准 100% PASS 零退化（Round-9 冷 FUSE 64 MiB 读 **76.46 ms / 1.85x**、`export-dir` **81.46 ms / 1.36x**；Round-8 持久化 `10× cfr` **7.09 ms / 42.79x**、`10× partial trunc` **33.53 ms / 6.69x**；Round-7 `--fast-fuse 10× cfr` **3.75 ms / 94.82x**、`20× 64 MiB trunc->0` **6.06 ms / 26.31x**；Round-5 并行 `fsck/scrub` **1049.6 / 1122.3 MiB/s**；Round-3 `128× lease reap` **50.71 ms / 1.77x**），全部实测卷 `fsck ok=true`。

### Round-9 真机实测（Lease/SnapshotDelete/Rollback `RWAL2` Tag 9、有序 `RBIN3` 二分直读、零分配 FUSE 流式读与 `AHashMap` 大块记账）

运行 `python3 scripts/bench_round9.py` 的 Round-9 真机实测（对比 Round-8 基线及同卷全量开卷，同步完成 `R9-BUG-01`—`R9-BUG-08` 全部 8 项 FUSE / 引擎 / 存储 / 传输 / Reflink 缺陷修复与回归锁死，涵盖同硬链 inode 与跨目录兄弟硬链 `RENAME_EXCHANGE`、`O_CREAT` 目录 `EISDIR`、游离文件完整 xattr 与稀疏 `ftruncate` 防 OOM、`FALLOC_FL_ZERO_RANGE`、`salvage` 稀疏流式落盘与坏块清理、`import-dir` 保留目录 `uid`/`gid`、`--fast-fuse` 下 `dirty_extents` 零泄漏、`--no-dedup` 卷 `transfer_v2` 全量与增量语义及 `reflink` 缺父目录前置校验）：

| Round-9 基准场景 | 基线（R8 / 同卷全量开卷） | Round-9 实测 | 提升倍数 |
| --- | ---: | ---: | ---: |
| 65k-Extent 卷冷 CLI `10× snapshot delete`（`RWAL2` Tag 9 vs 同卷 RW 全量开卷） | 827.50 ms | **29.13 ms** | **28.41x** |
| 65k-Extent 卷冷 CLI `10× lease set`（`RWAL2` Tag 9 vs 同卷 RW 全量开卷） | 827.50 ms | **30.70 ms** | **26.95x** |
| 65k-Extent 卷冷 CLI `10× lease renew`（`RWAL2` Tag 9 vs 同卷 RW 全量开卷） | 827.50 ms | **31.35 ms** | **26.40x** |
| 65k-Extent 卷冷 CLI `10× read`（有序 `RBIN3` O(log E) 二分 vs 同卷 RO 全量开卷） | 770.22 ms | **38.68 ms** | **19.91x** |
| 65k-Extent 卷冷 CLI `10× tag set`（零 Extent `RWAL2` Tag 3 vs 同卷 RW 全量开卷） | 827.50 ms | **44.14 ms** | **18.75x** |
| 65k-Extent 卷冷 CLI `10× tag get`（免 Extent 树读 vs 同卷 RO 全量开卷） | 770.22 ms | **42.01 ms** | **18.33x** |
| 16k-Extent 卷冷 CLI `10× lease renew` / `lease set` / `snapshot delete`（R8 基线） | 423.82 / 425.19 / 448.52 ms | **28.30 / 28.55 / 32.03 ms** | **14.98x / 14.89x / 14.00x** |
| 64 MiB 唯一块 `--fast-fuse` `10×` 跨引用 `copy_file_range`（`AHashMap` + O(1) `BlockMap`） | 51.35 ms | **11.86 ms** | **4.33x** |
| 64 MiB 唯一块单文件 `import-dir`（零拷贝切片 + 多核并行哈希） | 647.51 ms | **212.36 ms** | **3.05x** |
| 64 MiB 唯一块 `--fast-fuse` `10× truncate -> 0`（`OwnExtentMap` `AHashMap`） | 78.50 ms | **31.51 ms** | **2.49x** |
| 16k-Extent 4k 文件冷 CLI `10× read` / `tag set` / `tag get`（均值 vs R8） | 227.94 ms | **115.51 ms** | **1.97x** |
| 64 MiB 唯一块冷 FUSE3 顺序读（零分配 `ExtentReadMeta` + 合并读防抖动） | 141.76 ms | **78.96 ms** (810.5 MiB/s) | **1.80x** |
| 64 MiB 唯一块单文件 `export-dir`（并行 256 KiB 合并读写） | 110.64 ms | **86.80 ms** | **1.27x** |
| 16k-Extent 卷冷 CLI `5× rollback`（全量 SHA-256 预检 + Tag 9 WAL） | 429.92 ms | **354.19 ms** | **1.21x** |

- `65k-ext` 卷 `10× lease set / renew / snapshot delete` 相对 Round-8 全量重写 `RBIN3`（`~1,600 ms`）实测跨度超过 **50x**，并在同卷保守 RW 全量开卷对比下仍达 **26.40x–28.41x**；全部 3 组实测卷 `rafs fsck ok=true`。
- 同步回归 `bench_round8.py`、`bench_round7.py`、`bench_round6.py`、`bench_round5.py`、`bench_round4.py`、`bench_round3.py` 与 `bench_multi_agent.py` 全部 7 轮历史基准零退化且多项再破纪录（Round-8 `--fast-fuse 10× cfr` **3.54 ms / 17.14x**、`10× 32 MiB punch_hole` **45.89 ms**、持久化 `10× partial trunc` **35.06 ms / 6.39x**；Round-7 `--fast-fuse 20× 64 MiB trunc->0` **6.43 ms / 24.79x**；Round-4 `snapshot delete 8k extents` **4.02 ms / 109.91x**、`--fast-fuse 1,024×4 KiB` 流式写 **5.89 ms / 408.21x**；Round-3 `rollback` **40.86 ms / 7.06x**；Round-2 FUSE Quota `pwrite` **41,221.1 ops/s / 115.17x**），全部实测卷 `fsck ok=true`。
