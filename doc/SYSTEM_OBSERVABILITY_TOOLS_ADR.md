# ADR: NaOS 系统观测工具套件架构与设计

- **状态**: Accepted（已实施）
- **日期**: 2026-12-20

> **目标**：基于 NaOS 现有能力体系，使用 Rust 构建一套统一、低开销、覆盖微内核全栈（内核调度/内存 + 用户态 VFS/Block/Network/IPC 服务）的系统观测与控制工具套件（`top` 及 `mpstat`/`vmstat`/`slabtop`/`iostat`/`iotop`/`svctop`/`perf top`），并分三阶段完整落地至 Phase 3，同时补齐 CPU Affinity、Nice（与 CFS 交互）及已发布服务列表观测能力。
>
> **相关文档**：
> - [`KERNEL_SYSTEM_METRICS_ADR.md`](KERNEL_SYSTEM_METRICS_ADR.md)
> - [`OBSERVATION_TOOLS.md`](OBSERVATION_TOOLS.md)
> - [`PROCESS_OBSERVATION_ADR.md`](PROCESS_OBSERVATION_ADR.md)
> - [`SMP_SCHEDULER_LOAD_BALANCING_ADR.md`](SMP_SCHEDULER_LOAD_BALANCING_ADR.md)

---

## 1. 背景与技术选型：为什么用 Rust 实现 `top` / `stat` / TUI

结论：**用 Rust 实现明显更简单、更安全，且更贴合 NaOS 现有技术栈。**

| 维度 | Rust 方案（推荐） | C++ / mlibc 方案 |
| :--- | :--- | :--- |
| **协议绑定** | `naos-idl` 已自动为 `idl/system/*.naidl` 生成强类型 Rust 绑定与编解码，且已有 `naos-memory`、`naos-runtime`、`servicekit` | 需手动管理 `MemoryObject` 映射、生命周期和手写 C++ 包装（如 `ps.cc` / `free.cc`） |
| **异步与定时** | 仓库已集成适配 NaOS epoll 的 `tokio` + `mio`，天然支持“定时采样 + 终端按键输入 + `SIGWINCH` + `ServiceDirectory.watch_publication`”多路复用 | 需手写 `epoll` + `timerfd` + `signalfd` 事件循环 |
| **TUI 渲染** | 引入开源 **`ratatui`（`default-features = false`，纯 Rust 无 OS 依赖）** + 约 200 行轻量 `AnsiBackend`（基于 `std::io::Write` 与已适配 NaOS 的 `libc`），直接获得双缓冲 diff 渲染与 `Table`/`Tabs`/`Gauge`/`Sparkline`/`Popup` 控件，无需移植 `crossterm` 或 `ncurses`，天然兼容 `consoled`（`libvterm` + `altscreen`）和串口 | 移植 `ncurses` 成本高；手写字符串拼接易出边界/转义 bug |
| **跨平台快测** | 按仓库规范，共享采集/差分/渲染逻辑可先在 Linux 上 `cargo test --locked --workspace` 秒级验证，再编译到 NaOS QEMU 验证 | 强绑定 NaOS mlibc 与系统头文件，宿主机单测不便 |

### 1.1 推荐 Crate 架构（置于 `naos/src/usr/rust/`）

```text
naos/src/usr/rust/
├── naos-obs/          # [库] 统一观测采集器、Delta 差分引擎、服务目录枚举、UUID→协议名映射
├── naos-tui/          # [库] 极薄终端后端（termios raw mode、winsize、ratatui AnsiBackend、CSI 按键解析）
└── naos-top/          # [可执行文件] 基于 ratatui 的多合一观测工具（主入口 /bin/top，支持多视图 Tab 及软链子命令）
```

> **设计原则**：`naos-obs` 与 `naos-tui` 保持平台中立核心，采样数据源抽象为 Trait（`TelemetrySource`），使所有差分计算、排序、筛选和 TUI 布局渲染都能在 Linux `cargo test` 中通过 Mock 数据完整测试。

---

## 2. 产品形态与核心功能

### 2.1 `top` 主界面与多视图设计

`top` 启动后默认进入交互式全屏 TUI（支持 `-b` 批处理模式用于串口/脚本，`-n <count>` 指定次数，`-d <sec>` 刷新间隔，`-p <pid>` 过滤进程，`-H` 线程模式）。

