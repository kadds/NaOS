# ADR：NaOS 用户态统一日志服务（`logd` / `logctl`）

- 状态：Accepted（已实施）
- 日期：2026-12-30
- 适用范围：NaOS 用户态系统日志服务 `/bin/sys/logd`、查询工具 `/bin/logctl`、内核 `BootLaunchControl`、`vfsd` / `initd` / `initd-config` 托管集成、`idl/system/log_service.naidl` & `log_admin.naidl`
- 相关文档：[`KERNEL_LOG_DMESG_PRD.md`](KERNEL_LOG_DMESG_PRD.md)、[`ADR_KERNEL_LOG.md`](ADR_KERNEL_LOG.md)、[`USERSPACE_INITD_ADR.md`](USERSPACE_INITD_ADR.md)、[`INITRAMFS_BOOT_ADR.md`](INITRAMFS_BOOT_ADR.md)

---

## 1. 背景与目标

### 1.1 现状与痛点

当前 NaOS 所有用户态系统服务（`ttyd`、`consoled`、`vdevd`、`shmd`、`fifod`、`udsd`、`netd`、`inputd`、`authd`、`tmpfsd`、`gettyd`、`sshd` 等）在 [services.toml](file:///home/fox/code/naos/naos/src/usr/rust/initd-config/services.toml) 中均配置为：

```toml
stdio = { stdin = "eof", stdout = "klog", stderr = "klog" }
```

所有用户态服务输出都通过 bootstrap `stdout` `Stream` 直接写入内核 `runtime_ring`，随着系统服务规模增长带来三个突出问题：

1. **挤占内核日志空间**：高频用户态服务（如 `sshd`、`netd`、`vfsd`）日志会迅速挤掉内核 `runtime_ring` 中的驱动、内存与调度日志。
2. **缺少持久化落盘与轮转**：内核 ring 仅驻留内存，VFS 移出内核后 `/var/log/dmesg` 不再自动落盘，系统长时运行或重启后无法回溯历史日志。
3. **缺少按服务维度的查询与治理**：无法按服务名（unit）、级别或时间段独立筛选日志（类似 `journalctl -u sshd`），也无法对单个服务做限流或动态调级。

### 1.2 核心目标

1. **统一日志采集服务 `logd`（`/bin/sys/logd`）**：
   - **接管内核日志落盘**：作为 `naos://kernel/log`（[`KERNEL_LOG_DMESG_PRD.md`](KERNEL_LOG_DMESG_PRD.md)）的持久化消费者，开机后从 `cursor = 0` 拉取全部历史写入 `/var/log/dmesg` 并持续追加、自动轮转。
   - **零侵入接管用户态服务日志**：通过 `initd` 支持 `stdio = { stdout = "logd", stderr = "logd" }`，由 `initd` 向 `logd` 申请带服务名绑定的 `Stream` 句柄交给子进程——**现有所有走 `tidy_log` / `println!` / mlibc stdio 的服务无需修改业务代码**，即可将日志从内核 ring 分流到 `logd`。
   - **支持结构化日志上报**：同时提供结构化 `emit` 方法，供新服务或 `servicekit` 直接上报带精确 `level`/`unit`/`pid` 的记录。
2. **可靠的落盘与轮转机制**：持久化写入 `/var/log/dmesg`（内核）与 `/var/log/system.log`（系统服务汇总，可选按服务分文件），带单文件大小上限、启动/容量轮转与只读文件系统降级容错。
3. **原生 Rust 查询与运维工具 `/bin/logctl`**：支持按服务名（`-u`）、内核/用户态（`-k`）、级别（`-l`）、尾部行数（`-n`）、实时跟读（`-f`）与在线运维（`--units`、`--stats`、`--rotate`）。

---

## 2. 分期范围与优先级

| 阶段 | 优先级 | 范围与核心交付项 | 验收标准 |
| :--- | :--- | :--- | :--- |
| **Phase 1** | **P0** | **核心 `logd` 守护进程 + 内核日志落盘 + `initd` `Stream` 接管**<br>- 新增 `idl/system/log_service.naidl`（`LogService`，`@scope(84)`）<br>- Rust 实现 `/bin/sys/logd`：消费 `naos://kernel/log` 落盘 `/var/log/dmesg`（含启动轮转与 `2 MiB` 大小轮转）；实现 `open_stream` 托管 `Stream` 写通道与内存 ring 索引；写入 `/var/log/system.log`<br>- `initd-config` 与 `initd` 支持 `stdio = "logd"`（`logd` 未就绪时自动回退至 `klog`），将 `system` 阶段非核心底层服务切换至 `logd` | 系统启动后 `/var/log/dmesg` 与 `/var/log/system.log` 自动生成；切换至 `stdout = "logd"` 的服务日志不再进入内核 `runtime_ring`（`dmesg` 保持干净）；`logd` 重启或只读根分区时不影响系统正常启动与进 shell。 |
| **Phase 2** | **P1** | **查询协议完善 + `/bin/logctl` + `LogAdmin` 运维能力**<br>- 完善 `LogService.query`、`list_units`、`get_stats`（支持按 unit、level、source 过滤与 `-f` 阻塞跟读）<br>- 新增 `idl/system/log_admin.naidl`（`LogAdmin`，`@scope(85)`）：支持 `rotate`、`flush`、`set_level`<br>- Rust 实现 `/bin/logctl` CLI | `logctl -u sshd` 仅输出 `sshd` 日志；`logctl -k` 输出内核日志；`logctl -f` 实时跟踪新日志并响应 `Ctrl-C`；`logctl --rotate` 正确触发轮转生成 `.1` 归档文件；`/bin/dmesg -F /var/log/dmesg` 可查看完整落盘内核历史。 |
| **Phase 3** | **P2（可选）** | **结构化直写与高阶治理**<br>- `servicekit::tidy_log` 可选直连 `LogService.emit` 保留原始 `log::Level`（免去文本行级别猜测）<br>- 按服务独立配额/限流（rate limit），防止异常服务刷爆磁盘<br>- 按需支持 `/var/log/services/<unit>.log` 分服务独立落盘 | 单一异常服务高频打日志触发限流提示而不影响其他服务与内核日志落盘。 |

### 非目标（Out of Scope）

- 不替代内核 `KernelLog`（`naos://kernel/log`）与 `/bin/dmesg` 的独立排障能力；`early` 阶段服务（`platformd`、`pcied`、`rootfsd`、`vfsd`、`initd`）继续输出到内核 `klog`。
- 不实现 RFC 5424 / UDP/TCP 远程 syslog 转发或二进制压缩日志格式（保持纯文本行格式，便于直接用 `cat`/`grep`/`tail` 排障）。
- 不依赖 POSIX `/dev/log` Unix domain socket 作为主接入路径（采用 NaOS 原生 IDL 协议与能力句柄）。

---

## 3. 总体架构与数据流

```mermaid
flowchart TB
    subgraph Early["Early Boot & Kernel (Always via klog)"]
        Kernel["Kernel KLOG_*"]
        EarlySvc["early services (initd / platformd / pcied / rootfsd / vfsd)"]
        KLog["naos://kernel/log (KernelLog)"]
        Kernel --> KLog
        EarlySvc --> KLog
    end

    subgraph SystemSvc["System Phase Services (stdout/stderr = logd)"]
        S1["ttyd / netd / authd / sshd / gettyd / ..."]
        Initd["initd (supervisor)"]
        Initd -->|"1. open_stream(unit, stdout/stderr)"| Logd
        Initd -.->|"2. bind Stream handle as child stdio"| S1
        S1 -->|"3. Stream.write (零改造)"| Logd
    end

    subgraph Logd["/bin/sys/logd (naos://system/log & naos://system/log/admin)"]
        KCollector["KernelLog Follower Task"]
        StreamHub["Tagged Stream Server Hub"]
        MemIndex["In-Memory Ring Index (per-record metadata)"]
        FileWriter["Disk Writer & Rotator"]
        QueryEngine["Query & Follow Engine"]

        KCollector --> MemIndex
        KCollector --> FileWriter
        StreamHub --> MemIndex
        StreamHub --> FileWriter
        MemIndex --> QueryEngine
    end

    KLog -->|"KernelLog.read(BLOCK|NOCOLOR)"| KCollector
    FileWriter --> DiskK["/var/log/dmesg (.1)"]
    FileWriter --> DiskS["/var/log/system.log (.1)"]

    Logctl["/bin/logctl (Rust CLI)"] -->|"LogService.query / list_units / get_stats"| QueryEngine
    Logctl -->|"LogAdmin.rotate / set_level / flush"| Logd
    Dmesg["/bin/dmesg -F /var/log/dmesg"] -.-> DiskK
```

---

## 4. 详细 IDL 协议设计

沿用 NaOS `AuthService`/`AuthAdmin`、`NetStack`/`NetAdmin` 的权限分离模式，将普通日志读写/查询（`LogService`，`naos://system/log`）与特权运维（`LogAdmin`，`naos://system/log/admin`）拆分为两个独立协议，避免给普通服务或普通 shell 授予管理权限。

### 4.1 `idl/system/log_service.naidl`（`LogService`，`@scope(84)`）

```naidl
library naos.system;

// Userland unified logging service (naos://system/log).
//
// Source kinds:
//   0 = ALL (query filter only)
//   1 = KERNEL (ingested from naos://kernel/log)
//   2 = USER_STREAM (ingested via open_stream stdout/stderr)
//   3 = USER_STRUCTURED (ingested via emit)
//
// Log levels (aligned with kernel log::level):
//   0 = trace, 1 = debug, 2 = info, 3 = warning, 4 = error, 5 = panic.
//
// Query flags:
//   bit 0 (0x1): LOG_QUERY_NONBLOCK — return count == 0 immediately when caught up.
//   bit 1 (0x2): LOG_QUERY_COLOR    — emit ANSI field colors on rendered headers.
//
// Stream kinds (for open_stream):
//   1 = stdout, 2 = stderr.
struct LogUnitSummary {
    u64 record_count @id(1);
    u64 dropped_count @id(2);
    u64 last_sequence @id(3);
    u8 min_level @id(4);
    u8 unit_len @id(5);
    array<u8, 32> unit @id(6);
};

protocol LogService
    @uuid("d5f8b023-4c69-4e7f-a032-9b1d6f8c3e52")
    @revision(1)
    @features(0)
    @scope(84)
    @uapi_name("LOG_SERVICE")
    @scope_name("LOG_SERVICE") {

    // Open a write-only Stream capability tagged with `unit`, `pid`, and `stream_kind`.
    // Intended for `initd` (or service supervisors) to bind as a child process's
    // bootstrap stdout/stderr without modifying the child service.
    method open_stream @id(1) @max_bytes(512) @errors(EINVAL, ENOMEM, EACCES) {
        u32 pid @id(1);
        u8 stream_kind @id(2);
        u8 default_level @id(3);
        u32 flags @id(4);
        bytes<32> unit @id(5) @inline;
    } -> {
        client_end<stream, transfer, move> stream @id(1);
    };

    // Emit a single structured log record directly.
    method emit @id(2) @max_bytes(2048) @errors(EINVAL, EAGAIN) {
        u32 pid @id(1);
        u8 level @id(2);
        u8 flags @id(3);
        u8 unit_len @id(4);
        array<u8, 32> unit @id(5);
        bytes<1024> message @id(6) @inline;
    } ->;

    // Query rendered log records starting at `cursor` into the caller's writable MemoryObject.
    // - cursor == 0 starts from the oldest retained record in logd's memory ring.
    // - Empty `unit_filter` matches all units; non-empty matches exact unit name.
    // - source_filter: 0=all, 1=kernel, 2=user_stream, 3=user_structured.
    method query @id(3) @max_bytes(65536) @errors(EINVAL, ENOMEM, EINTR) {
        u64 cursor @id(1);
        u64 size @id(2);
        u64 flags @id(3);
        u8 min_level @id(4);
        u8 source_filter @id(5);
        bytes<32> unit_filter @id(6) @inline;
        handle<memory_object, memory_object_write + memory_object_map + transfer, duplicate> buffer @id(7);
    } -> {
        u64 next_cursor @id(1);
        u64 count @id(2);
        u64 dropped @id(3);
    };

    // List known units that have emitted logs since boot.
    method list_units @id(4) @max_bytes(4096) -> {
        vector<LogUnitSummary, 64> units @id(1);
    };

    // Inspect global logd ingestion, retention, and disk persistence status.
    method get_stats @id(5) -> {
        u64 oldest_sequence @id(1);
        u64 committed_sequence @id(2);
        u64 retained_records @id(3);
        u64 total_dropped @id(4);
        u64 kernel_bytes_written @id(5);
        u64 system_bytes_written @id(6);
        u64 disk_write_errors @id(7);
        u8 disk_healthy @id(8);
    };
};
```

> **安全边界说明**：如果希望进一步限制普通 shell 进程不能冒充任意 `unit` 调用 `open_stream`，可在 Phase 2 将 `open_stream` 拆至仅授权给 `initd` 的 `naos://system/log/ingest`（或为 `open_stream` 分配独立 right），而普通 session 仅连接 `naos://system/log`（查询与普通 `emit`）。Phase 1 可直接采用双 URI 策略：`naos://system/log/ingest`（供 `initd` 与受信任服务）与 `naos://system/log`（供 `logctl` 查询）。

### 4.2 `idl/system/log_admin.naidl`（`LogAdmin`，`@scope(85)`）

```naidl
library naos.system;

// Privileged administration interface for logd (naos://system/log/admin).
protocol LogAdmin
    @uuid("e6a9c134-5d7a-4f80-b143-ac2e7a9d4f63")
    @revision(1)
    @features(0)
    @scope(85)
    @uapi_name("LOG_ADMIN")
    @scope_name("LOG_ADMIN") {

    // Force immediate rotation of target log file:
    //   target: 0 = all, 1 = /var/log/dmesg, 2 = /var/log/system.log.
    method rotate @id(1) @errors(EINVAL, EIO) {
        u8 target @id(1);
    } ->;

    // Flush buffered disk writes immediately.
    method flush @id(2) @errors(EIO) ->;

    // Dynamically adjust minimum retained level for a specific unit (or empty unit for global).
    method set_level @id(3) @max_bytes(128) @errors(EINVAL) {
        u8 min_level @id(1);
        bytes<32> unit @id(2) @inline;
    } ->;
};
```

---

## 5. 核心子系统详细设计

### 5.1 `logd` 内部架构（`naos/src/usr/rust/logd`）

`logd` 基于 Tokio 单进程异步运行时（遵循 NaOS 统一 Mio reactor 规范，不自建 epoll）：

1. **内核日志采集任务（`kernel_collector`）**
   - 连接 `naos://kernel/log`（`KernelLog`），分配复用 `64 KiB` `MemoryObject`。
   - 启动时从 `cursor = 0` 以 `COLOR = false` 拉取全部历史，逐行写入 `/var/log/dmesg` 并同步登记到内存索引（`source = KERNEL`），随后切入阻塞模式持续跟读。
   - 若 `dropped > 0`，向 `/var/log/dmesg` 写入 `[logd] warning: <N> kernel log record(s) dropped before ingestion`。
2. **托管 `Stream` 接入层（`stream_hub`）**
   - `open_stream(unit, pid, stream_kind, default_level)` 创建一个用户态 `Stream` server endpoint，关联 `(unit, pid, stream_kind, line_buffer)`。
   - 收到 `Stream.write` / `Stream.writev` 时：
     - 从传入的 `MemoryObject` 读取字节（直接 mmap 拷贝，遵循零额外 IPC 规则）；
     - 按 `\n` 切分为完整行（单行超 `1024 B` 强制截断并置 `truncated` 标志；EOF/连接关闭时自动刷出残留未换行片段）；
     - 对每行先剥离已有 ANSI 转义符，解析常见前缀（如 `[INFO]` / `WARN:` / `ERROR:`）映射 `level`（无法识别时 `stdout` 默认 `INFO`、`stderr` 默认 `WARN`）；
     - 分配单调递增全局 `sequence`，打上单调时间戳（`CLOCK_MONOTONIC` 微秒），写入内存环形缓冲并异步通知落盘队列与所有阻塞中的 `query` 等待者。
3. **内存环形缓冲与查询分发（`ring_store`）**
   - 固定内存上限（默认 `4 MiB` 字节预算，采用变长 compact record 存储，约可保留 `20,000–40,000` 条记录，远超内核固定 slot ring）。
   - `query` 阻塞等待通过 `tokio::sync::Notify` 驱动，进程断开或调用取消时自动清理等待者，无泄漏。
4. **落盘与轮转器（`disk_writer`）**
   - 路径与默认配额：
     - `/var/log/dmesg`：单文件上限 `2 MiB`，轮转目标 `/var/log/dmesg.1`（启动首次写入前若旧 `/var/log/dmesg` 非空则自动轮转至 `.1`，使 `/var/log/dmesg` 始终对应本次启动）。
     - `/var/log/system.log`：单文件上限 `4 MiB`，轮转目标 `/var/log/system.log.1`。
   - 落盘格式统一为纯文本单行（无 ANSI）：
     ```text
     [000001417443] pid=8 INFO sshd: listening on 0.0.0.0:22
     ```
   - 批量刷盘：采用短缓冲（如累计 `8 KiB` 或 `200 ms` 定时 flush）降低 ext4 小写放大；`LogAdmin.flush` 立即落盘。
   - **只读/异常降级**：`/var/log` 创建或写入失败时，`disk_healthy = 0`、`disk_write_errors++`，按指数退避（`1s -> 5s -> 30s`）重试，期间内存环形缓冲与 `logctl` 实时查询仍正常工作，绝不崩溃退出。

### 5.2 `initd` / `vfsd` 与 `services.toml` 集成

1. **`logd` 自身配置**（`naos/src/usr/rust/initd-config/services.toml`）：
   - `phase = "system"`，`image = { path = "/bin/sys/logd" }`，`root = "system"`
   - `requires = ["naos://service/fs/vfs", "naos://kernel/log"]`
   - `provides = [{ uri = "naos://system/log", protocol = "LogService" }, { uri = "naos://system/log/admin", protocol = "LogAdmin" }]`
   - `ready = { uris = ["naos://system/log", "naos://system/log/admin"], timeout_ms = 10000 }`
   - **`stdio = { stdin = "eof", stdout = "null", stderr = "null" }`**（严禁接回 `klog` 或 `logd` 自身，彻底杜绝日志反馈死循环）。
   - `restart = { policy = "always", initial_ms = 500, max_ms = 10000 }`
2. **其他服务接入**：
   - 内核 `BootLaunchControl`（`boot_managed.cc` / `invocation_services.cc`）允许接受用户态 `client_end<stream>` 作为托管进程 bootstrap `stdio`；`servicekit::tidy_log` 在 `Stream` 句柄不具备 `RIGHT_DUPLICATE` 时直接借用进程级 `stdout` 句柄写盘。
   - 在 `initd-config` 的 `StdioSource` / `OutputValue` 枚举中新增 `"null"` 与 `"logd"` 选项。
   - `initd` 在首次启动配置了 `stdout/stderr = "logd"` 的服务前等待 `logd` 首次就绪（不将 `naos://system/log` 加入硬依赖，保证 `logd` 重启时不拖垮已运行服务）；`vfsd` 托管启动器负责向 `naos://system/log` 调用 `open_stream(unit = service.name, pid = 0, stream_kind)` 获取 `Stream` 句柄绑定给子进程。
   - **容错回退**：若 `logd` 当前不可达或超时，`vfsd` 自动降级绑定 `naos://kernel/log/stream`（并记录 warning），保证 `ttyd`/`gettyd`/`sshd`/`netd` 等关键服务绝不因日志服务故障而启动失败。
   - **分级迁移策略**：
     - `early` 阶段服务（`platformd`、`pcied`、`rootfsd`、`vfsd`）保持 `klog`；
     - `system` 阶段服务（`ttyd`、`inputd`、`consoled`、`vdevd`、`authd`、`shmd`、`fifod`、`udsd`、`netd`、`tmpfsd`、`gettyd`、`sshd`）均在 `services.toml` 中切为 `stdout = "logd", stderr = "logd"`。

### 5.3 Rust 用户态 `/bin/logctl` 设计（`naos/src/usr/rust/logctl`）

| 选项 | 说明 | 默认值 |
| :--- | :--- | :--- |
| 无参数 | 非阻塞输出 `logd` 内存环中的全部日志（含内核 + 用户态） | - |
| `-u`, `--unit <name>` | 仅显示指定服务（如 `-u sshd`、`-u netd`）的日志 | 全部 |
| `-k`, `--kernel` | 仅显示内核日志（`source_filter = KERNEL`） | 关闭 |
| `-l`, `--level <lvl>` | 最低级别过滤（`trace\|debug\|info\|warn\|error\|panic`） | `trace` |
| `-f`, `--follow` | 读完历史后阻塞实时跟读新日志（`Ctrl-C` 优雅退出） | 关闭 |
| `-n`, `--lines <N>` | 仅输出最近 `N` 行 | 全部 |
| `--color[=auto\|always\|never]` | 控制头部着色，默认按 `stdout.is_terminal()` 自动判断 | `auto` |
| `--units` | 调用 `list_units` 以表格打印所有已记录服务的条数、丢弃数与级别 | 关闭 |
| `--stats` | 调用 `get_stats` 打印内存环与落盘健康状态 | 关闭 |
| `--rotate [all\|dmesg\|system]` | 调用 `LogAdmin.rotate` 手动触发轮转（需 `LogAdmin` 权限） | 关闭 |
| `--flush` | 调用 `LogAdmin.flush` 立即将缓冲日志刷盘（需 `LogAdmin` 权限） | 关闭 |
| `--set-level <lvl> [unit]` | 调用 `LogAdmin.set_level` 动态调整级别（需 `LogAdmin` 权限） | 关闭 |

---

## 6. 测试与验收方案

### 6.1 阶段一：Linux 宿主预检（`cargo test --locked --workspace`）
- `naos-idl`：`LogService`、`LogAdmin` 生成代码与编解码测试。
- `logd` 核心模块单元测试（不依赖 NaOS syscall）：
  - 行切分器（多 chunk 拼接、超长行截断、EOF 刷出残留、ANSI 剥离、级别启发式识别）；
  - 变长内存环（按字节预算淘汰旧记录、`cursor` 跳跃 `dropped` 统计、`unit_filter` + `min_level` + `source_filter` 联合过滤）；
  - 落盘轮转器（启动轮转、超过 `max_bytes` 轮转、写入错误退避重试、恢复后继续写入）。
- `logctl` 参数解析、表格格式化与模拟 `LogService` 查询单测。
- `initd-config` 解析测试：验证 `stdout = "logd"` 配置校验与 `services.toml` 合法性检查。

### 6.2 阶段二：NaOS 工具链构建与 QEMU 验收
构建完整默认目标并后台启动 QEMU，通过 `python3 util/vcon.py --build-dir build-debug exec --klog "<cmd>"` 验证：
1. **服务上线与落盘**：
   - `logctl --stats` 退出码 0，`disk_healthy == 1`，`kernel_bytes_written > 0`、`system_bytes_written > 0`。
   - `/var/log/dmesg` 与 `/var/log/system.log` 均存在且非空，`/var/log/dmesg` 首段与 `dmesg --color=never` 一致。
2. **分流隔离验证**：
   - `logctl --units` 列出已切换到 `logd` 的系统服务（如 `netd`、`sshd`、`authd`）；
   - 触发用户态服务日志后，`logctl -u <service>` 可见对应记录，而 `dmesg` 不再被该服务日志污染。
3. **过滤与实时跟读**：
   - `logctl -u sshd -n 20` 仅返回 `sshd` 最近记录；
   - `logctl -f` 后台运行并在触发新日志后 `Ctrl-C` 正常退出。
4. **轮转与降级**：
   - `logctl --rotate all` 成功生成 `/var/log/dmesg.1` 与 `/var/log/system.log.1` 并创建新的活跃文件；
   - 杀死 `logd` 后由 `initd` 自动拉起，期间其他服务不崩溃。

---

## 7. 风险与缓解

| 风险 | 缓解措施 |
| :--- | :--- |
| `logd` 写盘触发 `ext4d`/`vfsd` 日志回流形成自激放大 | `logd` 自身 `stdio = "null"`；`ext4d`/`vfsd` 处于 `early` 阶段且默认 `INFO` 级别不对普通写盘打日志；同时 `logd` 内置批量刷盘合并写请求。 |
| `logd` 启动失败拖垮后续 `system` 服务 | `initd` 在 `open_stream` 失败或超时时自动降级回退到 `klog`，确保 `ttyd`/`gettyd`/`netd`/`sshd` 始终可启动。 |
| 单个异常服务疯狂输出撑爆内存或磁盘 | 内存环严格按总字节上限（`4 MiB`）FIFO 淘汰；磁盘文件严格按 `2 MiB` / `4 MiB` 单代轮转上限截断，总磁盘占用封顶约 `12 MiB`。 |
| 权限过宽导致普通进程伪造系统服务日志 | 将 `open_stream` 与 `LogAdmin` 分别通过独立 URI/权限边界隔离，普通 shell 会话默认仅获只读查询权限。 |
