# ADR：NaOS 用户态 Ext4 文件系统服务架构（`ext4d`）

- 状态：Proposed
- 日期：2026-12-28
- 适用范围：用户态持久化 POSIX 文件系统服务 `ext4d`（`naos/src/usr/rust/ext4d`）、块设备与分区适配、JBD2 日志与挂载恢复策略、`vfsd` / `MountControl` 对接、`util/disk.py` 与双阶段测试验证
- 关联文档：
  - [总体架构](ARCHITECTURE.md)
  - [用户态文件系统架构](USERSPACE_FILESYSTEM_ADR.md)
  - [VFS 与块设备架构](VFS_BLOCK_DEVICE_ADR.md)
  - [用户子系统与文件系统权限架构](USERSPACE_USER_SUBSYSTEM_ADR.md)

---

## 1. 背景与目标

### 1.1 当前现状与痛点

NaOS 已实现完全运行在用户态的 VFS（`vfsd`）、块设备驱动（`virtioblkd` / `ramdiskd`）以及 FAT32 持久化文件系统 worker（[`exfatd`](../naos/src/usr/rust/exfatd/src/lib.rs)），并完成了用户子系统与 `vfsd` DAC 权限框架（[USERSPACE_USER_SUBSYSTEM_ADR.md](USERSPACE_USER_SUBSYSTEM_ADR.md)）。但现有持久化磁盘格式 FAT32 存在结构性局限：

1. **缺失原生 POSIX 元数据**：FAT32 无原生 inode、`uid`/`gid`、`mode`（rwx / sticky / setgid）和纳秒级时间戳，当前只能靠挂载参数合成默认权限，无法支撑持久化多用户根分区与 `chmod`/`chown`。
2. **缺失硬链接与符号链接**：`exfatd` 对 `link_at`、`symlink`、`readlink` 均确定性返回 `EOPNOTSUPP`，限制了核心工具链、动态库符号链接（如 `libfoo.so -> libfoo.so.1`）和标准 POSIX 软件生态。
3. **无事务日志与崩溃一致性**：FAT32 缺乏类似 JBD2 的元数据日志机制，异常掉电或服务异常退出后容易出现孤儿簇链与目录项不一致。
4. **重命名破坏伪 inode 稳定性**：`exfatd` 使用路径 FNV-1a 哈希生成伪 `st_ino`，跨目录 `rename` 会改变文件 inode 号。

### 1.2 核心目标

