# NaOS 内核日志协议与 `dmesg`（`KernelLog` / `/bin/dmesg`）PRD

- 状态：Draft
- 日期：2026-12-29
- 范围：NaOS x86-64 Kernel（`log` / `KernelLog` 协议）、`initd` 权限配置、Rust 用户态 `/bin/dmesg`
- 相关文档：[`ADR_KERNEL_LOG.md`](ADR_KERNEL_LOG.md)、[`USERSPACE_LOGD_PRD.md`](USERSPACE_LOGD_PRD.md)、[`USERSPACE_INITD_ADR.md`](USERSPACE_INITD_ADR.md)、[`USERSPACE_VIRTIO_VALIDATION.md`](USERSPACE_VIRTIO_VALIDATION.md)

---

## 1. 背景与目标

### 1.1 现状与缺口

NaOS 内核日志体系已在 [`ADR_KERNEL_LOG.md`](ADR_KERNEL_LOG.md) 中确立了结构化 `record` 与 retention ring 机制，并在内核侧发布了 `naos://kernel/log/stream`（`dev::tty::klog_stream`）供 `pcied` 的 `virtio_console` 转发到宿主机 `virtio_klog.log`。但在 guest 内部查看内核日志（`dmesg`）方面，仍存在以下核心缺口：

1. **单实例共享游标冲突**：`task.cc` 仅注册了一个全局 `klog_stream` 实例，其 `read_cursor_` 存于对象内部（[terminal_views.hpp](file:///home/fox/code/naos/naos/includes/kernel/terminal_views.hpp#L60-L62)）。一旦 `virtio_console` 将游标推进至最新位置，其他消费者既无法回放启动历史，也会与 `virtio_console` 或并发 `dmesg` 互相抢占消费进度。
2. **默认启用容量过小**：`runtime_ring` 已在内核 `.bss` 静态分配 `1 MiB`（约 `1,579` 条固定 `664 B` slot），但 `log::init()` 默认 `configured_size` 仅为 `32 KiB`（仅 `49` 条 slot），正常启动到达 shell 时早期启动日志已被大量覆盖。
3. **权限与读写边界缺失**：`naos://kernel/log/stream` 仅在 `services.toml` 中授权给 `pcied`，普通 shell session 无权访问；且 `Stream` 协议同时包含 `read` 与 `write`，不利于按只读能力隔离。
4. **渲染与过滤能力受限**：`log::read_records()` 当前硬编码 `color = true`，无法按 TTY/管道自动切换纯文本，也不支持按日志级别过滤。

### 1.2 与 `USERSPACE_LOGD_PRD.md` 的边界划分

- **本 PRD 负责**：内核只读日志协议 `KernelLog`（`naos://kernel/log`）、内核 retention ring 默认容量调优、以及原生 Rust `/bin/dmesg` 命令。`/bin/dmesg` 直接读取内核内存 ring，**不依赖任何用户态日志服务或磁盘/VFS**，在早期启动、只读根分区或用户态服务异常时始终可用。
- **[`USERSPACE_LOGD_PRD.md`](USERSPACE_LOGD_PRD.md) 负责**：用户态统一日志服务 `logd`（消费 `naos://kernel/log` 并将内核日志持久化落盘到 `/var/log/dmesg`、接管用户态系统服务日志与轮转）及 `/bin/logctl` 查询工具。

### 1.3 核心目标

1. **无状态多读者内核日志协议**：新增只读 `KernelLog` 协议（`naos://kernel/log`），采用调用方持有的无状态游标（`cursor`），支持任意数量并发 reader（`dmesg`、`logd`、`virtio_console`）独立回放历史与实时跟读（follow），互不干扰。
2. **零额外内存开销扩大开机历史保留**：将 `runtime_ring` 默认启用容量提升至 `512 KiB`（~789 条），在不增加内核静态内存占用的前提下完整覆盖从启动到用户态 `logd`/shell 就绪的全部日志。
3. **原生 Rust `/bin/dmesg` 命令**：支持全量历史回放、`-w/--follow` 实时跟踪、`--color=auto|always|never`、`-l/--level` 级别过滤、`-n/--lines` 尾部查看、`--info` ring 状态查看，以及 `-F/--file` 查看落盘归档（如 `/var/log/dmesg`）。

---

## 2. 分期范围与优先级

| 阶段 | 优先级 | 范围与核心交付项 | 验收标准 |
| :--- | :--- | :--- | :--- |
| **Phase 1** | **P0** | **内核 `KernelLog` 协议 + 扩容默认 ring + Rust `/bin/dmesg`**<br>- 新增 `idl/system/kernel_log.naidl`（`KernelLog`，`@scope(83)`）<br>- 内核实现 `read_records_stateless()` 与 `kernel_log_view`，注册 `naos://kernel/log`<br>- 将 `log.cc` 默认 `configured_size` 从 `32 KiB` 调整为 `512 KiB`<br>- `services.toml` 向 `[session.namespace]`、`gettyd`、`sshd` 授予 `naos://kernel/log` 只读 resolve 权限<br>- Rust 实现 `/bin/dmesg`（含 `-w`、`--color`、`-l`、`-n`、`--info`、`-F`） | QEMU 启动到 shell 后执行 `dmesg` 可完整看到开机阶段至今的日志；连续多次执行 `dmesg` 输出一致且不影响 `virtio_klog.log`；`dmesg -w` 实时输出新日志并响应 `Ctrl-C` 退出；管道 `dmesg \| grep ...` 自动输出无 ANSI 纯文本。 |
| **Phase 2** | **P2（可选）** | **消费端收口与 `/dev/kmsg` 兼容**<br>- `pcied` 的 `virtio_console` 迁移至 `naos://kernel/log`，淘汰单游标 `naos://kernel/log/stream` 读路径<br>- 按需在 `vdevd` 中基于 `naos://kernel/log` 提供只读 `/dev/kmsg` 伪设备 | `virtio_klog.log` 与 `dmesg` 共用统一协议且无游标竞争；既有 `q35_virtio_console_boot` 测试全部通过。 |

### 非目标（Out of Scope）

- 不在内核态直接操作 VFS 或写入 `/var/log/dmesg`（持久化落盘归属 [`USERSPACE_LOGD_PRD.md`](USERSPACE_LOGD_PRD.md) 中的 `logd`）。
- 不引入 Linux `syslog(2)` / `klogctl(2)` syscall 或启用 BusyBox `CONFIG_DMESG`。
- 不在 `bootstrap` 契约中新增内核日志专属能力（统一通过 `ServiceDirectory` 解析 `naos://kernel/log`）。

---

## 3. 总体架构与数据流

```mermaid
flowchart TB
    subgraph Kernel["NaOS Kernel"]
        Early["early_ring (8 KiB)"] -->|"log::init copy"| Ring["runtime_ring (1 MiB .bss, 默认启用 512 KiB)"]
        KLogAPI["KLOG_* / _s_log / early klog stdio"] --> Ring
        Ring --> Serial["klog_serial worker -> COM1"]
        Ring --> Console["klog_console worker -> Kernel Console"]
        Ring --> WaitQ["klog_readers_wait_queue"]
        Ring --> KLogView["kernel_log_view (naos://kernel/log)"]
        WaitQ -.->|"wake on commit"| KLogView
    end

    subgraph Userspace["NaOS Userspace"]
        Dmesg["/bin/dmesg (Rust CLI)"]
        Logd["/bin/sys/logd (见 USERSPACE_LOGD_PRD.md)"]
        Vcon["pcied virtio_console (Phase 2 统一)"]
    end

    Dmesg -->|"KernelLog.read / get_info"| KLogView
    Logd -->|"KernelLog.read (BLOCK|NOCOLOR)"| KLogView
    Vcon -.->|"Phase 2"| KLogView
```

---

## 4. 详细技术设计

### 4.1 内核 Retention Ring 容量调整

- 现状：`naos/src/kernel/log.cc` 已静态分配 `runtime_storage_size = 1024 * 1024`（`1 MiB`，`1,579` 个 `664 B` slot），但 `log::init()` 默认 `configured_size = 32 * 1024`（仅 `49` 个 slot）。
- 变更：
  - 将 `log::init()` 中 `configured_size` 默认值从 `32 * 1024` 调整为 **`512 * 1024`**（约 `789` 条记录），继续支持 cmdline `kernel_log_buffer_size` 在 `8K..1M` 范围内覆盖。
  - 由于 `runtime_ring` 已在 `.bss` 静态预分配 `1 MiB`，调整默认值**零额外内存占用**，且足以完整覆盖启动窗口直至 `logd` 启动落盘或用户进入 shell。

### 4.2 `KernelLog` IDL 协议详设（`idl/system/kernel_log.naidl`）

遵循 NaOS 能力模型与 `MemoryObject` 用户态数据面规范（日志文本通过调用方传入的 `MemoryObject` 传输，不经控制消息回传大块字节），且参考 `AuthService`/`AuthAdmin` 模式保持 `KernelLog` 为纯只读协议（仅需 `invoke` 权限即可安全授予普通会话，无需占用全局自定义 right 位；未来若需 `clear`/动态配置，另设 `KernelLogAdmin` 协议与独立 URI）：

```naidl
library naos.system;

// Kernel-published, stateless-cursor read access to the kernel retention ring.
// Published by the kernel at `naos://kernel/log`.
//
// Read flags:
//   bit 0 (0x1): KERNEL_LOG_READ_NONBLOCK — return count == 0 immediately when caught up.
//   bit 1 (0x2): KERNEL_LOG_READ_COLOR    — emit ANSI field colors on rendered headers.
//
// Log levels (matching kernel log::level):
//   0 = trace, 1 = debug, 2 = info, 3 = warning, 4 = error, 5 = panic.
protocol KernelLog
    @uuid("c4e7a912-3b58-4d6e-9f21-8a0c5e7b2d41")
    @revision(1)
    @features(0)
    @scope(83)
    @uapi_name("KERNEL_LOG")
    @scope_name("KERNEL_LOG") {

    // Read rendered log lines starting at `cursor` into the caller's writable MemoryObject
    // starting at view offset 0.
    // - cursor == 0 starts from the oldest retained record in the ring.
    // - When cursor < oldest retained sequence, `dropped` reports the skipped record count
    //   and reading resumes from `oldest`.
    // - Records below `min_level` are skipped while still advancing `next_cursor`.
    method read @id(1) @max_bytes(65536) @errors(EINVAL, ENOMEM, EINTR) {
        u64 cursor @id(1);
        u64 size @id(2);
        u64 flags @id(3);
        u8 min_level @id(4);
        handle<memory_object, memory_object_write + memory_object_map + transfer, duplicate> buffer @id(5);
    } -> {
        u64 next_cursor @id(1);
        u64 count @id(2);
        u64 dropped @id(3);
    };

    // Inspect retention ring bounds and drop counters without transferring log text.
    method get_info @id(2) -> {
        u64 oldest_sequence @id(1);
        u64 committed_sequence @id(2);
        u64 capacity_slots @id(3);
        u64 retained_slots @id(4);
        u64 total_dropped @id(5);
    };
};
```

#### 协议边界与语义约定

| 场景 | 预期行为 |
| :--- | :--- |
| `size == 0` 或 `min_level > 5` | 返回 `EINVAL`。 |
| `cursor == 0` 且 ring 为空（`oldest == 0`） | `NONBLOCK` 返回 `next_cursor = 1, count = 0, dropped = 0`；阻塞模式挂起等待。 |
| `cursor == 0` 且 `oldest > 1` | 从 `oldest` 开始读取，并返回 `dropped = oldest - 1`（提示启动早期已有记录被覆盖）。 |
| `cursor > 0 && cursor < oldest` | 从 `oldest` 开始读取，并返回 `dropped = oldest - cursor`。 |
| `cursor > committed`（已追平） | `NONBLOCK` 立即返回 `next_cursor = cursor, count = 0, dropped = 0`；阻塞模式通过 `defer_process_wait` 挂起在 `klog_readers_wait_queue()`，唤醒后重试；被信号打断返回 `EINTR`/interrupted。 |
| 记录被 `min_level` 过滤 | `next_cursor` 正常跳过该条记录继续向后扫描；若整批均被过滤完则遵循“已追平”规则（不空转）。 |
| 单条渲染长度超出剩余 `size` | 若本批已有 `count > 0`，停止填充并将该条留给下次调用（保证**按完整行边界输出**）；若 `count == 0` 且单条超过整个 `size`，截断至 `size` 输出并推进 `next_cursor`。 |
| `flags & 0x2 == 0`（无色模式） | 渲染时关闭头部颜色，并对 message 执行 `strip_ansi()`，确保纯文本无残留转义序列。 |

### 4.3 内核实现细节

1. **核心读取函数**（`naos/includes/kernel/log.hpp`、`naos/src/kernel/log.cc`）：
   - 新增：
     ```cpp
     struct read_result {
         u64 next_cursor = 0;
         u64 written = 0;
         u64 dropped = 0;
     };
     struct ring_info {
         u64 oldest_sequence = 0;
         u64 committed_sequence = 0;
         u64 capacity_slots = 0;
         u64 retained_slots = 0;
         u64 total_dropped = 0;
     };
     read_result read_records_stateless(u64 cursor, char *buffer, u64 capacity, bool color, level min_level);
     ring_info get_ring_info();
     ```
   - 原 `read_records(u64 &cursor, char *buffer, u64 capacity)` 保留供 `klog_stream` 兼容调用，内部可直接复用渲染/扫描逻辑。
2. **内核视图对象与分发**（`naos/includes/kernel/kobject.hpp`、`terminal_views.hpp`、`naos/src/kernel/ipc/invocation_io.cc`）：
   - 新增只读无状态 `dev::tty::kernel_log_view`（`kobject::type_e::kernel_log_view`）。
   - 在 `invocation_io.cc` 新增 `dispatch_kernel_log` 路由：
     - `read`：校验 `MemoryObject` 可写权限，通过分块 bounce buffer 调用 `log::read_records_stateless()` 写入 `MemoryObject`；若 `count == 0 && (flags & 1) == 0`，沿用 `klog_stream` 现有的 `defer_process_wait(..., log::klog_readers_wait_queue())` + 二次检查防丢唤醒模式。
     - `get_info`：直接调用 `log::get_ring_info()` 填充响应。
3. **服务发布与权限配置**：
   - `naos/includes/kernel/service_directory.hpp` / UAPI 头文件新增 `NAOS_SERVICE_KERNEL_LOG = "naos://kernel/log"`。
   - `naos/src/kernel/task.cc` 在注册 `naos://kernel/log/stream` 旁同步注册 `naos://kernel/log`（`NA_BINDING_KERNEL_VIEW`、`NA_SCOPE_KERNEL_LOG`、`protocol_rights = NA_RIGHT_DUPLICATE | NA_RIGHT_TRANSFER | NA_RIGHT_WAIT | NA_RIGHT_INSPECT | NA_PROTOCOL_RIGHT_INVOKE`）。
   - `naos/includes/kernel/service_directory_policy.hpp` 将 `NAOS_SERVICE_KERNEL_LOG` 加入内核静态服务白名单。
   - `naos/src/usr/rust/initd-config/services.toml`：
     - `externals` 新增 `{ uri = "naos://kernel/log", protocol = "KernelLog", kind = "resource", phase = "early" }`
     - `[boot.namespace].observe` 新增 `naos://kernel/log`
     - `[session.namespace].resolve`、`gettyd`、`sshd` 新增 `{ uri = "naos://kernel/log", protocol = "KernelLog", rights = ["invoke"], meta_rights = ["duplicate", "transfer", "inspect", "wait"] }`

### 4.4 Rust 用户态 `/bin/dmesg` 设计（`naos/src/usr/rust/dmesg`）

#### 目录与模块划分
- `naos/src/usr/rust/dmesg/Cargo.toml`：加入 workspace，依赖 `naos-idl`、`naos-sys`、`servicekit`。
- `src/cli.rs`：纯 Rust 参数解析与校验（无平台依赖，Linux 直接单测）。
- `src/format.rs`：颜色模式决策（`auto`/`always`/`never` + `is_terminal`）、`-n/--lines` 环形行缓冲、dropped 告警格式化。
- `src/source.rs`：抽象 `LogSource` trait，支持：
  - `KernelLogSource`（NaOS 目标：解析 `naos://kernel/log`，复用单块 `64 KiB` `MemoryObject` 循环调用 `KernelLog.read`）
  - `FileLogSource`（跨平台：读取 `-F / --file <path>`，如 `/var/log/dmesg`，支持 `-n` 与 `-w` 轮询/跟读）
- `src/main.rs`：入口、信号处理（`SIGINT`/`SIGTERM` 退出 follow 循环）与 stdout/stderr 写入。

#### CLI 规格

| 选项 | 说明 | 默认值 |
| :--- | :--- | :--- |
| 无参数 | 非阻塞读取内核 ring 全部历史并退出 | - |
| `-w`, `--follow` | 读完历史后阻塞等待新日志实时输出 | 关闭 |
| `--color[=auto\|always\|never]` | 控制头部 ANSI 着色；`auto` 根据 `stdout.is_terminal()` 决定 | `auto` |
| `-l`, `--level <lvl>` | 最低日志级别：`trace\|debug\|info\|warn\|warning\|error\|panic` | `trace` |
| `-n`, `--lines <N>` | 仅显示最后 `N` 行（与 `-w` 联用时先显示最近 `N` 行再跟读） | 全部 |
| `--info` | 调用 `KernelLog.get_info` 输出 ring 容量、序列号区间与累计丢弃数 | 关闭 |
| `-F`, `--file <path>` | 从指定归档文件读取（如 `/var/log/dmesg`）而非内核 ring | 关闭 |
| `-h`, `--help` | 显示帮助信息 | - |

---

## 5. 测试与验收方案

### 5.1 阶段一：Linux 宿主预检（`cargo test --locked --workspace`）
- `naos-idl`：`KernelLog` 生成代码编译与编解码测试通过。
- `dmesg` 单元测试：
  - 参数解析（合法组合、非法 level、缺失参数报错）；
  - `--color=auto` 在 TTY/非 TTY 下的标志位决策；
  - `-n <N>` 尾部行缓冲（跨 chunk 断行、空行、不足 N 行、超过 N 行）；
  - 模拟 `LogSource` 验证 `cursor` 递增、`dropped > 0` 告警输出与 `NONBLOCK` 终止条件；
  - `FileLogSource` 在临时文件上的读取与 `-n` 截断验证。

### 5.2 阶段二：NaOS 工具链构建与 QEMU 验收
构建完整默认目标后在后台启动 QEMU，通过 `python3 util/vcon.py --build-dir build-debug exec --klog "<cmd>"` 验收：
1. `dmesg --info`：退出码 0，`capacity_slots >= 700`，`committed_sequence >= oldest_sequence >= 1`。
2. `dmesg`：退出码 0，输出包含内核早期初始化与用户态服务启动日志；连续两次运行 `dmesg` 首尾一致。
3. 并发隔离：运行 `dmesg` 后检查宿主机 `<build-dir>/virtio_klog.log`，确认未出现日志丢失或游标错乱。
4. 渲染与过滤：`dmesg --color=never | head -n 5` 不含 `\x1b[`；`dmesg --color=always | head -n 5` 含 ANSI 头部色码；`dmesg -l warn` 不包含 `INFO`/`DEBUG` 行。
5. 实时跟读：后台启动 `dmesg -w > /tmp/dmesg_follow.txt`，触发新日志后 `kill -INT`，验证新日志写入文件且进程干净退出。