* **顶部摘要区（Header）**：
  * 系统运行时间（`uptime`）、Load Average（1m / 5m / 15m）、任务总数及状态分布（`R` / `S` / `Z`）。
  * CPU 汇总条（支持按 `1` 展开每核柱状图）：`us`、`sy`、`ir`（irq）、`sc`（scheduler）、`id`（idle）。
  * 内存摘要条：Total / Used / Free / Available / Shared / Kernel（Heap + Slab + PageTable + Stack）/ DMA Pinned。
* **主视图 Tab（数字键或 `Tab` 切换）**：
  1. **Processes / Threads（默认）**：PID/TID、PPID、STATE、CPU、PR/NI、AFFINITY、`%CPU`、`%MEM`、VIRT、RSS、SHR、IPC/s、IO R/W（Phase 3）、WAIT REASON（NaOS 特色：直接显示 `ipc-recv`/`futex`/`io` 等）、COMMAND。
  2. **Services（已发布服务视图）**：URI、Protocol 名称（UUID 自动解析）、Revision、Owner PID/Name、Publication ID、端点 IPC 速率/失败/超时（详见第 5 节）。
  3. **Memory / Slab（内存与分配器视图）**：Buddy 各阶空闲块、Slab 缓存 Top 排行（active/total/allocs/frees/failures）、VM 计数器（page faults、COW、TLB shootdowns）。
  4. **I/O & Devices（Phase 3）**：按挂载点显示 VFS 吞吐/缓存命中率、按块设备显示 IOPS/带宽/队列深度/busy%、按网卡显示 rx/tx 速率与丢包。
  5. **Hotspots / Profile（Phase 3）**：基于 `ProfileSession` 的轻量 `perf top` 实时热点函数视图。
* **交互按键**：
  * 排序：`P`（%CPU）、`M`（%MEM）、`I`（IPC/s）、`D`（Disk IO/s）、`T`（累计时间）。
  * 视图：`H`（进程/线程切换）、`1`（折叠/展开单核）、`c`（切换短名/完整 cmdline）、`/`（关键字过滤）。
  * 控制：`k`（发信号）、`r`（调整 `nice`）、`a`（修改 CPU `affinity` 掩码）、`q`（退出）。

### 2.2 独立命令行 `stat` 工具族（复用 `naos-obs`）

通过多入口二进制或子命令软链提供类 Unix 经典观测命令（均支持 `interval [count]` 周期输出与 `--json`）：

* `mpstat`：每核 CPU 利用率、中断/IPI、上下文切换、抢占、迁移、runqueue 等待时间。
* `vmstat`：内存页分类、page fault、COW、TLB shootdown、buddy/slab 变化率。
* `slabtop`：内核 Slab 缓存实时排行。
* `svcls` / `svctop`：列出与监控 `ServiceDirectory` 已发布服务。
* `iostat` / `iotop`（Phase 3）：块设备、VFS 挂载点与进程级实时 I/O。

---

## 3. CPU Affinity 接口设计

### 3.1 现状盘点
内核已经完整实现了底层亲和性机制：
* [`naos/src/kernel/scheduler.cc`](../naos/src/kernel/scheduler.cc) 已有 `scheduler::set_cpu_mask(thread_t*, cpu_mask_t)`，会校验掩码与在线 CPU 交集、加 `rq_lock`、调用调度器 `set_affinity`，若当前 CPU 被排除则触发 `migrate_affinity` 与 `request_reschedule`。
* [`naos/src/kernel/schedulers/completely_fair.cc`](../naos/src/kernel/schedulers/completely_fair.cc) 已维护红黑树 `subtree_affinity_mask`，支持 `O(log N)` 查找可迁移任务。
* **缺失部分**：尚未向用户态暴露协议/系统调用接口。

### 3.2 协议与权限设计
遵循 NaOS 原生能力边界（不新增按任意 PID 操作的裸 syscall，而是通过 `Process` 协议能力控制）：