1. **引入纯 Rust 用户态 `ext4d` 服务**：零内核改动、零 NaoIDL 协议改动，直接作为标准 `MountControl` / `Directory` / `File` worker 接入 `vfsd`。
2. **补齐完整原生 POSIX 磁盘语义**：实现 [VFS_BLOCK_DEVICE_ADR.md §14 附录 A](VFS_BLOCK_DEVICE_ADR.md#L619-L639) 中的原生 inode 文件系统列——稳定 `st_ino`、硬链接（`st_nlink`）、符号链接、原生 `uid`/`gid`/`mode` 持久化、纳秒时间戳、`truncate`/`allocate`、`flock` 与 `materialize`。
3. **提供崩溃一致性与宿主机互操作能力**：支持标准 Linux `mkfs.ext4` 默认特性集（`extents`、`64bit`、`has_journal`、`metadata_csum`、`dir_index`），所有写操作产出镜像必须通过宿主机 `e2fsck -fn` 零错误校验。
4. **严守 NaOS 启动与介质安全契约**：正常启动路径永不自动格式化或静默修复坏卷；只读挂载绝不向块设备发出写请求。

---

## 2. 范围与非目标

### 2.1 本期覆盖范围（In Scope）

| 模块 / 层面 | 覆盖内容 | 阶段 |
| :--- | :--- | :--- |
| 核心 ext4 引擎 | 引入纯 Rust `rust-fs-ext4`（v0.10.0+，MIT 协议）作为 ext2/3/4 磁盘格式、Block Cache 与 JBD2 日志引擎 | M1 |
| 块设备与分区适配 | 对接 `BlockDevice` 协议（复用固定 `MemoryObject` 传输窗口与 flush/FUA 映射）；支持 MBR `0x83` Linux 分区与可选 GPT / 裸卷识别 | M1 |
| POSIX Worker 与协议服务 | 实现 `MountControl`、`Directory`、`File` 全量方法；维护 `MountMetrics`、`ProcessIoTable`、`naos-file-lock` 与 open-but-unlinked 延迟回收 | M1 |
| 宿主机自动化测试 | Linux 宿主机 `cargo test --locked -p ext4d`：基于 `mkfs.ext4` 镜像执行全套 POSIX 契约测试 + `e2fsck -fn` 校验 + 脏日志只读挂载测试 | M1 |
| NaOS 数据盘接入 | 编译进系统镜像，作为独立数据分区（如 `/data`）在 QEMU + VirtIO-blk 上挂载、读写、重启持久化并回检 | M2 |
| 多用户 POSIX 根分区演进 | 配合 `util/disk.py` 支持 p1（FAT32 引导/ESP）+ p2（ext4 根分区）双分区镜像，与 `authd` 协同形成完整持久化多用户系统 | M3 |

### 2.2 明确非目标（Non-Goals）

- **不修改内核或新增文件系统系统调用**：`ext4d` 完全运行在用户态，仅依赖既有 `BlockDevice`、`MemoryObject`、`Vfs`、`MountControl`、`Directory`、`File` 协议。
- **不替换引导分区格式**：BIOS GRUB / UEFI 引导分区继续使用独立 FAT32 分区，避免引导加载器与 ext4 新特性产生耦合。
- **不在正常服务启动时自动格式化或静默修复**：未格式化或严重损坏的介质必须明确报错并拒绝挂载；格式化与离线修复属于独立运维/测试命令（如宿主机 `mkfs.ext4` / 独立工具）。
- **暂不扩展 NaoIDL 以暴露 ext4 专属特性**：POSIX.1e ACL、xattr、fscrypt、project quota、online resize 等不在本期协议暴露范围内（底层引擎保留兼容读/维护能力，不破坏镜像一致性）。
- **不替换 `vfsd` 的权限决策地位**：`vfsd` + `naos-dac` 仍是唯一策略执行点（PEP），`ext4d` 不重复实现进程凭证鉴权，只负责原子持久化并返回准确的 `uid`/`gid`/`mode`。

---

## 3. 核心引擎选型与实测依据

### 3.1 候选方案评估

| 候选方案 | 语言 / 协议 | 读写与日志 | API 抽象与 NaOS 契合度 | 结论 |
| :--- | :--- | :--- | :--- | :--- |
| **`rust-fs-ext4`** (`antimatter-studios`) | 纯 Rust / MIT | ext2/3/4 完整读写 + **JBD2 写日志与崩溃重放** + `metadata_csum` + HTree | 提供完整 **inode 级（`*_ino` / `*_at`）API** 与极简 `BlockDevice` trait；默认特性仅 6 个纯 Rust 依赖 | **采用** |
| `rsext4` (`Starry-OS`) | 纯 Rust / Apache-2.0 (`no_std`) | 读写 + JBD2 + 多级缓存 | 公开句柄 `OpenFile` 基于路径缓存并在每次读写时按路径重查，难以直接映射 NaOS 的 `NodeKey` 与 `rename_at`/`link_at` | 不采用 |
| `ext4plus` (`arihant2math`) | 纯 Rust (`no_std` + async) | 读完整；**不支持写日志** | 处于早期 RC，`chmod`/`chown`/`link`/`symlink`/`rename`/`truncate` 高层变更接口不齐 | 不采用 |
| `lwext4` (`lwext4_rust` / FFI) | C + Rust wrapper | 成熟完整 | 需将 C 代码交叉编译并桥接 NaOS `mlibc`/freestanding，增加构建链路复杂度与 FFI 安全面 | 备选兜底 |
| 从零自研纯 Rust 引擎 | 纯 Rust | 需分阶段实现 extent/alloc/csum/JBD2 | 研发与边界验证周期长，不利于快速打通 NaOS 原生 POSIX 磁盘根分区 | 不采用 |

### 3.2 前置实测结论（2026-12-28）

在确定本 ADR 前，已针对 `rust-fs-ext4` v0.10.0 完成两项关键实测：

1. **宿主机 `mkfs.ext4` + 全套 POSIX 写操作 + `e2fsck -fn` 互操作**：
   - 使用 Linux `mke2fs 1.47.4` 默认参数（启用 `extents`、`64bit`、`has_journal`、`metadata_csum`、`dir_index`）创建 32 MiB 镜像；
   - 连续执行 `mkdir_at`、`create_at`、`pwrite_ino`、`read_ino`、`chmod_ino`、`chown_ino`、`utimens_ino`（纳秒）、跨目录 `link_at`、短/长（120B）`symlink_at` + `read_link_ino`、`truncate_ino`（扩容与缩容）、跨目录 `rename_at`、`unlink_at`、`read_dir_ino`、`rmdir_at`、`flush`、`finish`；
   - 结果：全部断言通过，随后运行 `e2fsck -fn` Pass 1–5 **零错误通过**。
2. **NaOS 目标平台交叉编译**：
   - 使用 NaOS 固定 stage1 Rust 工具链（`x86_64-unknown-naos.json`，`-Z build-std=std,panic_abort -Z json-target-spec`）对 `rust-fs-ext4 --lib`（默认特性，不启用 `cli`/`ffi`）执行 `cargo check`；
   - 结果：**零报错、零补丁一次性通过**。
3. **I/O 与 JBD2 刷盘特性实测（4 KiB 块大小，64 MiB 镜像，`mount_with_cache(1024)`）**：
   - 连续创建并写入 100 个 1 KiB 小文件（200 次 `apply_*` 调用）：产生 `3221` 次 `write_at` 与 **`805` 次 `flush()`**（平均每次写操作触发约 4 次 JBD2 屏障 flush）；
   - 顺序写入 4 MiB（64 次 64 KiB `apply_pwrite_ino`）：产生 `2960` 次 `write_at`（写放大约 2.8x）与 **`260` 次 `flush()`**；
   - 顺序读取 4 MiB（64 次 64 KiB `read_ino`）：产生 **`1024` 次 4 KiB `read_at`**（`rust-fs-ext4` 内置 cache 仅缓存元数据块，不缓存普通文件数据块）；
   - **设计启示**：必须在 `block_adapter.rs` 中加入 **顺序预读缓冲**（降低大文件读 IPC 次数）和 **可配置的刷盘策略**（避免非 `fsync` 写路径被 4x 硬件 `VIRTIO_BLK_T_FLUSH` 拖垮）。
4. **宿主机免 root 制作正确 `uid/gid` 镜像实测**：
   - 实测 `mke2fs 1.47.4` 原生支持 `mkfs.ext4 -F -b 4096 -E root_owner=0:0 -d <tarball> <img_path>`；
   - 通过 Python `tarfile` 显式写入 `uid=0, gid=0, mode` 后交由 `mkfs.ext4 -d`，`debugfs stat` 确认目标文件属主严格为 `User: 0 Group: 0`，全程无需 `root`、`fakeroot` 或 `mount -o loop`。

---

## 4. 总体架构与模块分层

### 4.1 运行时拓扑

```text
┌──────────────────────────────────────────────────────────────────────┐
│ 用户进程 / BusyBox / Coreutils / authd                                │
└───────────────────────────────┬──────────────────────────────────────┘
                                │ Directory / File (NaoIDL + MemoryObject)
                                ▼
┌──────────────────────────────────────────────────────────────────────┐
│ vfsd (全局命名空间、跨挂载解析、symlink 跟踪、naos-dac 权限判定 PEP)     │
└───────────────┬───────────────────────────────────┬──────────────────┘
                │ MountControl / Directory / File   │ MountControl
                ▼                                   ▼
┌────────────────────────────────────┐   ┌─────────────────────────────┐
│ ext4d (独立 Rust 用户态服务进程)     │   │ exfatd / tmpfsd / vdevd ... │
│ • service.rs: 服务发现与租约获取     │   └─────────────────────────────┘
│ • mount_control.rs: VFS 协议分发     │
│ • worker.rs: POSIX 矩阵与句柄表      │
│ • orphan.rs: open-but-unlinked 管理 │
│ • block_adapter.rs: BlockDevice 桥接 │
│ • rust-fs-ext4: 磁盘格式 + Cache/JBD2│
└───────────────┬────────────────────┘
                │ BlockDevice (LBD lease + 固定 MemoryObject 传输窗口)
                ▼
┌──────────────────────────────────────────────────────────────────────┐
│ virtioblkd / ramdiskd (用户态块设备驱动，PCI DMA / 内存介质)           │
└──────────────────────────────────────────────────────────────────────┘
```

### 4.2 Crate 目录与模块边界（`naos/src/usr/rust/ext4d`）

保持与 [`exfatd`](../naos/src/usr/rust/exfatd/src/lib.rs) 同构的分层，便于双平台测试（Linux 宿主机单元测试 + NaOS 生产服务）：

```text
naos/src/usr/rust/ext4d/
├── Cargo.toml
├── src/
│   ├── lib.rs             # 宿主机可测库入口
│   ├── main.rs            # 独立守护进程入口（解析配置、启动 service）
│   ├── block.rs           # BlockClient trait、BlockInfo、RamBlockDevice/FileBlockDevice（宿主机测试）
│   ├── partition.rs       # 分区表解析（MBR 0x83 / GPT Linux FS / 裸卷识别边界）
│   ├── block_adapter.rs   # 将 BlockClient + 分区偏移区间桥接为 fs_ext4::block_io::BlockDevice
│   ├── errno.rs           # fs_ext4::Error -> POSIX Errno 确定性映射
│   ├── orphan.rs          # 打开句柄引用计数与 open-but-unlinked 延迟清理状态机
│   ├── worker.rs          # Ext4Worker：封装 fs_ext4::Filesystem，实现完整 POSIX 矩阵与元数据缓存
│   ├── mount_control.rs   # MountControl / Directory / File 协议服务、MountMetrics、ProcessIoTable
│   ├── namespace_binding.rs # NamespaceBinding 客户端辅助（复用 exfatd 模式）
│   └── service.rs         # ServiceDirectory 解析、BlockDevice 租约获取、Vfs.prepare_mount 提交与事件循环
└── tests/
    ├── posix_matrix.rs    # 全量 POSIX 操作 + mkfs.ext4 / e2fsck -fn 互操作测试
    ├── journal_ro.rs      # 脏日志只读不落盘 + 可写恢复测试
    └── orphan_unlink.rs   # open-but-unlinked、跨目录 rename_at、硬链接计数与崩溃清理测试
```

> **公共代码抽离原则**：M1 阶段允许 `ext4d` 保持自包含（参考 `exfatd` 的 `block.rs`/`mount_control.rs` 结构），不为了抽象而修改稳定运行中的 `exfatd`；待 M2 在 QEMU 稳定运行后，再评估将 `BlockClient`、`RemoteBlockIo`、`ProcessIoTable`、`MountMetrics` 下沉为共享内部 crate（如 `naos-fs-worker`）。

---

## 5. 关键设计决策

### 5.1 块设备桥接与 I/O 缓存（`block_adapter.rs`）

1. **字节偏移到扇区对齐转换**：
   - `fs_ext4::block_io::BlockDevice` 提供字节级 `read_at(offset, buf)` / `write_at(offset, buf)`；
   - `block_adapter.rs` 将其映射到分区窗口 `[part_start_byte, part_end_byte)` 内的 `BlockClient` 逻辑扇区读写：
     - 严格越界检查（超出分区范围直接返回 I/O 错误，绝不越界读/写邻近分区）；
     - 若起止偏移非 `logical_block_bytes` 对齐，使用单个复用的扇区对齐暂存缓冲执行 read-modify-write；
     - 单次传输超过 `BlockInfo.max_transfer_bytes` 时自动分片；
     - 生产态 `RemoteBlockIo` 复用单一固定 `MemoryObject` 传输窗口（与 `exfatd` 一致），避免每次块 I/O 反复创建和映射 `MemoryObject`。
2. **顺序预读缓冲、缓存与刷盘策略**：
   - **64 KiB 顺序预读缓存（Read-Ahead）**：鉴于实测 `rust-fs-ext4` 读数据块时按 4 KiB 逐块调用 `read_at`，`block_adapter.rs` 内置一层轻量的 64 KiB 顺序预读窗口（类似 `exfatd` 的 `ReadAheadCache`），将连续 4 KiB 读合并为单次 64 KiB `BlockDevice.read` IPC（4 MiB 文件读 IPC 次数从 1024 次降至 64 次）；任何写入重叠区间立即失效对应预读页，保证读写一致性；
   - **元数据缓存与内存压力回收**：挂载时使用 `Filesystem::mount_with_cache(dev, cache_blocks)`（默认 512~2048 个 4 KiB 块，即 2~8 MiB），并订阅 `naos://kernel/memory/pressure`，在收到内存压力通知时执行 `flush()` + `invalidate_cache()` + 清空预读窗口释放内存；
   - **JBD2 刷盘模式（`--sync-mode=relaxed|strict`）**：
     - 实测 `rust-fs-ext4` 每次 `apply_*` 会触发约 4 次 `BlockDevice::flush()`（JBD2 四屏障）；
     - **`relaxed`（默认）**：由于 NaOS `BlockDevice.write` 为同步顺序完成，`BlockDevice::flush()` 仅确保在途写已提交给块驱动，**不**在普通写路径下发高延迟硬件 `VIRTIO_BLK_T_FLUSH`，仅在显式 `File.sync` / `Directory.sync` / `Vfs.sync` / `unmount`（`fs.finish()`）时下发硬件 `BlockDevice.flush()`，兼顾 JBD2 结构有序性与日常吞吐；
     - **`strict`（可选）**：每次 `BlockDevice::flush()` 均透传到底层 `BlockDevice.flush()` / FUA，适用于掉电一致性压测或高安全数据卷；
   - 所有通过 `block_adapter.rs` 发出的读写/刷盘均计入 `MountMetrics`（`backend_read_*` / `backend_write_*` / `backend_flush_*` / `backend_errors`）。

### 5.2 分区识别、挂载策略与只读/脏卷契约

1. **卷识别与防误挂载**：
   - 支持两种明确配置的介质定位方式：
     - **MBR 主分区**：校验分区表合法性与无重叠，匹配唯一类型为 `0x83`（Linux 原生文件系统）的主分区；存在多个候选且未显式指定分区号时拒绝挂载。
     - **GPT 分区**（M2/M3 扩展）：匹配 Linux Filesystem Data GUID（`0FC63DAF-8483-4772-8E79-3D69D8477DE4`）。
     - **裸卷（无分区表）**：仅在显式配置（如 `ramdiskd` 或测试镜像）下允许直接从 LBA 0 探测 ext4 superblock（offset 1024 处魔数 `0xEF53`）。
   - **禁止静默格式化或修复**：若魔数不匹配、校验和错误或包含不支持的 `incompat` 特性，直接记录日志并以失败退出，绝不尝试 `mkfs` 或改写磁盘。
2. **只读挂载与脏日志（Zero-Write RO Contract）**：
   - 当底层 `BlockDevice` 声明 `READ_ONLY` 或挂载参数带 `VFS_PREPARE_MOUNT_FLAG_READ_ONLY` 时：
     - `block_adapter.rs` 返回 `is_writable() == false`，且任何 `write_at` 调用均防御性返回 `EROFS`；
     - 使用 `Filesystem::mount`（配合内置缓存），`rust-fs-ext4` 若检测到未提交的脏 JBD2 日志，仅通过 `populate_cache` 在内存中重放元数据以呈现一致视图，**保证零字节写回磁盘**。
3. **可写挂载与崩溃恢复**：
   - 可写挂载时调用 `Filesystem::mount_recovering`，执行标准 JBD2 日志重放与孤儿 inode 回收（`recover_orphans`），并清理上一次异常退出遗留的 `.naos-orphan/` 目录项；
   - 正常卸载（`MountControl` shutdown / `unmount`）时必须调用 `Filesystem::finish()`，将 `EXT4_VALID_FS` 干净标志写回 superblock 并执行底层 `flush`。

### 5.3 Inode 句柄模型与 Open-but-Unlinked 机制

1. **稳定 `NodeKey` 与 `st_ino`**：
   - 直接使用 ext4 原生 32 位 inode 号（`ino`）作为 `st_ino` 与 `NodeKey` 主键，并记录 `inode.generation` 防止 inode 号被快速回收复用后出现陈旧句柄误访问；
   - `st_dev` 使用 `vfsd` 在挂载提交时分配的稳定伪 `device_id`。
2. **Open-but-Unlinked 延迟回收（`orphan.rs`）**：
   - 源码审计表明，`rust-fs-ext4::Filesystem::apply_unlink_at` 在目标文件 `links_count` 降为 0 时会在同一事务中**立即释放数据块与 inode**。若此时仍有进程持有该文件的打开 `File` 句柄，后续 `pread`/`pwrite`/`fstat` 会失败。
   - **解决方案**：在 `ext4d` 内部维护 `open_refcounts: BTreeMap<u32, usize>`（记录每个 `ino` 当前活跃的 `File` 描述符数量）：
     - **情况 A（`open_refcounts[ino] == 0` 或 `links_count > 1`）**：直接调用 `fs.apply_unlink_at(dir, name)`，零额外开销；
     - **情况 B（`open_refcounts[ino] > 0` 且 `links_count == 1`）**：
       1. 惰性创建根目录下的内部隐藏目录（如 `/.naos-orphan`，权限 `0o700`，对普通 `Directory.list` 过滤或通过专用 `orphan_dir_ino` 隔离，禁止用户态路径直接 lookup 进入）；
       2. 通过单事务 `fs.apply_rename_at(dir, name, orphan_dir_ino, "<ino>-<seq>", true)` 将该文件原子移出原目录，原路径立刻消失（新 `lookup` 返回 `ENOENT`），同时 inode 与数据块保持有效，已有 `File` 句柄可继续 `pread`/`pwrite`/`ftruncate`/`fstat`（`fstat` 对外报告 `st_nlink = 0`）；
       3. 当该 `ino` 的最后一个 `File` 句柄关闭（`open_refcounts` 归零）时，调用 `fs.apply_unlink_at(orphan_dir_ino, "<ino>-<seq>")` 真正释放磁盘块与 inode；
       4. 若 `ext4d` 异常崩溃，下次可写挂载恢复阶段自动扫描并清空 `/.naos-orphan`，既保证磁盘空间不泄漏，也保证镜像在任意时刻均通过 `e2fsck -fn`。

### 5.4 POSIX 能力矩阵与协议映射

| NaoIDL 方法 | `ext4d` 实现方式 | 备注 |
| :--- | :--- | :--- |
| `Directory.open` / `lookup` | `lookup_at` + `stat_ino`；创建时 `apply_create_at` / `apply_mkdir_at` + 设置调用者 `uid`/`gid`/`mode` | 创建与元数据设置保持原子语义 |
| `Directory.list` | `read_dir_ino` 写入 caller `MemoryObject`，过滤内部孤儿目录项 | 目录游标按条目顺序分页；缓存最近目录快照并在目录 `mtime`/写操作变更时失效，避免大目录分页反复全扫 HTree |
| `Directory.stat` / `stat_node` | `stat_ino`（`NOFOLLOW` 由 `vfsd` 与 `ext4d` 协同处理，符号链接返回 `S_IFLNK`） | 返回真实 `ino`、`nlink`、`uid`、`gid`、`mode`、ns 时间戳、`blocks` |
| `Directory.create` / `remove` | `apply_mkdir_at` / `apply_create_at` / `apply_rmdir_at` / `apply_unlink_at`（经 `orphan.rs`） | 非空目录 `ENOTEMPTY`，目录 `unlink` 返回 `EISDIR` |
| `Directory.rename_at` | `apply_rename_at`（若覆盖已打开的末链接目标文件，先走 `orphan.rs` 保护） | 同挂载原子替换；跨挂载由 `vfsd` 返回 `EXDEV` |
| `Directory.link_at` | `apply_link_at(target_ino, dst_dir_ino, dst_name)` | 原生维护 `st_nlink`；禁止硬链接目录（`EPERM`） |
| `Directory.symlink` / `readlink` | `apply_symlink_at` / `read_link_ino` | 自动支持 fast symlink（<=60B）与 block symlink |
| `Directory.set_metadata` / `File.set_metadata` | `apply_chmod_ino` / `apply_chown_ino` / `apply_utimens_ino` | 完整持久化 `uid`/`gid`/`mode`/ns 时间戳 |
| `File.pread` / `pwrite` / `read` / `write` / `*v` | `read_ino` / `apply_pwrite_ino`，通过映射 `MemoryObject` 直接拷贝字节 | 按描述偏移更新；计入 `ProcessIoTable` |
| `File.truncate` / `allocate` | `apply_truncate_ino` / `apply_fallocate_keep_size` | 超过文件上限返回 `EFBIG` |
| `File.sync` / `Directory.sync` / `Vfs.sync` | `fs.flush()` -> 刷出脏页并调用 `BlockDevice.flush` | 保证 JBD2 提交落盘 |
| `File.materialize` | 在写入串行点创建只读 `MemoryObject`，按 `read_ino` 填充快照并返回 `(object, length, generation, device, inode)` | `generation` 随文件内容/长度修改单调递增 |
| `File.flock` | 接入共享 crate [`naos-file-lock`](../naos/src/usr/rust/naos-file-lock) | 按 `(ino)` 维护 BSD 建议性文件锁 |

### 5.5 错误码映射

`errno.rs` 将 `fs_ext4::Error` 确定性映射为标准 POSIX errno，不泄露内部错误字符串到协议错误码：

- `NotFound` -> `ENOENT`
- `AlreadyExists` -> `EEXIST`
- `NotADirectory` -> `ENOTDIR`
- `IsADirectory` -> `EISDIR`
- `DirectoryNotEmpty` -> `ENOTEMPTY`
- `NoSpace` -> `ENOSPC`
- `ReadOnly` -> `EROFS`
- `InvalidArgument` / `NameTooLong` -> `EINVAL` / `ENAMETOOLONG`
- `UnsupportedFeature` -> `EOPNOTSUPP`
- `Corrupt` / `Io` / `ChecksumMismatch` -> `EIO`

### 5.6 并发模型与锁粒度

- `ext4d` 沿用 `exfatd` 的单事件循环 + 串行文件系统变更点模型（Tokio reactor 负责多客户端 channel 就绪与异步 RPC 调度，`Ext4Worker` 内部以 `RefCell` / 显式串行区执行磁盘操作），避免多线程同时争用单个 `BlockDevice` 传输窗口与元数据状态；
- `File.materialize` 在同一串行点上读取快照，天然满足 [file.naidl](file:///home/fox/code/naos/idl/system/file.naidl#L126-L135) 要求的“并发写入/截断要么全部发生在快照之前，要么全部发生在快照之后”的线性化保证；
- 后续若出现多核高并发读瓶颈，可利用 `rust-fs-ext4` 本身支持 `&self` 并发读（内部 `RwLock`/写锁）的特性，为只读路径引入独立读传输窗口与工作线程池。

---

## 6. 多盘、多分区与动态挂载设计

当前 [`exfatd/src/service.rs`](../naos/src/usr/rust/exfatd/src/service.rs#L110-L248) 写死了“全机仅允许唯一 FAT32 分区并挂载到 `/`”，无法支持多块磁盘或同盘多分区。`ext4d` 从第一版起即按**多盘/多挂载点**模型设计，复用 NaOS 既有底层能力：

- [`BlockDeviceFactory.acquire(start_lba, block_count, flags)`](../idl/system/block_device_factory.naidl#L45-L58) 原生提供 **LBA 区间互斥租约**，同一块物理盘上的不同分区（如 p1 FAT32 + p2 ext4）可由不同 worker 安全并发持有；
- [`PciBlockDeviceCatalog`](../idl/system/pci_block_device_catalog.naidl) 枚举全机所有 PCI 块设备；
- [`Vfs.prepare_mount`](../idl/system/vfs.naidl#L113-L128) 与 `Vfs.unmount` 原生支持任意挂载点路径。

### 6.1 介质定位与启动参数（消除枚举顺序依赖）

`ext4d` 支持显式参数定位目标卷与挂载点，绝不依赖 PCI 扫描顺序猜测设备：

| 参数 | 说明 | 典型场景 |
| :--- | :--- | :--- |
| `--uuid <uuid>` | 扫描全部块设备及 MBR/GPT 分区，只读探测 offset 1024 处 superblock，精确匹配 `s_uuid`（**推荐默认**） | 多盘环境、跨重启稳定挂载 `/` 或 `/data` |
| `--label <label>` | 精确匹配 ext4 卷标 `s_volume_name`（若有多个同卷标卷则报错拒绝，防止歧义） | 人类可读数据盘（如 `NAOS_DATA`） |
| `--pci <seg:bus:dev.fn> --part <n\|raw>` | 按物理 PCI 槽位与分区号（或裸卷 `raw`）定位 | 固定拓扑测试与调试 |
| `--block-uri <uri>` | 直接连接指定 `BlockDeviceFactory` URI（不走 PCI 目录） | `ramdiskd` 或自定义块设备测试 |
| `--mount <path>` | 传给 `Vfs.prepare_mount` 的目标挂载路径（如 `/`、`/data`） | 多挂载点部署 |
| `--ro` | 强制只读挂载（申请 `READ_ONLY` LBA 租约且禁止写盘） | 只读卷、取证/恢复检查 |
| `--sync-mode <relaxed\|strict>` | JBD2 刷盘策略（默认 `relaxed`） | 性能与强一致场景切换 |
| `--service-uri <uri>` | 可选发布到 `ServiceDirectory` 的就绪 URI（如 `naos://service/fs/ext4/data`） | `initd` 依赖编排 |

### 6.2 进程模型：一挂载点一 `ext4d` 实例

坚持微内核故障隔离原则：**每个挂载点运行一个独立的 `ext4d` 进程**，而非单进程管理全机所有 ext4 卷：

- **故障隔离**：单个数据盘介质错误或 worker 异常不会影响根分区 `/` 及其他挂载点；
- **I/O 隔离**：每盘独享事件循环、`MemoryObject` 传输窗口与 Block Cache，互不阻塞；
- **卸载闭环**：执行 `Vfs.unmount(path)` -> `vfsd` 通知 `MountControl` 关闭 -> `ext4d` 清理空孤儿目录、调用 `fs.finish()` 刷盘写回 `EXT4_VALID_FS` -> 释放 LBA lease -> 进程正常退出。

### 6.3 静态多盘挂载与运行时动态 `mount` 演进

1. **静态多盘（M2/M3）**：在 `initd-config/services.toml` 中按需声明多个 `ext4d` 服务实例（传入各自的 `--uuid`/`--label` 与 `--mount`），由 `initd` 按依赖顺序拉起；根盘与数据盘完全解耦。
2. **运行时动态挂载（后续扩展）**：
   - 引入轻量特权挂载管理工具（如 `/bin/mount` 或 `mountd`），集中持有 `PciBlockDeviceCatalog` 与 `Vfs(vfs_mount)` 权限；
   - 支持两种能力交付模式：
     - **自发现模式**：协调者带 `--uuid`/`--mount` 拉起 `ext4d`；
     - **最小权限交接模式（推荐演进）**：协调者先按目标分区 `acquire` 单个 `BlockDevice` 租约，再仅将该 `BlockDevice` 能力转交给 `ext4d`，使 `ext4d` 无法枚举或触达系统中的其他磁盘。

---

## 7. 挂载拓扑、免 Root 镜像构建与渐进迁移路径

### 7.1 宿主机免 Root 构建 ext4 镜像与 `uid/gid` 处理

在 `util/disk.py` 中制作 ext4 系统根分区或数据盘镜像时，不能要求开发机使用 `sudo mount -o loop`，同时必须避免宿主机普通用户打包导致文件属主变成 `1000:1000`（这会在启用 `vfsd` 多用户 DAC 后破坏 `/bin`、`/etc` 等系统目录权限）：

- **主方案（推荐，已实测验证）**：由 Python 标准库 `tarfile` 将 staging 系统树打包为临时 tarball，在写入每个 `TarInfo` 时显式规范化 `uid = 0, gid = 0`（或按配置表为特定服务/目录指定 `uid/gid` 与权限位，保留符号链接与硬链接），随后直接调用：
  ```bash
  mkfs.ext4 -F -b 4096 -L NAOS_ROOT -U <fixed-or-gen-uuid> \
      -E root_owner=0:0 -d <rootfs.tar> <ext4.img>
  ```
- **兼容回退方案**：若宿主机 `mke2fs` 版本低于 `1.47.1`（不支持 `-d <tarball>`），自动回退到 `fakeroot mkfs.ext4 -F -b 4096 -E root_owner=0:0 -d <rootfs_dir> <ext4.img>`。
- 镜像生成后由 `util/disk.py` 可选执行 `e2fsck -fn` 自检，确保进入 QEMU 前镜像 100% 干净。

### 7.2 三阶段渐进迁移

1. **M1：宿主机完备验证（`ext4d` 库 + 契约测试）**
   - 在 `Cargo.toml` workspace 新增 `naos/src/usr/rust/ext4d`；
   - 通过 `cargo test --locked -p ext4d` 验证所有 POSIX 矩阵、open-but-unlinked、只读脏日志挂载、预读/刷盘统计与 `e2fsck -fn` 零错误。
2. **M2：NaOS 数据分区上线（`/data`）**
   - 在 `naos/src/usr/rust/CMakeLists.txt` 编译并安装 `ext4d`；
   - 在 QEMU 挂载第二块 VirtIO-blk（ext4 格式）或双分区盘 p2，通过 `ext4d --label NAOS_DATA --mount /data` 挂载；
   - 通过 `util/vcon.py` 在 QEMU 中验证创建文件、硬链接、软链接、`chmod`/`chown`、重启持久化与宿主机 `e2fsck -fn` 校验。
3. **M3：多用户 POSIX 根分区切换（`/`）**
   - 扩展 `util/disk.py`：支持生成 **p1（小 FAT32 引导分区，存放 GRUB/UEFI 内核与 initramfs）+ p2（ext4 根分区，存放完整系统树与真实 `uid`/`gid`/`mode`）** 的系统镜像；
   - 根分区由 `ext4d --uuid <root-uuid> --mount /` 承载，`exfatd` 退为按需挂载 FAT32 分区（如 `/boot` 或可移动介质）；
   - 配合 `authd` 实现跨重启持久化的多用户目录、`/etc/auth/*` 凭据库与可执行文件权限闭环。

---

## 8. 测试与验收标准

### 8.1 第一阶段：Linux 宿主机预检（`cargo test --locked -p ext4d`）

1. **POSIX 能力矩阵测试**：覆盖 `open`/`read`/`write`/`pread`/`pwrite`/`truncate`/`allocate`/`mkdir`/`rmdir`/`unlink`/`rename_at`/`link_at`/`symlink`/`readlink`/`chmod`/`chown`/`utimens`/`list`/`stat_node`/`sync`/`materialize`/`flock`。
2. **Linux 工具链互操作测试**：
   - 测试前由 `mkfs.ext4 -F`（默认特性）生成空白镜像；
   - 测试结束后由 `e2fsck -fn` 验证退出码为 `0`；
   - 覆盖 1 KiB 和 4 KiB 两种 block size。
3. **Open-but-Unlinked 专项测试**：打开文件 -> `unlink` -> 原路径 `ENOENT` -> 通过旧句柄继续写入与读取 -> `fstat` 确认 `st_nlink == 0` -> 关闭句柄 -> 验证磁盘空间回收且 `e2fsck -fn` 通过；额外模拟崩溃后重挂载，验证 `/.naos-orphan` 自动清理。
4. **只读与脏日志测试**：构造含未提交 JBD2 事务的脏镜像，以只读模式挂载并校验数据可见性，同时断言 `RamBlockDevice` 的写计数严格为 `0`。
5. **异常与边界测试**：损坏 superblock 拒绝挂载且不写盘；不支持的 `incompat` 位拒绝挂载；跨目录非空 `rmdir` 返回 `ENOTEMPTY`；目录硬链接返回 `EPERM`；写满镜像返回 `ENOSPC` 且不破坏已有文件。

### 8.2 第二阶段：NaOS 目标构建与 QEMU 验证

1. 使用固定 NaOS Rust 工具链完整构建系统镜像（`cmake --build build-debug -j`）。
2. 在 QEMU 后台启动后，通过 `util/vcon.py` 执行端到端冒烟：
   - 确认 `ext4d` 成功解析块设备、挂载并发布服务；
   - 在挂载点执行文件读写、`ln`、`ln -s`、`readlink`、`chmod`、`chown`、`mv`、`rm`；
   - 正常关机/重启后二次进入 QEMU 验证文件内容与权限位持久保留；
   - 宿主机对 QEMU 使用后的磁盘镜像运行 `e2fsck -fn` 确认 0 错误。

---

## 9. 风险与缓解措施

| 风险 | 影响 | 缓解措施 |
| :--- | :--- | :--- |
| `rust-fs-ext4` 版本迭代较快（目前 `0.10.0`），未来 API 可能有破坏性变更 | 升级依赖时需调整 `worker.rs` | 将对 `fs_ext4` 的调用严格隔离在 `worker.rs` / `block_adapter.rs` / `errno.rs` 内，并通过 `Cargo.lock` 锁定精确版本 |
| `/.naos-orphan` 隐藏目录在宿主机挂载时可见 | 仅在有打开未关闭的已删除文件时临时存在，影响极小 | 正常关闭句柄立即删除条目，正常卸载时若目录为空可删除或保留 `0o700` 权限；文档明确说明其用途 |
| 频繁元数据写入（如大量小文件）触发过多 JBD2 flush 导致 QEMU 性能偏慢 | 影响交互或构建测试速度 | 启用合理大小的 `BlockCache`，并将非 `fsync` 路径与显式 `sync` 区分清楚；用 `MountMetrics` 持续观测 `backend_flush_ops` 与延迟 |
| 与 `util/disk.py` / `util/run.py` 现有 FAT32 镜像流耦合 | 容易破坏既有引导测试 | M2 阶段先通过独立数据盘验证 `ext4d`，M3 阶段再增量引入双分区镜像选项，保持原 FAT32 路径向后兼容 |
