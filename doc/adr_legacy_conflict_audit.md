# NaOS ADR、遗留旧代码与冲突全面梳理报告

> **审计范围**：全仓 45+ 份 `doc/*.md`、`AGENTS.md`、`README.md`、`FEATURES.MD`、`idl/`（74 个协议）、`naos/src/kernel/`、`naos/includes/kernel/`、`naos/include/naos/`、`naos/src/usr/`、`naos/libc/mlibc/`、`util/`、`run/`、`tests/` 及 CMake/Cargo 配置。  
> **基准提交**：`a56a196`（含当前工作区未提交的图形子系统变更）。

---

## 一、高优先级：安全/功能缺陷与不完整迁移引发的冲突（P0 / P1）

> [!CAUTION]
> 以下问题不仅是文档滞后，而是已标记为 `Accepted（已实施）` 的 ADR 承诺与当前生产代码之间存在**安全边界击穿、运行时必然失败或关键保护失效**。

### 1.1 `authd` 权限隔离与密码学未达标（违反 `USERSPACE_USER_SUBSYSTEM_ADR`）
- **普通用户会话直接继承 `authd` 完整特权 `ServiceDirectory`**：[authd/src/service.rs](file:///home/fox/code/naos/naos/src/usr/rust/authd/src/service.rs#L513-L518) 直接 `_na_handle_duplicate` 复制自身 `ServiceDirectory` 传给非 root 用户会话，未调用 `ServiceDirectory.derive_view`（且 [initd-config/src/lib.rs](file:///home/fox/code/naos/naos/src/usr/rust/initd-config/src/lib.rs#L1123) 禁止非 early 服务开启 `derive_views`）。据 [services.toml](file:///home/fox/code/naos/naos/src/usr/rust/initd-config/services.toml#L374-L404)，这意味着普通用户会话拿到了 `AuthAdmin`、`PlatformPowerControl`、`NetAdmin`、`NetFirewall`、`LogAdmin`、`naos://kernel/log` 和 `SystemStatus`。
- **弱密码哈希与可预测盐值**：ADR 要求 Argon2id + 内核/熵源随机盐；实际 [authd/src/crypto.rs](file:///home/fox/code/naos/naos/src/usr/rust/authd/src/crypto.rs#L1-L114) 为 PBKDF2-HMAC-SHA256（10,000 次），[authd/src/service.rs](file:///home/fox/code/naos/naos/src/usr/rust/authd/src/service.rs#L72-L82) 的 `generate_salt()` 使用仅以 `monotonic_ticks()` 为种子的确定性 LCG。
- **未实现/绕过的 DAC 与管理接口**：
  - `AuthAdmin.update_user` 是空实现（[authd/src/service.rs](file:///home/fox/code/naos/naos/src/usr/rust/authd/src/service.rs#L392-L406) 忽略 `mask` 与 `spec` 直接返回 `OK`）。
  - `shmd`（[shmd/src/service.rs](file:///home/fox/code/naos/naos/src/usr/rust/shmd/src/service.rs#L195-L211)）与 `fifod`（[fifod/src/service.rs](file:///home/fox/code/naos/naos/src/usr/rust/fifod/src/service.rs#L160-L169)）在 `unlink` 时忽略调用者凭证（任意用户可删除他人对象）。
  - `vfsd`（[vfsd/src/server.rs](file:///home/fox/code/naos/naos/src/usr/rust/vfsd/src/server.rs#L728-L767)）只构造主 `uid/gid`，从未加载辅助组（supplementary groups）。
  - 缺少 `/run/user/<uid>`、`XDG_RUNTIME_DIR`、PTY `chown`、`udsd` `SO_PEERCRED`、VFS `RESOLVE_BENEATH`/`RESOLVE_NO_SYMLINKS`/`OPEN_EXEC`/`File.EXEC` 校验、`initd` 非 root 服务降权；`gettyd` 默认仍直接进 root `/bin/sh`（[gettyd/src/service.rs](file:///home/fox/code/naos/naos/src/usr/rust/gettyd/src/service.rs#L961) 需 `NAOS_GETTY_LOGIN=1` 才启 `/bin/login`）。

### 1.2 `logd` 与 `inputd` 最小权限在 `services.toml` 被放宽
- **日志管理面暴露给普通 shell**：[USERSPACE_LOGD_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_LOGD_ADR.md#L100) 要求普通 shell 只读查询，禁止管理操作与伪造服务日志；但 [services.toml](file:///home/fox/code/naos/naos/src/usr/rust/initd-config/services.toml#L143-L144)（`[session.namespace]`）、`:382-383`（`authd`）、`:528-529`（`gettyd`）同时授予了 `naos://system/log` 与 `naos://system/log/admin`，且未拆分 `naos://system/log/ingest`。
- **输入监控/管理面暴露给默认 shell**：[USERSPACE_INPUT_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_INPUT_ADR.md#L121-L128) 规定 `INPUT_RIGHT_MONITOR` 与 `InputAdmin` 仅限特权工具/驱动；但 [services.toml](file:///home/fox/code/naos/naos/src/usr/rust/initd-config/services.toml#L137-L138) 与 `:522-523` 给默认交互 shell 同时授予了 `input_monitor` 与 `input_admin`。

### 1.3 `exfatd` → `ext4d` 根盘迁移遗漏导致 OOM 保护失效与测试套件失效
- **`initd` 漏掉对现役根文件系统 `ext4d` 的 OOM 保护**：[initd/src/supervisor.rs](file:///home/fox/code/naos/naos/src/usr/rust/initd/src/supervisor.rs#L793-L814) 中 `is_protected_process_name()` 只把 `"rootfsd"` 映射到 `"exfatd"`，硬编码白名单里**没有 `"ext4d"`**，导致 [services.toml](file:///home/fox/code/naos/naos/src/usr/rust/initd-config/services.toml#L214-L216) 的 `oom_protect = true` 对 `ext4d` 实际无效。
- **3 个核心启动测试仍硬编码 `exfatd`/FAT32**：
  - [tests/boot_smoke.py](file:///home/fox/code/naos/tests/boot_smoke.py#L24) 硬编码 `"exfatd: INFO: mount committed mount="`（`ext4d` 实际输出 `"ext4d mounted target=..."`）。
  - [tests/root_boot_failure_smoke.py](file:///home/fox/code/naos/tests/root_boot_failure_smoke.py#L27-L85) 仍测试 `damaged-fat` 与停止 `"exfatd"`。
  - [tests/run_qemu_args_test.py](file:///home/fox/code/naos/tests/run_qemu_args_test.py#L98-L262) 仍断言 `exfatd` 为默认 `rootfsd` 且 `mkfat`/`fat32` 为默认。
- **`ext4d` 未按 ADR 调用 JBD2 恢复挂载**：[USERSPACE_EXT4_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_EXT4_ADR.md#L184) 承诺读写挂载调用 `Filesystem::mount_recovering`，实际 [ext4d/src/worker.rs](file:///home/fox/code/naos/naos/src/usr/rust/ext4d/src/worker.rs#L151-L163) 统一调用 `mount_with_cache`；规划的 `journal_ro.rs`、`orphan_unlink.rs` 未落地。

### 1.4 VirtIO-GPU 2D 扫描输出 DMA 超过内核 IOMMU 上限 & 缺少 Q35 `_CRS`
- **300 页 > 240 页上限**：[virtio_gpu.rs](file:///home/fox/code/naos/naos/src/usr/rust/pcied/src/virtio_gpu.rs#L888-L900) 按每页 4 KiB 映射完整 32bpp 扫描输出，即使最小预设分辨率 `640×480` 也需 **300 页**（`1024×768` 需 768 页），超过内核 [dma_mapping_ledger.hpp](file:///home/fox/code/naos/naos/includes/kernel/pci/dma_mapping_ledger.hpp#L218) 的 `max_dma_mappings_per_domain = 240`（960 KiB 上限）。
- **缺少 Q35 SSDT `_CRS` 与固定 PCI 槽位**：[run/cfg/qemu_virtio_root.asl](file:///home/fox/code/naos/run/cfg/qemu_virtio_root.asl#L1-L178) 仅声明了 `02.0`–`06.0`，[util/run.py](file:///home/fox/code/naos/util/run.py#L358-L361) 挂载 `virtio-vga`/`virtio-gpu-pci` 时未绑定槽位也未补 `_CRS`，在 Q35 fail-closed IOMMU 下 `open_bar` 会拒绝。
- **`displayd` 无法在纯 headless `virtio-gpu-pci` 下启动**：[services.toml](file:///home/fox/code/naos/naos/src/usr/rust/initd-config/services.toml#L307) 设定 `when_present = ["naos://service/framebuffer"]`。

### 1.5 其他已确认运行时功能/ABI 缺陷
- **`naos-obs` Live `perf top` 必返 `ESTALE`**：[naos_live.rs](file:///home/fox/code/naos/naos/src/usr/rust/naos-obs/src/naos_live.rs#L1111-L1123) 调用 `Process.open_profile` 时硬编码 `exec_generation: 0, mapping_generation: 0`（未先 `snapshot_images`），会被内核 [invocation_observation.cc](file:///home/fox/code/naos/naos/src/kernel/ipc/invocation_observation.cc#L1835-L1841) 直接拒为 `ESTALE`；且 [naos_live.rs](file:///home/fox/code/naos/naos/src/usr/rust/naos-obs/src/naos_live.rs#L880-L888) 未接入 `naos-symbols`，仅打印十六进制地址。
- **Rust 可执行文件丢弃了 `.note.gnu.build-id`**：[USERSPACE_DYNAMIC_LINKER_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_DYNAMIC_LINKER_ADR.md#L196) 承诺保留 Build ID，但 [naos/src/usr/rust/link.ld](file:///home/fox/code/naos/naos/src/usr/rust/link.ld#L143-L147) 在 `/DISCARD/` 中写死了 `*(.note .note.*)`，把 `--build-id=sha1` 裁掉了。
- **`timesyncd` 未真正同步内核墙钟**：[timesyncd/src/main.rs](file:///home/fox/code/naos/naos/src/usr/rust/timesyncd/src/main.rs#L78) 调用 `RtcClock.set_time`，但 [vdevd/src/rtc.rs](file:///home/fox/code/naos/naos/src/usr/rust/vdevd/src/rtc.rs#L102-L130) 只修改进程内内存结构，既不写硬件 RTC 也不更新内核 `CLOCK_REALTIME`（TLS 证书时间校验实际拿不到新时间）。
- **`netd` 多网卡路由未接通**：[netd/src/core.rs](file:///home/fox/code/naos/naos/src/usr/rust/netd/src/core.rs#L620) 定义了 `extra_eths` / `attach_extra_eth`，全仓零调用方；[netd/src/service.rs](file:///home/fox/code/naos/naos/src/usr/rust/netd/src/service.rs#L33) 硬编码单口 `naos://system/pci/net`。
- **`constant_tsc` / `nostop_tsc` 未拆分**：[TICKLESS_CLOCK_ADR.md](file:///home/fox/code/naos/doc/TICKLESS_CLOCK_ADR.md#L439) R6.3 要求拆分两个特性位，但 [cpu_info.cc](file:///home/fox/code/naos/naos/src/kernel/arch/cpu_info.cc#L457-L460) 仍查询同一个 bit（`0x80000007 EDX[8]`），且 L405-407 重复打印 `constant_tsc`。
- **`vfsd` 内存压力回调为空实现**：[vfsd/src/service.rs](file:///home/fox/code/naos/naos/src/usr/rust/vfsd/src/service.rs#L390-L394) 仅打印日志未释放缓存（`exfatd`/`ext4d` 已调 `trim_caches`）。
- **`KERNEL_FOUNDATION_PERFORMANCE_ADR` O(1) 日志索引未实现**：[log.cc](file:///home/fox/code/naos/naos/src/kernel/log.cc#L868-L877)、`:1453-1461`、`:1547-1555` 仍线性扫描 789 槽（512 KiB ring 后开销放大 16 倍）。

---

## 二、ADR 之间与 ADR vs 代码的架构冲突

| 冲突主题 | 涉及文档 | 冲突与现实状态详情 |
| --- | --- | --- |
| **默认根文件系统（FAT32 vs 单分区 ext4 vs 双分区）** | [INITRAMFS_BOOT_ADR.md](file:///home/fox/code/naos/doc/INITRAMFS_BOOT_ADR.md)、[USERSPACE_FILESYSTEM_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_FILESYSTEM_ADR.md)、[VFS_BLOCK_DEVICE_ADR.md](file:///home/fox/code/naos/doc/VFS_BLOCK_DEVICE_ADR.md)、[USERSPACE_EXT4_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_EXT4_ADR.md)、[ARCHITECTURE.md](file:///home/fox/code/naos/doc/ARCHITECTURE.md)、[AGENTS.md](file:///home/fox/code/naos/AGENTS.md) | **实际**：单分区 MBR `type=83` ext4 + `ext4d` 为 `rootfsd`（[grub.cfg](file:///home/fox/code/naos/run/iso/boot/grub/grub.cfg#L16)、[util/run.py](file:///home/fox/code/naos/util/run.py#L44)、[util/disk.py](file:///home/fox/code/naos/util/disk.py#L431) 用 `debugfs -w` 填充）。**冲突**：`USERSPACE_EXT4_ADR`（仍标 `Proposed`）把“不替换引导分区”列为 Non-Goal 并设计了 p1 FAT32 + p2 ext4 双分区与 `mkfs.ext4 -d`；`INITRAMFS_BOOT_ADR`/`ARCHITECTURE.md`/`AGENTS.md` 仍写死 FAT32 + `exfatd`；`VFS_BLOCK_DEVICE_ADR` r9 仍声称根盘使用 `ramdiskd`。 |
| **日志体系三方冲突** | [ADR_KERNEL_LOG.md](file:///home/fox/code/naos/doc/ADR_KERNEL_LOG.md) vs [KERNEL_LOG_DMESG_PRD.md](file:///home/fox/code/naos/doc/KERNEL_LOG_DMESG_PRD.md) + [USERSPACE_LOGD_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_LOGD_ADR.md) | `ADR_KERNEL_LOG` 仍规定内核 `klog_dmesg` worker 写 `/var/log/dmesg`、ring 默认 32 KiB、不做用户态日志服务；现已被 `KernelLog`（默认 512 KiB）+ `/bin/dmesg` + `/bin/sys/logd` 取代，但旧 ADR 未标注取代关系。 |
| **输入协议 `InputEventSource` 幽灵残留 & USB 注册分歧** | [PTY_ADR.md](file:///home/fox/code/naos/doc/PTY_ADR.md)、[TTY_PTY_USERSPACE_ADR.md](file:///home/fox/code/naos/doc/TTY_PTY_USERSPACE_ADR.md)、[USERSPACE_VIRTIO_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_VIRTIO_ADR.md)、[USERSPACE_INPUT_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_INPUT_ADR.md)、[USERSPACE_XHCI_USB_HID_PRD.md](file:///home/fox/code/naos/doc/USERSPACE_XHCI_USB_HID_PRD.md) | 前 3 份 ADR 与 `ARCHITECTURE.md:194` 仍描述已删除的 `InputEventSource`（及旧 `/dev/fb0`、`naos://service/console`）。此外 `XHCI_USB_HID_PRD` 拟新增 `naos://system/usb/input` 让 `inputd` 轮询，直接冲突 `USERSPACE_INPUT_ADR` 已设计的 `InputAdmin.register_device` 动态注册契约。`USERSPACE_INPUT_ADR` §6 IDL 签名（`open_stream`、`vector<>`）也与实际拆分的 `open_channel_stream`/`open_ring_stream`/`open_monitor_session` + 定长数组不符。 |
| **内核性能 ADR 落后于分配器与 SMP ADR** | [KERNEL_FOUNDATION_PERFORMANCE_ADR.md](file:///home/fox/code/naos/doc/KERNEL_FOUNDATION_PERFORMANCE_ADR.md) vs [KERNEL_MEMORY_ALLOCATOR_ADR.md](file:///home/fox/code/naos/doc/KERNEL_MEMORY_ALLOCATOR_ADR.md) & [SMP_SCHEDULER_LOAD_BALANCING_ADR.md](file:///home/fox/code/naos/doc/SMP_SCHEDULER_LOAD_BALANCING_ADR.md) | 前者仍把 `KernelCommonAllocatorV`/`MemoryAllocatorV` 当现状并要求保留 `vmalloc` `Allocator` 包装、称“自动迁移当前关闭”；后两份 ADR 已做 Clean Break 删除旧分配器、禁止 `vmalloc` 包装，并开启了自动迁移与 Ticket Spinlock / `invlpg` / per-CPU slab。 |
| **`VFS_BLOCK_DEVICE_ADR` 内部自相矛盾** | [VFS_BLOCK_DEVICE_ADR.md](file:///home/fox/code/naos/doc/VFS_BLOCK_DEVICE_ADR.md) | 同文档 §1/§6/§10 声明 `BlockDevice` 为内核 `KernelView`，§4/§5 声明为用户态 `ClientEnd`（实际全为用户态）；r4 写 C++ server 先行、r5 改 Rust server 但 §6.3/§10 仍留 C++ 测试要求；§6.2 `prepare_mount` `@id(1)` 仍写 `namespace_binding`（实际已 `reserved`），且 IDL 已新增 metrics/list_mounts/readv 等方法。 |
| **图形 ADR 内部架构自相矛盾** | [USERSPACE_GRAPHICS_SUBSYSTEM_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_GRAPHICS_SUBSYSTEM_ADR.md) | 正文 §4.3 写独立 crate `virtio-gpud`（`/bin/drive/virtio-gpud`）、统一 `naos://system/display/device`、抽离 `naos-keymap`；实际摘要与代码均把 GPU 驱动合在 `pcied/src/virtio_gpu.rs`（`virtioiod`），`displayd` 直连 `naos://system/pci/gpu` 与 `naos://service/framebuffer`，且无 `naos-keymap`；同时 L243 声称最大 scope 为 82（实际已用到 86）。 |
| **`ET_EXEC` / 静态 ELF 禁令冲突** | [USERSPACE_DYNAMIC_LINKER_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_DYNAMIC_LINKER_ADR.md) vs [USERSPACE_PERF_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_PERF_ADR.md)、[USERSPACE_EBPF_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_EBPF_ADR.md)、[PROCESS_OBSERVATION_ADR.md](file:///home/fox/code/naos/doc/PROCESS_OBSERVATION_ADR.md)、[RUST_NATIVE_USERLAND_ADR.md](file:///home/fox/code/naos/doc/RUST_NATIVE_USERLAND_ADR.md) | 动态链接器 ADR 与内核 [elf.cc](file:///home/fox/code/naos/naos/src/kernel/task/binary_handle/elf.cc#L95) 强制仅支持 `ET_DYN`；其余 4 份文档仍多处描述静态 `ET_EXEC` 目标。 |
| **`LINUX_SUBSYSTEM_PRD`（Draft）与现行 ADR 冲突** | [LINUX_SUBSYSTEM_PRD.md](file:///home/fox/code/naos/doc/LINUX_SUBSYSTEM_PRD.md) vs [USERSPACE_DYNAMIC_LINKER_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_DYNAMIC_LINKER_ADR.md) & [RUST_NATIVE_TLS_ADR.md](file:///home/fox/code/naos/doc/RUST_NATIVE_TLS_ADR.md) | ① L383 误写原生 `PT_INTERP` 为 `/lib/ld-naos.so`（实际为 **`/bin/ld-naos`**）；② 要求解析 `PT_INTERP`/静态 `ET_EXEC`/假设原生静态 ELF 含 `NT_NAOS_*`（而 Rust `link.ld` 丢弃了 `.note*`）；③ `allow_rwx` 打破全仓严格 W^X 原则；④ `OPAQUE_TLS` 需修订 TLS ADR。 |
| **IPC / MemoryObject 契约冲突** | [SPECIAL_DEVICES_AND_IPC_ADR.md](file:///home/fox/code/naos/doc/SPECIAL_DEVICES_AND_IPC_ADR.md) vs [OBJECT_CALL_ADR.md](file:///home/fox/code/naos/doc/OBJECT_CALL_ADR.md) & [MEMORY_OBJECT_SHARING_ADR.md](file:///home/fox/code/naos/doc/MEMORY_OBJECT_SHARING_ADR.md) | ① `SPECIAL_DEVICES_AND_IPC_ADR:125` 引用不存在且被 `OBJECT_CALL_ADR:70,290` 禁止的 `NA_HANDLE_FLAG_CLOEXEC`；② `MEMORY_OBJECT_SHARING_ADR:130,145` 断言无 resize 且上限 16 MiB，实际已有 `NA_SYSCALL_MEMORY_RESIZE = 63` 且上限为 64 MiB；③ `OBJECT_CALL_ADR:887` 写 syscall `1..44`，`SPECIAL_DEVICES:116` 写 `54`，实际 `NA_SYSCALL_COUNT = 65`。 |
| **Rust `std` 能力矩阵 & `panic=unwind` 漂移** | [RUST_NATIVE_USERLAND_ADR.md](file:///home/fox/code/naos/doc/RUST_NATIVE_USERLAND_ADR.md) vs [RUST_USERSPACE_ECOSYSTEM_PRD.md](file:///home/fox/code/naos/doc/RUST_USERSPACE_ECOSYSTEM_PRD.md) | 前者仍把 `std::fs`/`std::net`/`Command`/`unwind` 记为不支持并规划不同的 `std::os::naos::process` API；后者 Phase 1–3 已在 `rust-naos` 落地，但 CMake 仍用外部 JSON target + `-Z build-std=std,panic_abort` 且根 `Cargo.toml:74,77` 强制 `panic = "abort"`，导致正常构建中 unwind smoke 被条件编译跳过。 |
| **Coreutils / BusyBox / 观测工具归属冲突** | [USERSPACE_COREUTILS_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_COREUTILS_ADR.md) & [KERNEL_SYSTEM_METRICS_ADR.md](file:///home/fox/code/naos/doc/KERNEL_SYSTEM_METRICS_ADR.md) | `COREUTILS_ADR` 内部自相矛盾是否引入 `NAOS_COREUTILS_PROVIDER`（实际不存在），且 BusyBox 命令数（写 7 实 11）、coreutils 扩展列表（写 `sort/mktemp/sync/uname/dd` 实缺，实有 `du`）、`lto`/`strip` 参数均不符；`KERNEL_SYSTEM_METRICS_ADR` 误称 `ps`/`free` 来自 BusyBox（实际是 `naos/src/usr/bin/{ps,free}.cc` 独立 C++ 工具）。 |
| **ACPI/PCI/VirtIO/NVMe/Auth/Net URI 与版本号漂移** | [USERSPACE_ACPI_PCI_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_ACPI_PCI_ADR.md)、[USERSPACE_NVME_STORAGE_PRD.md](file:///home/fox/code/naos/doc/USERSPACE_NVME_STORAGE_PRD.md)、[USERSPACE_INITD_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_INITD_ADR.md)、[USERSPACE_USER_SUBSYSTEM_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_USER_SUBSYSTEM_ADR.md)、[USERSPACE_NETWORK_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_NETWORK_ADR.md)、[USERSPACE_NETWORK_CLIENTS_AND_GOVERNANCE_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_NETWORK_CLIENTS_AND_GOVERNANCE_ADR.md)、[USERSPACE_SSHD_PRD.md](file:///home/fox/code/naos/doc/USERSPACE_SSHD_PRD.md) | ① `ACPI_PCI_ADR` 仍标 `In Progress`、称 G2 未钉 submodule（已钉）、称 `pcied` 只管 virtio-blk（现管 6 类）；② `NVME_PRD:8` & `ARCHITECTURE.md` 混淆 `naos://service/pci/block-device-factory`（私有）与 `naos://system/pci/block-device-catalog`（公共）；③ `INITD_ADR:21` 写 `naos://service/boot/configset`（实为 `.../module/configset`）；④ `USER_SUBSYSTEM_ADR` 写 `@scope(73..75)`（实为 `80..82`）与 `naos://service/entropy`（实为 `naos://system/dev/urandom`）；⑤ `NETWORK_ADR` 内部同时写 `/tmp/resolv.conf` 与 `/run/resolv.conf`、`eventfd` 与 `raw_channel`；⑥ `NETWORK_CLIENTS_ADR` 误写 `russh 0.67.1`（实为 `0.51.1`）与 `ureq`/`hyper`（实为手写 `curl`）；⑦ `SSHD_PRD` 写用 `fifod`，实际直调内核 `_na_pipe_create`；⑧ `TICKLESS_CLOCK_ADR:275` 写 `nohz-stats` 默认 10s（实际默认 `0` 关闭）。 |

---

## 三、遗留旧代码与死代码清单

### 3.1 内核已编译但无调用/死逻辑（因 `naos/src/kernel/CMakeLists.txt` 使用 `GLOB_RECURSE` 全部编入内核）
1. **SysV 风格 `msg_queue` 子系统（315 行，启动时仍在堆上分配）**：[mm/msg_queue.cc](file:///home/fox/code/naos/naos/src/kernel/mm/msg_queue.cc)、[mm/msg_queue.hpp](file:///home/fox/code/naos/naos/includes/kernel/mm/msg_queue.hpp) 被 [arch_runtime.cc](file:///home/fox/code/naos/naos/src/kernel/arch/arch_runtime.cc#L31) 调用 `msg_queue_init()` 初始化哈希表与 ID 分配器，但所有读写/创建/关闭函数全仓**零调用方**。
2. **旧内核 I/O 请求链与 `dev::device`/`dev::driver` 骨架**：[io/io_manager.cc](file:///home/fox/code/naos/naos/src/kernel/io/io_manager.cc)（`send_io_request` 零调用方）、[dev/device.cc](file:///home/fox/code/naos/naos/src/kernel/dev/device.cc)、[dev/driver.cc](file:///home/fox/code/naos/naos/src/kernel/dev/driver.cc)（`driver_map` 只分配不插入、`remove_driver` 空函数），仅被 [8042.cc](file:///home/fox/code/naos/naos/src/kernel/arch/dev/serial/8042.cc#L219) 挂载并保留不可达的 `on_io_request`/`io_list` 循环。
3. **死内核软件光标与空 `input_task`**：[cursor.cc](file:///home/fox/code/naos/naos/src/kernel/common/cursor/cursor.cc)（零调用方）、[input_task.cc](file:///home/fox/code/naos/naos/src/kernel/task/builtin/input_task.cc#L1-L6)（空 `main` 函数，仅被 [idle_task.cc](file:///home/fox/code/naos/naos/src/kernel/task/builtin/idle_task.cc#L19) 无效 `#include`）。
4. **死非 loader 进程启动路径（pre-`ld-naos` 时代）**：全仓 4 处 `create_process` 全部传 `interpreter_first`，导致 [task.cc](file:///home/fox/code/naos/naos/src/kernel/task.cc#L1328-L1400) 的 `before_run_process()`（含弱 `_rdtsc()` `AT_RANDOM`）与 [task.cc](file:///home/fox/code/naos/naos/src/kernel/task.cc#L1759-L1762) `else` 分支及 [elf.cc](file:///home/fox/code/naos/naos/src/kernel/task/binary_handle/elf.cc#L131) 非 `et_dyn`/`loader_stack==false` 分支全部不可达。
5. **死内核 `dmesg` sink 槽**：[log.cc](file:///home/fox/code/naos/naos/src/kernel/log.cc#L35) 保留 `sink_id::dmesg` 及 ~2.5 KiB 静态 `workers[]` 槽位，`start_workers()` 显式跳过且 `write_sink` 恒返 `false`。
6. **死 `use_stand_terminal` 分支与启动 VGA 彩条测试**：[terminal.cc](file:///home/fox/code/naos/naos/src/kernel/terminal.cc#L30) `use_stand_terminal` 恒为 `false`；[vga.cc](file:///home/fox/code/naos/naos/src/kernel/arch/video/vga/vga.cc#L46-L57) 每次启动仍执行 `VGA Test Begin/End`。
7. **零调用旧系统调用与内核辅助**：`brk`/`sbrk`（[syscall/mm.cc](file:///home/fox/code/naos/naos/src/kernel/syscall/mm.cc#L1-L39)，`NA_SYSCALL_BRK=15`/`SBRK=16`）、[framebuffer_io.cc](file:///home/fox/code/naos/naos/src/kernel/framebuffer_io.cc#L9) `write_bytes`（仅单测）、[clock.cc](file:///home/fox/code/naos/naos/src/kernel/clock.cc#L58-L64) `to_time()`。

### 3.2 孤儿头文件、废弃 ABI 空洞与半改名残留
- **已删除 syscall 的编号空洞**：[naos/include/naos/abi.h](file:///home/fox/code/naos/naos/include/naos/abi.h#L994) 保留 `NA_SYSCALL_TTY_CONTROL_ACQUIRE = 37`（内核无注册，违反 `OBJECT_CALL_ADR:940,1172`），且 [tests/phase0_abi_test.cc](file:///home/fox/code/naos/tests/phase0_abi_test.cc#L17-L64) 仅校验到 `46`、漏检 `47..64`。
- **死 ABI 结构体与旧头文件**：
  - `na_process_load_result_v1_t`（[abi.h](file:///home/fox/code/naos/naos/include/naos/abi.h#L58-L72)，零运行时引用）
  - [naos/include/naos/framebuffer.h](file:///home/fox/code/naos/naos/include/naos/framebuffer.h)（仅测试包含）
  - [naos/includes/kernel/access_context.hpp](file:///home/fox/code/naos/naos/includes/kernel/access_context.hpp)、[naos/includes/kernel/dev/tty/termios.hpp](file:///home/fox/code/naos/naos/includes/kernel/dev/tty/termios.hpp)（零包含）
  - [naos/includes/kernel/ipc/invocation_deadline.hpp](file:///home/fox/code/naos/naos/includes/kernel/ipc/invocation_deadline.hpp)（仅测试包含，逻辑已迁入 `libipc`）
  - [naos/includes/kernel/mm/new.hpp](file:///home/fox/code/naos/naos/includes/kernel/mm/new.hpp#L20-L27) `BootstrapNew`、[memory.hpp](file:///home/fox/code/naos/naos/includes/kernel/mm/memory.hpp#L13) `max_memory_range_support = 32`（`kasan.cc` 仍在用）、[scheduler.hpp](file:///home/fox/code/naos/naos/includes/kernel/scheduler.hpp#L8) `thread_list_t`。
- **已删除协议的半改名残留**：
  - [input_event_source.hpp](file:///home/fox/code/naos/naos/includes/kernel/input_event_source.hpp) / `.cc`、`kobject::type_e::input_event_source`（[kobject.hpp](file:///home/fox/code/naos/naos/includes/kernel/kobject.hpp#L67)）、[task.cc](file:///home/fox/code/naos/naos/src/kernel/task.cc#L979) 实为 `ps2_input_device`（`InputDevice`）；[servicekit/src/server.rs](file:///home/fox/code/naos/naos/src/usr/rust/servicekit/src/server.rs#L1246) 注释仍提 `InputEventSource.subscribe`。
  - `NAOS_SERVICE_BOOT_ROOT_IMAGE`（[service_directory.hpp](file:///home/fox/code/naos/naos/include/naos/service_directory.hpp#L28)、[servicekit/src/uri.rs](file:///home/fox/code/naos/naos/src/usr/rust/servicekit/src/uri.rs#L22)）内核已不再发布，仅 `ramdiskd` 残留读取。

### 3.3 用户态、`mlibc` 与构建系统遗留
- **`mlibc` 未拆除的 5 处 Phase-4 内核 VFS 兼容回退**（[generic.cpp](file:///home/fox/code/naos/naos/libc/mlibc/sysdeps/naos/generic/generic.cpp)）：L1158-1160 & L6314-6316（fork/spawn `DUPLICATE` 回退）、L8795-8798（`MAP_PRIVATE` 回退）、L9534-9539 & L9588-9593（`renameat`/`linkat` `EXDEV` 捷径）、L9676（目录 `fsync` 回退）、L9989（`open+stat` 回退）。
- **`naos-runtime` 过渡期 `ThreadLocal<T>` 仍对外导出并用于生产**：[RUST_NATIVE_TLS_ADR.md](file:///home/fox/code/naos/doc/RUST_NATIVE_TLS_ADR.md#L112-L113) 要求降级/移除，但 [naos-runtime/src/lib.rs](file:///home/fox/code/naos/naos/src/usr/rust/naos-runtime/src/lib.rs#L44) 仍公开导出且 [mimalloc.rs](file:///home/fox/code/naos/naos/src/usr/rust/naos-runtime/src/mimalloc.rs#L22-L24) 在生产堆配额中使用。
- **`consoled/key_input.hpp` 未删除**：[USERSPACE_INPUT_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_INPUT_ADR.md#L71) 要求删除并统一到 `naos-keymap`，但 [consoled/key_input.hpp](file:///home/fox/code/naos/naos/src/usr/consoled/key_input.hpp) 仍维护 346 行 C++ 键盘映射副本。
- **冗余构建与依赖漏洞**：
  - `vfsd` 生产入口（[vfsd/src/service.rs](file:///home/fox/code/naos/naos/src/usr/rust/vfsd/src/service.rs#L50)）仍实例化内嵌 `RamFs`（1986 行 `backend.rs`）。
  - `ramdiskd` 仍编入默认 `ALL` 并安装到 `bin/system/ramdiskd`（[rust/CMakeLists.txt](file:///home/fox/code/naos/naos/src/usr/rust/CMakeLists.txt#L683-L686)），实际启动已不使用。
  - `make-kernel-symbol`（[kernel/CMakeLists.txt](file:///home/fox/code/naos/naos/src/kernel/CMakeLists.txt#L159-L164)）仍默认生成无人读取的 `/data/ksybs`。
  - `make-rfs-symbol`（[usr/CMakeLists.txt](file:///home/fox/code/naos/naos/src/usr/CMakeLists.txt#L18-L39)）依赖表漏掉 `ext4d`、`virtioiod`、`netd`、`authd`、`inputd`、`displayd`、`logd`、`sshd` 等 20+ 新 Rust 目标，却仍依赖 `exfatd`。
  - 根 [CMakeLists.txt](file:///home/fox/code/naos/CMakeLists.txt#L123-L168) 存在 4 个未引用死变量（`LINKER_X86`、`ASM_X86`、`CXX_X86`、`UEFI_BASE_INCLUDES`）。
  - [naos-idl/build.rs](file:///home/fox/code/naos/naos/src/usr/rust/naos-idl/build.rs#L64-L85) 漏监听 `idl/system/fragments/`（修改 fragment 不会触发重编译）；[naos/CMakeLists.txt](file:///home/fox/code/naos/naos/CMakeLists.txt#L65) 注释错误声称 Rust 不发现 `idl/internal`。
  - `pcied/src/virtio_console.rs:8` 仍消费旧单游标 `naos://kernel/log/stream`；`services.toml:562` 给 `sshd` 保留无用的 `naos://system/fifo` 授权；`busybox.config:57` 编译了未链接的 `CONFIG_PS=y` 及约 20 个已被 coreutils 替代的命令；`naos-obs/Cargo.toml:8` 声明了未使用的 `naos-symbols` 依赖；`naos-sys/src/syscalls.S` 与 `mlibc` syscall stub 仍缺 `.cfi_*`、`busybox-build.cmake` 仍带 `-fno-asynchronous-unwind-tables`。

### 3.4 空遗留目录与源码树污染（未入库但滞留工作区）
- **16+ 个空遗留目录**：`naos/{src,includes}/kernel/{fs/{vfs,ramfs,rootfs,pipefs},block,module}`、`naos/src/kernel/dev/tty`、`naos/includes/kernel/clock`、`naos/src/module`、`naos/src/usr/mlibc-tls-smoke`、`naos/libipc/host`、`src/usr/rust`、`work`。
- **源码树内滞留旧构建/仿真产物**：
  - `naos/src/usr/rust/build-acpi-pci/`（**447 MiB**）与 `naos/src/usr/rust/target/`（**304 MiB**）
  - `run/` 内违背 `AGENTS.md` 滞留的 2026-08 产物（**~118 MiB**：`run/image/{disk.img,naos.iso}`、`run/iso/{kernel,naos-exfatd,naos-ramdiskd,naos-vfsd,rfsimg}`、8 个日志与 `boot.lock`）
  - `naos/libc/mlibc/build/naos/generated/system/InputEventSource*`（旧生成残留）
  - 2 个停留在旧提交 `afb45ab` 的 `.agents/worktrees/*`、`tmp_work*.md`、`util/ksybs_cache.log`。

---

## 四、文档治理与 IDL 注册表清单

### 4.1 已完成但未按 `AGENTS.md` 转为 ADR 的 PRD（3 份）
1. [doc/KERNEL_LOG_DMESG_PRD.md](file:///home/fox/code/naos/doc/KERNEL_LOG_DMESG_PRD.md)（已于 `db12eb5` 落地 `KernelLog` + `/bin/dmesg`）→ 同步更新 `USERSPACE_LOGD_ADR.md:6,29` 引用。
2. [doc/USERSPACE_SSHD_PRD.md](file:///home/fox/code/naos/doc/USERSPACE_SSHD_PRD.md)（已于 `9928e11` 落地 `sshd` Phase 1–3）→ 同步更新 `RUST_USERSPACE_ECOSYSTEM_PRD.md`、`USERSPACE_NETWORK_CLIENTS_AND_GOVERNANCE_ADR.md` 引用。
3. [doc/RUST_USERSPACE_ECOSYSTEM_PRD.md](file:///home/fox/code/naos/doc/RUST_USERSPACE_ECOSYSTEM_PRD.md)（Phase 1–3 已于 `7f2da0d` 落地，需明确 Phase 4 剩余项与 CMake/Cargo unwind 切换）→ 同步更新 `USERSPACE_GRAPHICS_SUBSYSTEM_ADR.md`、`USERSPACE_NETWORK_CLIENTS_AND_GOVERNANCE_ADR.md` 引用。

*(另 3 份 PRD 确为未实现：`USERSPACE_NVME_STORAGE_PRD.md`、`USERSPACE_XHCI_USB_HID_PRD.md`、`LINUX_SUBSYSTEM_PRD.md`。)*

### 4.2 状态字段失真或未完成 PRD→ADR 清理的 ADR（9 份）
- 仍标 `Proposed` 但已实现：[USERSPACE_EXT4_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_EXT4_ADR.md)、[SPECIAL_DEVICES_AND_IPC_ADR.md](file:///home/fox/code/naos/doc/SPECIAL_DEVICES_AND_IPC_ADR.md)、[PROCESS_OBSERVATION_ADR.md](file:///home/fox/code/naos/doc/PROCESS_OBSERVATION_ADR.md)、[USERSPACE_PERF_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_PERF_ADR.md)（且 unwinder 已改用 `gimli` 而非 `framehop`/`addr2line`）、[USERSPACE_EBPF_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_EBPF_ADR.md)。
- 仍标 `In Progress` / `实施中` / 缺失状态：[USERSPACE_ACPI_PCI_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_ACPI_PCI_ADR.md)、[OBJECT_CALL_ADR.md](file:///home/fox/code/naos/doc/OBJECT_CALL_ADR.md)、[USERSPACE_DLOPEN_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_DLOPEN_ADR.md)。
- 已转 ADR 但正文残留 `本 PRD` / `产品需求（PRD）`：[USERSPACE_GRAPHICS_SUBSYSTEM_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_GRAPHICS_SUBSYSTEM_ADR.md)、[USERSPACE_NETWORK_CLIENTS_AND_GOVERNANCE_ADR.md](file:///home/fox/code/naos/doc/USERSPACE_NETWORK_CLIENTS_AND_GOVERNANCE_ADR.md)。
- 重叠/历史计划文档：[PTY_ADR.md](file:///home/fox/code/naos/doc/PTY_ADR.md) 与 [TTY_PTY_USERSPACE_ADR.md](file:///home/fox/code/naos/doc/TTY_PTY_USERSPACE_ADR.md) 高度重复；[TICKLESS_CLOCK_ADR.md](file:///home/fox/code/naos/doc/TICKLESS_CLOCK_ADR.md)、[TICKLESS_CLOCK_DESIGN.md](file:///home/fox/code/naos/doc/TICKLESS_CLOCK_DESIGN.md)、[ARCHITECTURE.md](file:///home/fox/code/naos/doc/ARCHITECTURE.md#L288-L369) 三处重复；[MEMORY_OBJECT_SEAL_PLAN.md](file:///home/fox/code/naos/doc/MEMORY_OBJECT_SEAL_PLAN.md) 已完成未并入 `MEMORY_OBJECT_SHARING_ADR`；[OBSERVATION_TOOLS.md](file:///home/fox/code/naos/doc/OBSERVATION_TOOLS.md#L23) 仍称未接入内核采样。

### 4.3 断链、不可移植链接与基础文档失同步
- **5 处相对断链**：`KERNEL_MEMORY_ALLOCATOR_ADR.md:21`（`zone_bootstrap.cc`）、`USERSPACE_ACPI_PCI_ADR.md:453,1804,1824`（2 个 QEMU patch）、`USERSPACE_PERF_ADR.md:110`（`naos_image_mapping.rs`）、`USERSPACE_VIRTIO_ADR.md:67`（已删 `input_event_source.naidl`）。
- **69 处硬编码本机路径 `file:///home/fox/code/naos/...`**（分布于 10 份文档，主要在 `TICKLESS_CLOCK_ADR.md` 23 处、`LINUX_SUBSYSTEM_PRD.md` 21 处、`USERSPACE_NVME_STORAGE_PRD.md` 8 处、`USERSPACE_NETWORK_CLIENTS_AND_GOVERNANCE_ADR.md` 6 处等）。
- **基础文档失同步**：
  - [AGENTS.md](file:///home/fox/code/naos/AGENTS.md)：L5 仍写 C++20（实为 C++23）且列出已删除的 `naos/src/acpica` 子模块；L21-23 仍写 mlibc 需手动 `ninja`（已接入 CMake）；L118-122 仍写死 FAT32；未提及 `ext4d`/`uutils/coreutils`/`initd`。
  - [doc/ARCHITECTURE.md](file:///home/fox/code/naos/doc/ARCHITECTURE.md)：L14/21 仍写 BusyBox `CONFIG_STATIC=y`（实为动态 PIE）且提供 `date/head/tail/wc`（实为 Rust coreutils）、漏写 `naos/src/usr/rust/`；L23-60 仍写 FAT32/`exfatd`；L194 仍写 `InputEventSource`；L201 错写 `NA_SYSCALL_MEMORY_CREATE (42)`（实为 `44`，`42` 是 `PROCESS_SPAWN`）。
  - [README.md](file:///home/fox/code/naos/README.md) & [FEATURES.MD](file:///home/fox/code/naos/FEATURES.MD)：严重滞后（仍含已删除的 `naos/src/usr/init`、`fstool`/`mkfat`、未勾选 ACPI/网络/动态链接/文件系统等）。

### 4.4 IDL 注册表状态
- **冲突检查通过**：74 个协议（`71` system + `3` internal）**0 个 `@scope` 冲突、0 个 UUID 冲突**，所有 8 个 fragment 均被引用。
- **待注意**：`idl` 子模块工作区有 4 个未追踪的 display schema 文件（`display_{device,compositor,surface}.naidl` `@scope(90..92)` + `fragments/display_types.naidl`）；`ImageSnapshot`（`@scope(48)`）目前仅 smoke 调用、无生产调用方。

---

## 五、建议的分批治理路线图

1. **第一批（P0 缺陷与安全修复）**：
   - 修复 `initd/src/supervisor.rs` OOM 保护白名单加入 `"ext4d"`，并同步 `tests/{boot_smoke,root_boot_failure_smoke,run_qemu_args_test}.py` 与 `naos/src/usr/CMakeLists.txt` 依赖。
   - 修复 `authd`：`derive_view` 隔离（放开 `initd-config` 限制）、接入 `_s_getrandom` 生成盐、补齐 `update_user` 与 `shmd`/`fifod` `unlink` DAC；收紧 `services.toml` 中普通 shell 的 `LogAdmin`/`InputAdmin`/`input_monitor`。
   - 修复 `virtio-gpu` DMA 页数上限与 Q35 SSDT `_CRS` 槽位、`naos-obs` `open_profile` 先取 `snapshot_images`、`rust/link.ld` 保留 `.note.gnu.build-id`、`cpu_info.cc` 拆分 `constant_tsc`/`nostop_tsc`。
2. **第二批（P1 遗留死代码清理）**：
   - 移除内核死代码：`mm/msg_queue.{cc,hpp}`、`io/io_manager.{cc,hpp}` + `dev/{device,driver}.{cc,hpp}` + `8042.cc` 请求链、`common/cursor/cursor.{cc,hpp}`、`task/builtin/input_task.{cc,hpp}`、`task.cc::before_run_process`、`log.cc` 死 `dmesg` sink、`NA_SYSCALL_TTY_CONTROL_ACQUIRE=37`、孤儿头文件与空目录。
   - 清理 `mlibc` 5 处 Phase-4 过渡回退、`naos-runtime` 过渡 `ThreadLocal<T>`、`make-kernel-symbol`、`ramdiskd` 默认构建、以及 `run/` 与 `naos/src/usr/rust/{build-acpi-pci,target}` 残留产物。
3. **第三批（P2 文档与 ADR 收敛）**：
   - 将 3 份已完成 PRD 转为 ADR；更新 9 份状态滞后 ADR；明确 `ADR_KERNEL_LOG`/`INITRAMFS_BOOT_ADR`/`PTY_ADR`/`KERNEL_FOUNDATION_PERFORMANCE_ADR` 的取代边界；修正 `LINUX_SUBSYSTEM_PRD` 冲突项（`/bin/ld-naos` 等）；修复 5 处断链与 69 处 `file://` 绝对路径；同步更新 `AGENTS.md` 与 `doc/ARCHITECTURE.md`。