1. **在 [`idl/system/process.naidl`](../idl/system/process.naidl) 新增方法**（需要新增协议权限位 `process_sched_control`）：
   ```idl
   // tid == 0 表示作用于该进程当前所有线程及后续新建线程的默认掩码；
   // tid != 0 表示仅作用于指定线程。
   method set_cpu_affinity @id(21) @rights(process_sched_control)
           @errors(EINVAL, ENOENT, EACCES) {
       u64 tid @id(1);
       u64 cpu_mask @id(2);
   } -> {
       u64 effective_mask @id(1);
   };

   method get_cpu_affinity @id(22) @rights(process_inspect)
           @errors(EINVAL, ENOENT) {
       u64 tid @id(1);
   } -> {
       u64 cpu_mask @id(1);
       u64 online_mask @id(2);
   };
   ```
2. **内核行为细节**：
   * 校验 `cpu_mask & online_cpu_mask != 0`，否则返回 `EINVAL`。
   * `effective_mask = cpu_mask & online_cpu_mask`（自动裁掉离线 CPU 位并回传给调用者）。
   * 进程自身持有的自引用 `Process` handle 默认授予 `process_sched_control`（允许进程绑核自己及子线程）；`SystemStatus.list_processes` 默认只返回 `process_inspect` 句柄，若观测工具（如 `top` 按 `a` 键）要改其他进程亲和性，需通过管理员权限路径获取带 `process_sched_control` 的句柄（或在 `SystemStatus` 单独定义 `system_status_process_control` 权限位，不污染普通只读观测）。
3. **mlibc POSIX 兼容层（可选同步补齐）**：
   * 实现 `sched_setaffinity` / `sched_getaffinity`（`pid == 0` 映射到当前进程 `Process` handle + `tid`），便于第三方工具和 Rust `libc` 调用。

---

## 4. Nice 优先级接口及与 CFS 调度器的交互设计

### 4.1 现状盘点
* [`naos/src/kernel/task.cc`](../naos/src/kernel/task.cc) 初始化 `static_priority = 125`、`dynamic_priority = 0`。
* [`naos/includes/kernel/task.hpp`](../naos/includes/kernel/task.hpp) 中 `cfs_thread_metadata` 的 `vtime_delta` 硬编码为 `100`。
* [`naos/src/kernel/schedulers/completely_fair.cc`](../naos/src/kernel/schedulers/completely_fair.cc) 在每 5ms 的 `schedule_tick()` 中执行 `data->vtime += data->vtime_delta;` —— **`dynamic_priority` 目前完全未接入 CFS 权重计算**。

### 4.2 Nice 与 NaOS CFS 的交互设计

1. **数值范围与存储**：
   * 采用标准 POSIX `nice` 范围 **`[-20, +19]`**，默认 `0`，直接存入 `thread_t::dynamic_priority`（`i8` 类型刚好覆盖，且已在 `ThreadStatus.dynamic_priority` 暴露）。
   * 数值越小优先级越高（`-20` 最高，`+19` 最低）。

2. **权重表与 `vtime_delta` 映射（核心算法）**：
   * 采用 Linux CFS 经典的 40 级几何权重表 `nice_to_weight[40]`（每级约 $1.25\times$ 比例，使得每差 1 级 nice 约带来 10% 的 CPU 份额差异）：
     * `nice = -20` → `weight = 88761`
     * `nice =   0` → `weight = 1024`（基准权重 `NICE_0_WEIGHT`）
     * `nice = +19` → `weight = 15`
   * **精度关键点**：当前 `vtime_delta = 100` 基准值太小（`100 * 1024 / 88761 = 1.15`，会导致 `-20..-17` 全部截断为 `1` 而无法区分）。
   * **方案**：将 `NICE_0_VTIME_DELTA` 从 `100` 提升至 **`1024`**（或 `4096`），并按比例同步放大 `completely_fair.cc` 中的常量：
     * `wakeup_credit`：`100` → `1024`
     * `max_vtime_credit`：`200` → `2048`
     * `max_vtime_lag`：`1000` → `10240`
   * 每个线程的虚拟时间步长由下式确定：
     $$\text{vtime\_delta}(\text{nice}) = \max\left(1,\; \left\lfloor \frac{\text{NICE\_0\_VTIME\_DELTA} \times \text{NICE\_0\_WEIGHT}}{\text{weight}(\text{nice})} \right\rfloor \right)$$
     * `nice = -20` → `vtime_delta = 12`（vtime 增长极慢，获得约 85x 于 nice 0 的 CPU 份额）
     * `nice =   0` → `vtime_delta = 1024`
     * `nice = +19` → `vtime_delta = 69905`（vtime 增长极快，主动让出 CPU）
   * *演进兼容*：若未来 `schedule_tick()` 从固定 tick 改为按真实运行纳秒 `delta_exec_ns` 推进 `vtime`，公式直接平滑演进为 `delta_vtime = delta_exec_ns * NICE_0_WEIGHT / weight(nice)`，无需改动用户态语义。

3. **动态修改 `nice` 时的调度器并发与状态处理**：
   * 新增 `scheduler::set_nice(thread_t *thread, i8 nice)`：
     1. 校验 `nice ∈ [-20, 19]`。
     2. 关中断并调用 `lock_thread_rq(thread)` 锁住线程所在 CPU 的 `rq_lock`。
     3. 更新 `thread->dynamic_priority = nice`；若属于 `completely_fair_scheduler`，重算 `thread->cfs_scheduler_data.vtime_delta`。
     4. **不回溯修改已有 `vtime`**（避免人为“倒拨时钟”引发饥饿或破坏红黑树有序性），新权重从下一个 tick 立即生效。
     5. 若 `thread` 处于 `ready` 状态且 `nice` 调低（优先级升高），可检查是否需要设置 `need_schedule`；若线程属于 `round_robin_scheduler`（实时类），保留 `static_priority` 语义，不覆盖 `calc_span`（或返回 `EOPNOTSUPP` 明确区分 RT 与 CFS）。
   * **进程级 `set_nice` 继承**：创建新线程（`clone`）或子进程（`fork`/`spawn`）时继承父线程的 `dynamic_priority` 与 `vtime_delta`。

4. **协议与权限设计**：
   * 在 [`idl/system/process.naidl`](../idl/system/process.naidl) 新增：
     ```idl
     // tid == 0 表示修改进程内所有 CFS 线程及默认 nice；tid != 0 仅修改指定线程。
     method set_nice @id(23) @rights(process_sched_control)
             @errors(EINVAL, ENOENT, EACCES, EOPNOTSUPP) {
         u64 tid @id(1);
         i32 nice @id(2);
     } -> {
         i32 effective_nice @id(1);
     };
     ```
   * **权限策略**：调高 `nice`（降低自身优先级）允许普通 `process_sched_control` 执行；调低 `nice`（提高优先级，尤其是 `< 0`）需具备特权位（如 `process_sched_elevate`），防止普通用户进程把自己设为 `-20` 饿死系统服务。

---

## 5. 如何查看已发布的服务列表（ServiceDirectory 观测设计）

### 5.1 现有协议已经支持什么
[`idl/system/service_directory.naidl`](../idl/system/service_directory.naidl) 已经提供了完整的观测原语：
* **`ServiceDirectory.list(offset, requested_bytes, buffer)`** / **`list_prefix(offset, requested_bytes, prefix, buffer)`**：分页枚举当前命名空间视图下所有已发布的 URI（如 `naos://kernel/...`、`naos://system/...`、`naos://service/...`）。
* **`ServiceDirectory.inspect_publication(uri)`**（需 `service_directory_observe` 权限）：返回 `PublicationSnapshot`，包含：
  * `publication_id`（单调发布代际号，可判断服务是否重启过）
  * `kind`、`binding`（例如 listener vs 直接注册的 KernelView/资源）
  * `protocol_uuid`、`revision`、`features`
  * `owner_pid`、`owner_instance`（直接关联到进程表）
* **`ServiceDirectory.watch_publication(uri, observed_publication_id)`**：事件驱动监听某服务发布/重启/下线，无需高频轮询。

### 5.2 如何呈现在观测工具中（`svcls` / `top` 的 Services Tab）
1. **数据关联流程**：
   * 调用 `list_prefix("naos://")` 拿到全部 URI 列表；
   * 对每个 URI 调用 `inspect_publication(uri)`（Phase 2 可选加批量快照 `list_publications` 消除 N+1 IPC）；
   * 用 `owner_pid` + `owner_instance` 与进程快照表做 Join，直接展示服务背后的进程名、CPU%、RSS、线程数；
   * **UUID 自动反解为可读协议名**：在 `naos-idl` 代码生成阶段，自动生成一份 `pub const PROTOCOL_REGISTRY: &[([u8; 16], &str)]` 静态查找表，把 `79161b22-...` 自动渲染为 `SystemStatus`、`Vfs`、`BlockDevice` 等人类可读名。
2. **Phase 2/3 增强（可选）**：
   * 在 `initd` 暴露只读观测接口（例如 `naos://system/initd/status`），补充“配置了但未启动/正在重启/重启次数”的托管服务健康状态，与 `ServiceDirectory` 的在线发布列表互补。
   * 结合内核 `NA_SYSCALL_PROTOCOL_ENDPOINT_METRICS_GET` 展示各服务监听端点的 IPC 吞吐、排队延迟与失败率。

---

## 6. 分阶段实施路线图（Phase 1 → Phase 3）

### Phase 1：零内核改动，快速交付可用 MVP（Rust 观测底座 + `top` / `mpstat` / `slabtop` / `svcls`）

**目标**：在不修改内核 ABI 的前提下，验证 Rust TUI、采样差分引擎与现有协议的端到端闭环。

* **工程交付**：
  1. 新建 `naos-obs` crate：封装 `SystemStatus.get`、`read_cpus`、`list_processes`、`Process.get_status`/`list_threads`/`get_command_line`、`SystemInfo.get`、`ServiceDirectory.list_prefix`/`inspect_publication`；实现按 `(pid, instance_id)` 对齐的 Delta 差分引擎与 `cmdline` 本地缓存；在 `naos-idl` 中生成 UUID → 协议名映射表。
  2. 新建 `naos-tui` crate：实现 `termios` raw mode RAII 守护、`TIOCGWINSZ`/`SIGWINCH` 自适应、`ratatui::backend::Backend` 的纯 ANSI 实现（`AnsiBackend`，Linux/NaOS 共用）及轻量 CSI 按键解析器。
  3. 新建 `naos-top` crate（依赖 `ratatui` `default-features = false`，安装为 `/bin/top` 及软链 `mpstat`/`slabtop`/`svcls`）：
     * 支持交互模式与 `-b` 批处理模式（适配 headless 串口）。
     * 基于 `ratatui` 的 `Table`/`Tabs`/`Gauge`/`Sparkline` 实现 Processes/Threads、Services、Memory/Slab 三个 Tab，支持排序、过滤、单核展开。
* **验收标准**：
  * Linux `cargo test --locked --workspace` 覆盖差分引擎、排序、TUI 布局单测。
  * NaOS QEMU 图形窗口与 headless `-n` 串口下均可稳定运行 `top`、`top -b -n 2`、`svcls`，无闪烁、退出后终端状态完整恢复。

---

### Phase 2：补齐内核观测缺口、消除 N+1 开销、落地 Affinity & Nice/CFS

**目标**：解决高频刷新的性能与采样一致性问题，补齐 Load Average 与调度控制能力（Affinity + Nice）。

* **内核与 IDL 改动**：
  1. **批量快照**：在 [`idl/system/system_status.naidl`](../idl/system/system_status.naidl) 新增 `SystemStatus.read_process_snapshot`（写入调用方 `MemoryObject`，统一 `sample_time_ns`），显著降低 `top` 自身 CPU 开销。
  2. **调度与状态指标**：
     * 内核定时器每 5 秒采样各核 `runqueue_length` 计算定点数 EWMA `load_avg_1m/5m/15m`，加入 `SystemStatus`。
     * 在 `ProcessStatus` 补充按状态拆分的线程数（`running_threads` / `sleeping_threads` / `zombie_threads`）。
  3. **CPU Affinity**：在 [`idl/system/process.naidl`](../idl/system/process.naidl) 新增 `set_cpu_affinity` / `get_cpu_affinity`，接入现有 `scheduler::set_cpu_mask`；mlibc 同步补齐 `sched_setaffinity`/`sched_getaffinity`。
  4. **Nice 与 CFS 权重**：
     * 调整 [`naos/src/kernel/schedulers/completely_fair.cc`](../naos/src/kernel/schedulers/completely_fair.cc) 基准 `NICE_0_VTIME_DELTA = 1024` 并接入 40 级权重表；
     * 实现 `scheduler::set_nice` 与 `Process.set_nice` 协议方法；
     * 线程/进程创建继承 `dynamic_priority` 与 `vtime_delta`。
  5. **服务批量快照（可选）**：`ServiceDirectory.list_publications` 一次性返回已发布服务元信息。
* **用户态升级**：
  * `naos-obs` 切换使用 `read_process_snapshot`；`top` 顶部显示真实 `load average` 和 `Tasks` 状态分布；交互模式启用 `r`（改 nice）、`a`（改 affinity）、`k`（发信号）。
* **验收标准**：
  * 内核/用户态冒烟测试验证：两个 CPU-bound 线程分别设 `nice = 0` 与 `nice = +10` 时，CPU 时间比符合权重预期；绑核到单核后 `ThreadStatus.cpu_id` 严格收敛到目标核。
  * `top` 在多进程负载下刷新耗时与自身 CPU 占比明显下降。

---

### Phase 3：打通微内核全域观测（VFS / Block / Network / Profile）

**目标**：把观测视野从内核扩展到用户态驱动与文件系统服务，完成 `iotop`、`iostat`、`iftop` 与 `perf top`。

* **用户态服务与 IDL 改动**：
  1. **VFS 观测扩展（[`idl/system/vfs.naidl`](../idl/system/vfs.naidl) + `vfsd`）**：
     * 新增 `Vfs.list_mounts`（返回所有活跃 `mount_id`、挂载路径、设备/文件系统类型）。
     * 新增只读、非破坏性的 `Vfs.read_process_io_snapshot`（需 `vfs_inspect` 权限，返回当前所有活跃进程的累计 `read_bytes`/`write_bytes`，不再受限于 `parent_pid` 和 `reaped`）。
  2. **块设备只读发现**：确认 `BlockDevice.get_metrics` 可通过 `ServiceDirectory` / `PciBlockDeviceCatalog` 以只读 `block_inspect` 权限访问，不干扰文件系统租约。
  3. **网络设备指标（[`idl/system/network_device.naidl`](../idl/system/network_device.naidl)）**：
     * 新增 `NetworkDeviceMetrics` 与 `NetworkDevice.get_metrics`（`rx_packets`、`rx_bytes`、`rx_drops`、`rx_errors`、`tx_packets`、`tx_bytes`、`tx_drops`、`tx_errors`、`queue_depth`）。
  4. **热点剖析接入**：在 `naos-obs` 封装 [`idl/system/profile_session.naidl`](../idl/system/profile_session.naidl) 与 `naos-symbols`，实现周期性读取采样批次并做符号解析。
* **用户态升级**：
  * `top` 进程表新增 `IO R/s`、`IO W/s` 列；开启 **I/O & Devices** Tab 与 **Hotspots（perf top）** Tab。
  * 交付 `iostat`、`iotop`、`vmstat`（含 VFS 缓存命中率）完整工具链。
* **验收标准**：
  * 在 QEMU 中运行磁盘读写压力测试时，`iotop` 与 `top` I/O 列能准确归因到对应进程，`iostat` 显示块设备 IOPS、带宽与 `busy%`。
  * `perf top` 视图可针对目标进程实时输出 Top 热点函数名与采样占比。

---

## 7. 关键风险与待确认事项

1. **特权控制边界**：`top` 按 `k`（发信号）、`r`（调负 `nice`）、`a`（改他人亲和性）时，建议通过独立的管理员能力（如 `system_status_process_control`）授权，避免普通只读观测能力越权。
2. **与 SMP 自动负载均衡协同**：结合 [`SMP_SCHEDULER_LOAD_BALANCING_ADR.md`](SMP_SCHEDULER_LOAD_BALANCING_ADR.md)，在自动负载均衡逐步启用前后，`affinity` 接口和 `top` 单核视图都可以直接用来验证迁移与负载分布。
3. **二进制体积控制**：`naos-top` 采用多入口软链（类似 BusyBox 模式）打包为单个 Rust 二进制，在 `Cargo.toml` 现有 `lto = true` + `strip = "symbols"` 配置下可避免重复链接 `tokio`/`std` 导致的根文件系统膨胀。
