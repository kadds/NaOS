# ADR: NaOS 进程间通信（IPC）端到端性能优化架构决策

- **状态**：Accepted（已实施）
- **日期**：2026-12-30
- **适用范围**：NaOS x86-64 内核（syscall 入口、FPU、分页/PCID、VM、调度器、`kobject`、`epoll`、IPC 适配层）、`naos/libipc`、用户态 `naos-sys` / `naos-idl` / `naos-memory` / `naos-runtime` / `servicekit`、NaOS Mio 后端及高频系统服务（`vfsd` / `exfatd` / `ext4d` / `pcied` / `netd`）
- **相关文档**：
  - [总体架构](ARCHITECTURE.md)
  - [Capability 与 Invocation ADR](OBJECT_CALL_ADR.md)
  - [内核基础组件性能设计 ADR](KERNEL_FOUNDATION_PERFORMANCE_ADR.md)
  - [MemoryObject 共享页 ADR](MEMORY_OBJECT_SHARING_ADR.md)
  - [数据面测量记录（W7）](DATAPLANE_MEASUREMENTS.md)
  - [IPC 性能优化实测记录](IPC_PERFORMANCE_MEASUREMENTS.md)
  - [虚拟设备与 POSIX IPC ADR](SPECIAL_DEVICES_AND_IPC_ADR.md)

---

## 1. 背景、现状量化画像与目标

### 1.1 背景

NaOS 是微内核风格的用户态服务操作系统：文件系统（`vfsd` / `exfatd` / `ext4d` / `tmpfsd`）、设备驱动（`pcied` / `virtioblkd` / `nvmed`）、网络（`netd`）、终端（`ttyd` / `consoled` / `gettyd`）与虚拟设备（`vdevd`）全部运行在独立地址空间中，通过 `ProtocolEndpoint`（`Invocation/Responder`）、`RawChannel` 与 `MemoryObject` 进行通信。

在完成 [KERNEL_FOUNDATION_PERFORMANCE_ADR.md](KERNEL_FOUNDATION_PERFORMANCE_ADR.md) 的容量/结构首期改造与 [DATAPLANE_MEASUREMENTS.md](DATAPLANE_MEASUREMENTS.md) 的 Linux UDS 基线测量后，对当前 NaOS **真实 guest 端到端 IPC 路径**的源码级剖析暴露出五类叠加性瓶颈：

### 1.2 单次 NaOS RPC 开销全景分解（现状）

以一次携带单个 64 KiB `MemoryObject` 的**异步服务 RPC**（`Client::invoke` → `Server::next` → `with_read/write_memory` → `Request::respond` → `take_response`）为例：

| 开销维度 | 当前实测/源码统计 | 关键根因定位 |
| :--- | :--- | :--- |
| **系统调用总数** | **18–26 次 / RPC**<br>（纯空控制面异步 RPC 亦需 **11–16 次**） | 每次异步 RPC 对临时 `Invocation` 做 `epoll_ctl(ADD/DEL)` + 自我 `wake_registration`（`_na_channel_send` + 2×`_na_channel_receive`）；`memory_transfer` 背靠背调用 2 次 `_na_handle_get_info`；服务端 `request_from_incoming` 与 `validate_memory` 重复调用 `_na_handle_get_info`；`subspan` 每次 `duplicate + restrict + close` |
| **单次 syscall 硬件开销** | 每次陷入/退出执行完整 **`XSAVE` + `XRSTOR`** | 内核已开启 `-mno-sse -mno-sse2 -mno-avx`（[CMakeLists.txt](../naos/src/kernel/CMakeLists.txt#L23-L26)），但 [klib.S](../naos/src/kernel/arch/klib.S#L163-L202)、[interrupt.S](../naos/src/kernel/arch/interrupt.S#L37-L60)、[exception.S](../naos/src/kernel/arch/exception.S#L43-L65) 仍对每次 syscall/IRQ/异常无条件执行全掩码 `XSAVE/XRSTOR` |
| **地址空间切换与 TLB** | 每次跨进程切换**全量清空非全局 TLB** | [paging.cc](../naos/src/kernel/arch/paging.cc#L491-L495) 直接 `movq base, %cr3`，未启用 PCID；多跳 I/O（`app → vfsd → exfatd → pcied`）单次请求触发 6–8 次 CR3 重载 |
| **内核内存拷贝** | **回复路径高达 4 次拷贝**（+用户态 `to_vec()` 共 5 次） | `responder_reply` 拷入内核 vector（#1）→ [invocation_core.cc](../naos/libipc/src/invocation_core.cc#L398-L403) 再分配并 `memcpy`（#2，冗余）→ [invocation_state.cc](../naos/src/kernel/ipc/invocation_state.cc#L761-L770) `claim_result` 再分配并 `memcpy`（#3，冗余）→ `usercopy::copy_to`（#4） |
| **内核堆分配与全局锁串行** | **10–15 次 slab/堆分配释放** + **全系统单一互斥锁串行化** | 新建 `invocation_object` 的 `readiness_watchers_` 容量为 0，首次 `epoll_ctl(ADD)` 必然抢占全系统唯一的 `global_readiness_allocation_lock`（[kobject.cc](../naos/src/kernel/kobject.cc#L9-L95)）；每次 submit/commit 抢占全局 `invocation_core_domain_lock`（[invocation_state.cc](../naos/src/kernel/ipc/invocation_state.cc#L54-L55)）及 3 个全局原子 CAS 计数（[invocation.cc](../naos/src/kernel/ipc/invocation.cc#L33-L35)） |
| **数据面 VM / 缺页** | **每次 64 KiB I/O 触发 16 次 `#PF` + 同步 TLB Shootdown** | [server.rs](../naos/src/usr/rust/servicekit/src/server.rs#L1392-L1427) 每次 I/O 临时 `memory_map` + `memory_unmap`；[vm.cc](../naos/src/kernel/mm/vm.cc#L1424-L1551) 不做共享页 PTE 预填充（no prefault）；`unmap` 触发 `SMP::flush_tlb(active_cpu_mask, ...)` |
| **多连接服务端复杂度** | **$O(Q \times E)$ 无效 syscall** + **$O(N)$ 线性查找** | [server.rs](../naos/src/usr/rust/servicekit/src/server.rs#L1759-L1780) `pending_requests` 非空时每出队 1 条就重扫全部 $E$ 个端点；Mio [mod.rs](../naos/third_party/mio/src/sys/naos/mod.rs#L197-L201) 对 `Vec<Registration>` 线性扫描 |
| **KernelView 调用开销** | 额外 **2 次内核线程切换** + 全局队列锁 | [invocation.cc](../naos/src/kernel/ipc/invocation.cc#L1575-L1616) 将所有 `NA_BINDING_KERNEL_VIEW`（含纯内存快查询）统一扔给 4 线程 `ipc-dispatch` 异步队列 |

### 1.3 核心目标与量化验收门槛

所有性能收益均以 **NaOS Guest 内交错 A/B 实测**为唯一判据（Release 构建、KASAN 关闭、固定 KVM + 1/2/4 vCPU 配置，遵循 [KERNEL_FOUNDATION_PERFORMANCE_ADR.md](KERNEL_FOUNDATION_PERFORMANCE_ADR.md#性能证据与判定方法) 方法论）：

| 目标编号 | 指标项 | 目标基准（相对 Phase 0 基线） |
| :--- | :--- | :--- |
| **G1** | 单跳同步空控制面 RPC（0B / 64B，QD=1）P50 / P99 延迟 | **降低 ≥ 65%**（Syscall 次数从 ≥ 10 降至 **2 次**） |
| **G2** | 单跳异步控制面 RPC（Tokio + `servicekit`，QD=1）P50 / P99 延迟 | **降低 ≥ 55%**（Syscall 次数从 11–16 降至 **≤ 5 次**） |
| **G3** | 64 KiB `MemoryObject` 数据面 RPC（QD=1 / QD=4）单请求延迟与吞吐 | 稳态 `#PF` 降至 **0**、单次 I/O `map/unmap` 与 TLB shootdown 降至 **0**；延迟 **降低 ≥ 50%**、QD=4 吞吐 **提升 ≥ 2.0x** |
| **G4** | 多连接高并发扇入（64 客户端 → 1 服务端，4 vCPU）吞吐与扩展性 | 消除全局锁串行化与 $O(Q \times E)$ 退化；4 vCPU 并发吞吐相对 1 vCPU **扩展比 ≥ 2.5x** |
| **G5** | 高频 `KernelView` 调用（`ServiceDirectory.resolve` 等非阻塞方法）P99 | **降低 ≥ 70%**（消除 `ipc-dispatch` 线程切换） |

### 1.4 非目标与必须保持的架构不变式

**非目标（Out of Scope）**：
- 不引入内核 `wait_many` / `select` 系统调用；内核 readiness 继续严格只通过 `epoll` 暴露。
- 不把文件系统、块设备或网络协议栈迁回内核态。
- 不破坏 NaOS 与 Linux 宿主机 `servicekit` 的行为等价性与协议契约（Linux 端必须同步支持对应的安全/功能契约测试）。
- 不允许任何性能优化削弱 Capability 权限检查、范围衰减、W^X、`MOVE` 事务回滚或 `close` 与并发 `lookup` 的线性化语义。

**必须保持的架构不变式**：
1. **`libipc` 边界不变**：通道与 Invocation 的传输无关状态机留在 `naos/libipc`，通过 `naos/ipc_core.h` C ABI 暴露；内核和 Linux Rust 适配器不得绕过 C ABI 重复实现队列/生命周期逻辑。
2. **Bootstrap 契约不变**：不新增服务专用 bootstrap capability；所有共享缓冲会话均通过协议方法在正常服务连接上协商。
3. **单调句柄与原子事务不变**：进程内句柄单调分配、资源转移全部遵循 prepare → commit/rollback 原子性、`EFAULT` 或满表时无半提交状态与句柄泄漏。
4. **双阶段测试纪律不变**：跨平台 Rust 变更先通过 Linux `cargo test --locked --workspace`，再以固定 NaOS Rust 工具链在 QEMU guest 中验证。

---

## 2. 总体架构与分期演进路线

```mermaid
flowchart LR
    subgraph Before["优化前热路径 (18~26 syscalls + 16 #PF + 全局锁)"]
        B1["Client: subspan(dup+restrict)<br/>+ 2x handle_get_info"]
        B2["invoke_submit<br/>(XSAVE + 全局domain锁 + 堆分配)"]
        B3["epoll_ctl ADD/DEL + wake_send/recv<br/>(全局readiness互斥锁)"]
        B4["Server: O(Q*E) drain + 2x get_info<br/>+ map + 16x #PF + unmap(TLB IPI)"]
        B5["responder_reply + take_result<br/>(4x 载荷拷贝 + 无PCID全刷TLB)"]
        B1 --> B2 --> B3 --> B4 --> B5
    end

    subgraph After["优化后热路径 (2~5 syscalls + 0 #PF + 无全局锁)"]
        A1["Client: 预注册Session Region<br/>(0 dup/restrict/get_info)"]
        A2["同步: INVOKE_CALL (1 syscall)<br/>异步: ClientEnd完成队列 (0 epoll_ctl)"]
        A3["内核: 无XSAVE + Per-CPU Credit<br/>+ Inline Watcher + 零冗余拷贝 + PCID"]
        A4["Server: O(1) Mio Slab + 持久映射切片<br/>(0 map/unmap, 0 #PF, 0 TLB IPI)"]
        A5["Direct Handoff / 按需 SPSC Ring"]
        A1 --> A2 --> A3 --> A4 --> A5
    end
```

### 分期交付矩阵

| 阶段 | 优先级 | 主题 | ABI 影响 | 核心交付物 | 退出/验收门槛 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Phase 0** | **P0** | Guest 原生基准与观测基线 | 无 | `ipc-bench` guest 基准工具、6 场景负载矩阵、自动化 `vcon` 采集脚本 | 产出可复现的 Release/KVM 1/2/4 vCPU 基线报告（含 5 类内核直方图 + 硬件事件统计） |
| **Phase 1** | **P0** | 零 ABI 改动热路径减重（Quick Wins） | 无（仅可选增量 flag `NA_MEMORY_MAP_POPULATE`） | ① 按需 FPU/XSAVE 切换；② `kobject` inline watcher 去全局锁；③ `libipc` 回复零冗余拷贝 + SBO；④ `servicekit`/Mio 冗余 syscall 与 $O(Q \times E)$ 清理 + `eventfd` Waker；⑤ Per-CPU 全局预算分片；⑥ 共享映射 PTE 预填充与 `epoll` 单次扫描 | 全部 6 项独立提交、独立 A/B；纯控制面异步延迟下降 ≥ 35%，64 KiB `#PF` 降至 0，64 连接扇入无全局锁争用 |
| **Phase 2** | **P0** | 硬件加速与组合快路径系统调用 | 增量兼容（新增 syscall 65+，旧 ABI 保留） | ① x86-64 PCID + 定向失效；② `NA_SYSCALL_INVOKE_CALL` 同步合并调用；③ 异步 `ClientEnd` 完成队列（免 per-RPC `epoll_ctl`）；④ 内核控制对象合并布局与 Per-CPU 缓存 | 达标 **G1**（同步 RPC ≤ 2 syscall，延迟 -65%）与 **G2**（异步 RPC ≤ 5 syscall，延迟 -55%） |
| **Phase 3** | **P1** | 持久数据面会话与 KernelView 同步直执 | 协议增量方法（向后兼容旧 `MemoryView` 路径） | ① `servicekit` 会话级预注册共享内存池（NaOS/Linux 双端）；② `exfatd`/`ext4d`/`pcied`/`vfsd`/`netd` 接入；③ 非阻塞 `KernelView` 同步直执快路径 | 达标 **G3**（稳态 0 `map/unmap`、0 TLB shootdown、QD=4 吞吐 ≥ 2.0x）与 **G5**（KernelView P99 -70%） |
| **Phase 4** | **P2** | 调度直切与门禁驱动的 SPSC Ring | 可选运行参数 / 专用数据面传输 | ① `INVOKE_CALL` / `responder_reply` 同核 Direct Handoff 与可配置 `idle_spin_us`；② 满足 G3 门禁后，为高 IOPS/包率点对点驱动接入 `libipc` SPSC Ring + `eventfd` 门铃合并 | 4 vCPU 扇入达标 **G4**；高 QD 块/网络微基准相对 Phase 3 再获 ≥ 15% P99 或 CPU 成本收益 |

---

## 3. Phase 0：Guest 原生 IPC 基准与可观测性基线

### 3.1 复用现有内核观测资产

NaOS 内核已提供以下低开销观测设施，本 PRD 禁止在热路径添加逐次日志打印，统一复用现有计数器：
- **端点级延迟直方图**：通过 `NA_SYSCALL_PROTOCOL_ENDPOINT_METRICS_CONTROL(handle, NA_IPC_METRICS_HISTOGRAMS_ENABLE)` 与 `NA_SYSCALL_PROTOCOL_ENDPOINT_METRICS_GET` 采集 `ROUND_TRIP`、`QUEUE_WAIT`、`RECEIVER_WAKEUP`、`MESSAGE_COPY`、`CAPABILITY_TRANSFER` 五类直方图（[invocation.cc](../naos/src/kernel/ipc/invocation.cc#L885-L905)）。
- **每 CPU 与系统指标**：采集 `ipc_calls`、`ipc_sends`、`ipc_receives`、`ipc_replies`、`ipc_bytes_copied`、`context_switches`、`voluntary_switches`、`tlb_shootdown` 与 `page_fault` 计数。
- **补齐两项诊断计数（仅观测、不改逻辑）**：
  1. 每 CPU `syscall_count` 按 syscall 号统计（或轻量化汇总计数），用于校验每次 RPC 的实际 syscall 次数；
  2. 每 CPU `memory_object_shared_faults` 与 `fpu_xsave_count` 计数，用于直接验证 Phase 1 的 XSAVE 与 Prefault 消除效果。

### 3.2 新增 Guest 原生微基准套件（`ipc-bench`）

新增 opt-in 用户态基准二进制 `/bin/ipc-bench`（Rust，基于 `servicekit` 与 `naos-idl`，不进默认 `init` 路径，通过 `util/vcon.py exec` 驱动）：

| 场景 ID | 负载模型 | 参数组合 | 必报指标 |
| :--- | :--- | :--- | :--- |
| **B1** | 同步控制面 Ping-Pong | 0 B / 64 B / 1024 B；1 vCPU & 4 vCPU；单进程线程对 vs 双进程 | P50 / P95 / P99（µs）、Calls/s、Syscalls/call、XSAVE/call、5 类内核直方图 |
| **B2** | 异步控制面（Tokio + `servicekit`） | QD = 1 / 4 / 16 / 64；0 B / 64 B | 同上 + `epoll_ctl` 次数/call、`epoll_wait` 次数/call |
| **B3** | `MemoryObject` 数据面（模拟 `ramdiskd`/`virtioblkd`） | 4 KiB / 64 KiB；QD = 1 / 4 / 16；临时 `MemoryView` vs 预注册 Session Region | 吞吐（MiB/s）、单请求耗时、`#PF`/req、`memory_map/unmap`/req、TLB shootdown IPI/req |
| **B4** | 多连接高并发扇入（模拟 `vfsd`） | $E \in \{1, 16, 64\}$ 客户端连接同时突发提交；1 / 2 / 4 vCPU | 总吞吐、P99 尾延迟、空闲端点 `WOULD_BLOCK` 空读次数 |
| **B5** | `KernelView` 高频调用 | 连续 10,000 次 `ServiceDirectory.resolve` & `HandleInfo` | P50 / P99、`context_switches`/call |
| **B6** | 真实端到端多跳 I/O | 通过 POSIX `pread`/`pwrite` 访问 `tmpfsd` / `exfatd` / `ext4d`（4 KiB / 64 KiB 顺序与随机） | 应用可见吞吐与延迟，验证微基准收益确实传导至真实系统调用 |

### 3.3 验收规程

- 每次变更必须在同一宿主机、同一 QEMU/KVM 参数（`-cpu host` 或固定型号、2 vCPU 与 4 vCPU、512 MiB、`CMAKE_BUILD_TYPE=Release`、`NAOS_KASAN_SHADOW=OFF`）下执行**交错 A/B**（Base → Cand → Base → Cand，至少 5 轮，每轮预热后采样 ≥ 5,000 次调用）。
- 同时记录开启直方图与关闭直方图两组数据，隔离采样自身开销。

---

## 4. Phase 1：零 ABI 变更热路径减重详细设计

### 4.1 按需 FPU/SSE 上下文保存（消除 syscall/IRQ/异常无条件 `XSAVE/XRSTOR`）

#### 问题根因
内核全局编译选项已强制禁用 SSE/AVX（[CMakeLists.txt](../naos/src/kernel/CMakeLists.txt#L25)：`-mno-sse -mno-sse2 -mno-avx`），且整个内核无任何浮点/向量热路径使用，但 [klib.S](../naos/src/kernel/arch/klib.S#L163,L202)、[interrupt.S](../naos/src/kernel/arch/interrupt.S#L37,L60)、[exception.S](../naos/src/kernel/arch/exception.S#L43,L65) 在每次进入内核时均无条件调用 `save_sse_context()`（`XSAVE`），返回用户态前均调用 `load_sse_context()`（`XRSTOR`）。

#### 详细方案
采用 **Switch-Only Eager FPU**（Linux 4.x+/5.x 现代 x86-64 标准模式，避免老式 `CR0.TS` + `#NM` 异常开销，同时让 syscall/IRQ/异常零 FPU 开销）：

1. **核心不变式**：
   - 只要同一个用户态线程在当前 CPU 上执行 syscall、处理硬件中断或处理 `#PF` 等异常后**直接返回同一线程的用户态**，硬件 XMM/x87 寄存器从未被内核触碰，因此**既不需要 `XSAVE` 也不需要 `XRSTOR`**。
   - 仅当**发生线程上下文切换**（且切出或切入用户态线程）或**显式读写 FPU 状态**时才执行 `XSAVE`/`XRSTOR`。

2. **状态字段**（`arch::task::register_info_t`，[naos/includes/kernel/arch/task.hpp](../naos/includes/kernel/arch/task.hpp)）：
   - 保留 `void *sse_context`（4 KiB 对齐 XSAVE 区域）与 `bool sse_saved`（定义：`true` 表示最新 FPU 状态在内存 `sse_context` 中且硬件寄存器尚未加载；`false` 表示最新状态就在当前运行 CPU 的硬件寄存器中）。
   - 新创建的用户态线程初始化 `sse_saved = true`（初始干净 XSAVE 镜像在内存中）。

3. **入口/出口改动**：
   - **[klib.S](../naos/src/kernel/arch/klib.S)**：删除 `_sys_call` 入口的 `callq save_sse_context`；出口处仅检查 `if (unlikely(current->register_info->sse_saved))` 才调用 `load_sse_context()`（可用内联快速汇编判断 `sse_saved` 字节，99% 未发生切换的短 syscall 直接跳过函数调用与 `XRSTOR`）。
   - **[interrupt.S](../naos/src/kernel/arch/interrupt.S)** 与 **[exception.S](../naos/src/kernel/arch/exception.S)**：删除入口 `callq save_sse_context`；返回用户态前同样仅在 `sse_saved != 0` 时调用 `load_sse_context()`。

4. **四个必须显式保存的边界点（完整性清单）**：
   - **线程切换**（[task.cc](../naos/src/kernel/task.cc#L4509) `switch_thread(old, new_task)`，此时已关中断）：
     - 若 `old != new_task` 且 `old->register_info->sse_context != nullptr && !old->register_info->sse_saved`：执行 `XSAVE` 保存 `old` 的寄存器状态并置 `old->register_info->sse_saved = true`（确保 `old` 随后可安全迁移到任意其他 CPU！）。
     - 若 `new_task` 是内核线程（`sse_context == nullptr`），不执行 `XRSTOR`；若 `new_task` 是用户态线程且 `sse_saved == true`，可延后到其返回用户态前（`_sys_ret` / `return_code_interrupt` / `return_code`）执行 `load_sse_context()`——若 `new_task` 唤醒后立刻又阻塞切换（如连续等锁），连 `XRSTOR` 也可省去！
   - **信号投递**（[task.cc](../naos/src/kernel/task.cc#L4822) 构造 `ucontext` / `fpstate` 前）：在关中断区调用 `save_sse_context()`，确保 `sse_context` 是最新硬件值后再 `memcpy` 至用户态信号帧。
   - **`sigreturn`**（[syscall/task.cc](../naos/src/kernel/syscall/task.cc#L617)）：保持将用户态恢复的 `sse_state` 写入 `sse_context` 并置 `sse_saved = true`，返回用户态时出口快速路径会自动 `XRSTOR`。
   - **`fork` / `clone` 与调试会话读寄存器**：在复制父线程 `register_info->sse_context` 给子线程之前，以及 `debug_session` 读取目标线程浮点寄存器前，先调用 `save_sse_context()`（对已换出的非当前线程其 `sse_saved` 必为 `true`，直接读内存即可）。

5. **安全防线**：
   - 在 `CMakeLists.txt` 增加 `-mgeneral-regs-only`（或检查编译产物反汇编，确保内核 `.text` 除 `save_sse_context`/`load_sse_context`/`_check_sse`/`_enable_sse` 外不存在任何 `xmm`/`ymm`/`x87` 指令）。
   - 优化 `XSAVE` 掩码：当前 `_check_sse` 仅开启 `XCR0 = 0x3`（x87 + SSE），`XSAVE` / `XRSTOR` 的 `EDX:EAX` 改用 `0x00000000:0x00000003`（并在支持 `XSAVEOPT` 时优先 `XSAVEOPT`，利用硬件 modified-tracking 跳过未脏部件）。

---

### 4.2 消除 `kobject` 全局 `global_readiness_allocation_lock` 与内联 Watcher 槽位

#### 问题根因
[kobject.cc](../naos/src/kernel/kobject.cc#L9-L95) 中，所有 `kobject` 共享同一把全局互斥锁 `global_readiness_allocation_lock()` 来保护 `readiness_watchers_` 扩容；每次 RPC 新建的 `invocation_object` 初始容量为 0，首次 `epoll_ctl(ADD)` 必然抢全局锁 + 堆分配。

#### 详细方案
修改 [kobject.hpp](../naos/includes/kernel/kobject.hpp#L145-L160) 与 [kobject.cc](../naos/src/kernel/kobject.cc)：

```cpp
// kobject 私有成员改造
static constexpr u8 inline_readiness_watcher_capacity = 2;
struct readiness_watcher
{
    readiness_sink *sink = nullptr;
    u64 token = 0;
};
readiness_watcher inline_watchers_[inline_readiness_watcher_capacity]{};
u8 inline_watcher_count_ = 0;
bool overflow_watchers_active_ = false;
freelibcxx::vector<readiness_watcher> readiness_watchers_; // 仅当 watcher > 2 时才按需分配
```

1. **热路径（watcher 数 ≤ 2，覆盖 > 99.9% 的 `Invocation` / `Responder` / `Endpoint` / `Pipe`）**：
   - `add_readiness_watcher` 仅获取对象自身的 `readiness_lock_`（自旋锁，纳秒级），检查去重后直接写入 `inline_watchers_[inline_watcher_count_++]`，**零堆分配、零全局互斥锁、零内存释放**。
   - `remove_readiness_watcher` 直接在 `inline_watchers_` 中 swap-remove（若溢出表为空），O(1) 完成。
   - `notify_readiness` 遍历 `inline_watchers_[0..inline_watcher_count_)`，缓存局部性极佳（与 `kobject` 在同一/相邻缓存行）。
2. **冷路径（watcher 数 > 2，极少数被 3 个以上 `epoll` 同时监听的共享对象）**：
   - 将单一 `global_readiness_allocation_lock()` 替换为 **64 桶分片互斥锁数组**（按 `hash(this) & 63` 索引），在桶锁外准备新 `vector` 后切入 `readiness_lock_` 发布，彻底消除全系统串行化。
3. **锁序保持不变**：`bucket_alloc_lock` → `readiness_lock_` → `sink->on_readiness_change`（即 `epoll::lock_`），与原有顺序完全一致。

---

### 4.3 消除回复路径 2 次内核冗余拷贝与小消息 SBO

#### 问题根因
1. 回复写入：[invocation.cc](../naos/src/kernel/ipc/invocation.cc#L1980-L2011) `responder_reply` 分配 `vector` 拷入用户态字节 → `invocation_state::complete_reply` → [invocation_core.cc](../naos/libipc/src/invocation_core.cc#L398-L403) 再次调用 `payload_allocator_.allocate()` + `std::memcpy`。
2. 回复读出：[invocation_state.cc](../naos/src/kernel/ipc/invocation_state.cc#L755-L770) `claim_result` 调用 `take_result_bytes` 取出 `detached_bytes` 后，再次 `bytes.resize()` + `memcpy`，随后 `invocation_take_result` 才 `usercopy::copy_to`。

#### 详细方案（严格遵守 `naos/ipc_core.h` C ABI 边界）

1. **在 `naos/libipc/include/naos/ipc_core.h` 新增两个零拷贝 C ABI 原语**：
   ```c
   /* 1. 零拷贝移交回复字节所有权：bytes 必须由同一 payload_memory 分配，
    *    调用成功则由 invocation 接管释放责任；失败则所有权保持在调用方。 */
   int naos_ipc_invocation_complete_reply_adopt(
       naos_ipc_invocation_t *invocation,
       uint8_t *owned_bytes, uint64_t byte_count,
       naos_ipc_resource_t *resources, size_t resource_count,
       int64_t protocol_error);

   /* 2. 在已 claim 状态下借用只读回复字节指针，不做 detach 也不触发额外分配；
    *    commit_result 时由 core 统一释放；restore_result 时原位恢复即可。 */
   naos_ipc_status_t naos_ipc_invocation_peek_result_bytes(
       const naos_ipc_invocation_t *invocation,
       const uint8_t **bytes, uint64_t *byte_count);
   ```
2. **内核适配层改造**：
   - `responder_reply` 直接通过 `invocation_payload_allocate(byte_count)` 分配一块缓冲区，`usercopy::copy_from` 直接拷入，随后调用 `naos_ipc_invocation_complete_reply_adopt()` 移交所有权（若失败则释放）。**省去拷贝 #2 与 1 次分配**。
   - `invocation_take_result` 调用 `claim_result` 后，通过 `naos_ipc_invocation_peek_result_bytes()` 拿到内部 `const uint8_t *` 指针，直接执行 `usercopy::copy_to(values.bytes, ptr, len)`，无需构造临时 `freelibcxx::vector<byte>`。**省去拷贝 #3 与 1 次分配**。
3. **小载荷 SBO（Small Buffer Optimization，阈值 256 字节）**：
   - `invocation_request` 内嵌 `alignas(8) byte inline_bytes[256]` + `u16 inline_len`；请求 ≤ 256 B 时直接 `usercopy::copy_from` 进内联区，0 次动态分配。
   - `naos::ipc_core::invocation` 内嵌 `uint8_t inline_response_[256]`；回复 ≤ 256 B 时直接存入内联区，0 次 `payload_allocator_` 分配（`adopt` 路径若 ≤ 256 B 则直接在内核栈缓冲 `usercopy::copy_from` 后走 `complete_reply` 拷入 inline 区，完全消除堆分配！）。
   - `dispositions`、`records`、`reserved` 句柄数组在 `invoke_submit_impl`、`receive_protocol`、`invocation_take_result`、`responder_reply` 中改用栈上小型内联容器（`small_vector<T, 4>`，大多数 RPC 仅 0–2 个资源句柄），彻底消除每 RPC 4–6 次短命 `vector` 堆分配。
4. **Linux 侧同步测试**：在 `naos/libipc/tests/invocation_test.cc` 与 `naos-ipc-core-sys` 补充 `complete_reply_adopt`（含成功/失败所有权不泄漏）与 `peek_result_bytes`（含 `EFAULT` 后的 `restore_result` 重试）契约测试。

---

### 4.4 用户态 `servicekit` 与 NaOS Mio 后端热路径清理

#### (1) `servicekit` 客户端（[client.rs](../naos/src/usr/rust/servicekit/src/client.rs)）
- **合并重复 `handle_get_info`**：`memory_transfer`（[client.rs](../naos/src/usr/rust/servicekit/src/client.rs#L504-L505)）删除单独的 `naos_idl::object_id(handle.get())`，直接从同一次 `naos_idl::handle_info(handle.get())` 读取 `info.object_id`、`info.view_offset`、`info.view_length`（每次数据面调用立省 1 次 syscall）。
- **免额外 `to_vec()` 拷贝**：`Client::take_response` 提供可选的零拷贝借用/复写缓冲接口（或直接 swap `Vec` 并在超过阈值时回收），避免大控制消息在 `wire` 与 `Response.payload` 之间再做一次全量拷贝。

#### (2) `servicekit` 服务端（[server.rs](../naos/src/usr/rust/servicekit/src/server.rs)）
- **消除 `validate_memory` 的重复 `_na_handle_get_info`**：
  - `request_from_incoming`（[server.rs](../naos/src/usr/rust/servicekit/src/server.rs#L2038-L2052)）已经调用过 `naos_idl::handle_info()`，将完整的 `HandleInfo`（含 `binding`、`scope`、`protocol_rights`、`meta_rights`、`object_id`、`view_offset`、`view_length`）直接缓存在 `RequestState` 的 `resource_infos: SmallVec<[HandleInfo; 4]>` 中；
  - `validate_memory` 与 `validate_resource` 直接校验缓存的 `HandleInfo`（`RequestState` 独占句柄所有权，请求处理期间句柄元数据不可变），**省去每请求 1–N 次 `_na_handle_get_info` syscall**。
- **修复 `Server::next_inner` 的 $O(Q \times E)$ 退化**（[server.rs](../naos/src/usr/rust/servicekit/src/server.rs#L1759-L1780)）：
  - **原逻辑问题**：`if self.preflight_pending || !self.pending_requests.is_empty()` 导致队列中每有 1 个已收到的待处理请求，就重新扫描 `listener` + 全部 $E$ 个端点！
  - **修复方案**：
    1. 拆离 `if self.preflight_pending` 独立执行一次全量 preflight；
    2. 对“重收已关闭动态租约端点”的需求，改由 `epoll` 推送的 `HANGUP` 事件或仅在收到新连接/工厂方法前做一次按需检查，而非每出队 1 条普通请求就对全部 $E$ 个端点打 `_na_channel_receive`；
    3. `pending_requests.pop_front()` 直接在无 `preflight_pending` 时 O(1) 返回；
    4. 复用 `Server` 内嵌的 `poll_sources` 缓冲，并将 `next_readiness_refs` 改为**轮转起始索引（round-robin cursor）**，消除高并发下高索引端点饥饿。

#### (3) NaOS Mio 后端（[mio/src/sys/naos/mod.rs](../naos/third_party/mio/src/sys/naos/mod.rs)）
- **O(1) 注册表索引**：将 `registrations: Mutex<Vec<Registration>>` 改为 `Slab` 数组 + `HashMap<Handle, u32>`（用于 `deregister`/`reregister` O(1) 定位）；`epoll_event.data` 编码为 `(generation << 32) | slot_index`，`select()` 返回事件后 O(1) 索引校验 generation，彻底消灭每次事件的线性扫描。
- **消除同线程无谓 `wake_registration`**：
  - 增加 `AtomicBool in_epoll_wait`（在 `select()` 进入 `_na_epoll_wait` 前设为 `true`，返回后设为 `false`）及 `AtomicU64 selector_tid`；
  - `register` / `reregister` / `deregister` 仅当 `in_epoll_wait.load(Acquire) == true && current_tid != selector_tid` 时才触发唤醒（同线程注册根本不在 `epoll_wait` 中阻塞，发唤醒纯属浪费 3 次 syscall！）。
- **用内核 `eventfd` 替代 1-slot `RawChannel` 作为 Mio Waker**：
  - NaOS 已支持轻量级 `NA_SYSCALL_EVENTFD_CREATE/READ/WRITE`（[abi.h](../naos/include/naos/abi.h#L1014-L1016)，64 位原子计数、O(1) 无堆分配），替代当前 `Channel(max_messages=1)` 后，唤醒只需 1 次 `eventfd_write`，清除只需 1 次 `eventfd_read`（原 `drain_wake_channel` 每次需循环 2 次 `channel_receive` 直到 `WOULD_BLOCK`，且发送空消息要创建/销毁 `channel_message`）。

---

### 4.5 全局预算与 ID 计数器 Per-CPU 分片

1. **Per-CPU IPC 信用池（`protocol_global_budget` & `invocation_core_domain`）**：
   - 在 `cpu::cpu_data_t` 新增 `ipc_budget_cache`（带 64B 缓存行对齐）：
     - 维护本核预借的 `messages`（批量 32，高水位 64）、`bytes`（批量 256 KiB，高水位 512 KiB）、`resources`（批量 64，高水位 128）；
     - `reserve_protocol_global` 优先从本核 `ipc_budget_cache` 扣减（关中断或单核原子操作，无跨核争用）；仅不足时向全局原子计数批量借用；
     - `release_protocol_global` 优先归还本核缓存，超过高水位时批量退还全局；
     - 当全局额度接近耗尽（`remaining < batch`）时触发所有核的惰性回收或精确回退到全局检查，确保严格遵守 `NA_CHANNEL_GLOBAL_MAX_*` 上限（满额拒绝语义不变）。
   - `naos/libipc` 的 `domain` 支持通过可选的 `naos_ipc_budget_hooks_t` 注入外部 per-CPU 预留/释放回调（默认退回原 `domain` 锁），使 `invocation_core_domain` 同步消除全局自旋锁争用。
2. **`kobject` ID 批量分配**：
   - 每 CPU 缓存 `[next_id, end_id)`（步长 1024），仅耗尽时执行一次全局 `next_object_id.fetch_add(1024, relaxed)`，将每 RPC 的 2 次全局原子写降为 1/512 次。

---

### 4.6 共享 `MemoryObject` PTE 预填充与 `epoll` 单次扫描

1. **共享映射 PTE 预填充（`NA_MEMORY_MAP_POPULATE`）**：
   - 在 [abi.h](../naos/include/naos/abi.h#L840-L856) 新增标志 `NA_MEMORY_MAP_POPULATE = (1u << 9)`（向后兼容，旧调用方不传时保持原行为）。
   - 在 [vm.cc](../naos/src/kernel/mm/vm.cc#L1424-L1551) `install_memory_object_mapping` 成功插入 VMA 后，若 `(values.flags & NA_MEMORY_MAP_POPULATE) != 0` 且 `pages_shared == true` 且映射长度 ≤ 1 MiB（防单次持锁过久）：
     - 在持有页表锁的短区间内（可按每 16 页分批让出），直接遍历 `memory_object` 已发布的共享物理页帧列表，一次性将全部 PTE 写入页表；
     - 无需发出 TLB shootdown（新建映射此前 PTE 为空，按 x86-64 架构无需 `invlpg`）。
   - 用户态 `naos-memory` 的 `map_read_at` / `map_write_at` / `map_persistent` 默认附带 `NA_MEMORY_MAP_POPULATE`：一次 64 KiB 映射立即省去 16 次 `#PF` 异常陷入与 16 次 VMA/页表锁获取。
2. **`epoll::wait` 消除双倍目标锁扫描**（[epoll.cc](../naos/src/kernel/ipc/epoll.cc#L808-L941)）：
   - `process_ready` 在一次 `epoll::lock_` 临界区内批量出队最多 16 个待检槽位快照到栈数组，释放锁后批量查询 `capability_signals()`，再一次加锁回写边缘状态与重入队，将 `epoll::lock_` 加解锁次数从 $2K$ 降为 $2 \lceil K/16 \rceil$。
   - `epoll::wait` 阻塞时的 `wait_for_condition` 谓词改为快速检查 `ready_count_ != 0`（单次原子/短锁读），唤醒后在循环顶部的 `collect_ready()` 一次性完成真实信号校验与收集，消除“谓词扫一次 + 醒后再扫一次”的双重 `capability_signals()` 锁开销（若全为伪唤醒则自然回到循环继续等待）。

---

## 5. Phase 2：硬件加速与组合快路径系统调用详细设计

### 5.1 x86-64 PCID（Process Context Identifier）与定向 TLB 失效

#### 问题根因
[paging.cc](../naos/src/kernel/arch/paging.cc#L491-L495) 无条件 `movq physical_base, %cr3`，每次切换进程清空全部非全局 TLB。微内核每次跨服务调用至少切换 2 次地址空间，导致大量隐性 Page Walk 开销。

#### 详细方案
1. **硬件探测与启用**：
   - 在 `arch::cpu_info` 探测 `CPUID.1:ECX[17]`（`PCID`）与 `CPUID.7.0:EBX[10]`（`INVPCID`），记录至启动日志；
   - 若支持 `PCID`，在每个 CPU 初始化阶段开启 `CR4.PCIDE`（bit 17），同时支持内核参数 `pcid=auto|off` 以便 A/B 对比和故障回退。
2. **每 CPU PCID 分配器（零跨核锁）**：
   - 每个 CPU 独立管理 `pcid ∈ [1, 4095]`（`pcid = 0` 保留给内核页表与回退路径），维护：
     - `u64 pcid_generation`（每核单调递增，初值 1）
     - `u16 next_pcid`（1..4095 顺序分配，溢出回绕时 `pcid_generation++` 并执行一次全 TLB 刷新）
   - 每个 `memory::vm::info_t` 维护固定大小的 per-CPU 槽位数组 `struct cpu_pcid_slot { u64 generation; u16 pcid; u64 tlb_gen; } pcid_slots[MAX_CPUS]`：
     - `info_t::load()`（[vm.cc](../naos/src/kernel/mm/vm.cc#L1010-L1020)）：
       - 若本核 `slot.generation == cpu.pcid_generation` 且 `slot.tlb_gen == this->tlb_generation`：直接执行 `movq (phys | slot.pcid | (1ULL << 63)), %cr3`（**带 `NOFLUSH`，零 TLB 刷新！**）；
       - 若 `slot.generation == cpu.pcid_generation` 但 `slot.tlb_gen != this->tlb_generation`（说明该地址空间在不在本核期间发生过失效）：写 `movq (phys | slot.pcid), %cr3`（**不带 `NOFLUSH`，仅刷新该 PCID 的陈旧 TLB**）并更新 `slot.tlb_gen`；
       - 若 `slot.generation != cpu.pcid_generation`（首次上核或本核 PCID 回绕）：分配新 `pcid`，写 `movq (phys | new_pcid), %cr3`（不带 `NOFLUSH` 确保干净）。
3. **跨核 TLB Shootdown 协同**：
   - `info_t` 维护 `std::atomic_uint64_t tlb_generation`；每次 `unmap`/`protect` 递增 `tlb_generation`；
   - 仅向 `active_cpu_mask` 中的活跃核发送 `IPI_tlb`（对当前不在任何远端核运行的地址空间，0 次 IPI，远端核下次切入时凭借 `tlb_gen` 不一致自动刷新该 PCID）；
   - 收到 `IPI_tlb` 的核若支持 `INVPCID`：小范围使用 type 0（Individual-Address），大范围使用 type 1（Single-Context）；不支持 `INVPCID` 时按页 `invlpg` 或重装 `CR3 | pcid`（不带 `NOFLUSH`）。

---

### 5.2 组合同步 RPC 系统调用：`NA_SYSCALL_INVOKE_CALL`（Syscall #66）

#### 设计目标
将同步客户端 RPC 的 **6–8 次 syscall**（`invoke_submit` → `epoll_ctl(ADD)` → `epoll_wait` → `epoll_ctl(DEL)` → `invocation_take_result` → `handle_close`）合并为 **1 次系统调用**，且完全免去用户态可见 `invocation_object` 创建与 capability 表插删。

#### ABI 契约（[naos/include/naos/abi.h](../naos/include/naos/abi.h)）
```c
#define NA_SYSCALL_INVOKE_CALL 66

enum
{
    /* 若响应缓冲不足，自动物化并返回 invocation_handle 供用户态扩容重试 take_result */
    NA_INVOKE_CALL_FLAG_MATERIALIZE_ON_SMALL = ((uint32_t)1 << 0),
};

typedef struct na_invoke_call_frame
{
    uint32_t struct_size;
    uint32_t flags;
    uint64_t method_id;
    /* --- Request (Input) --- */
    uint64_t request_bytes_ptr;
    uint64_t request_bytes_len;
    uint64_t request_resources_ptr;     /* const na_resource_disposition_t* */
    uint64_t request_resource_count;
    uint64_t operation_budget_us;       /* 0 = infinite */
    /* --- Result (Input capacity / Output actual) --- */
    uint64_t response_bytes_ptr;
    uint64_t response_byte_capacity;
    uint64_t response_resources_ptr;    /* na_handle_t* */
    uint64_t response_resource_capacity;
    uint64_t actual_bytes;
    uint64_t actual_resources;
    uint64_t required_bytes;
    uint64_t required_resources;
    uint32_t execution_outcome;
    uint32_t outcome_reason;
    int64_t protocol_error;
    /* 仅当返回 BUFFER_TOO_SMALL 且设置了 MATERIALIZE_ON_SMALL 时填充，否则为 NA_HANDLE_INVALID */
    na_handle_t materialized_invocation;
} na_invoke_call_frame_t;

na_status_t _na_invoke_call(na_handle_t target, na_invoke_call_frame_t *frame);
```

#### 内核执行流程与边界语义
1. **快速准入与提交**：校验 `frame` 与 `target`（必须为 `CLIENT_END` 或 `KERNEL_VIEW`，禁止 oneway 方法），在内核内构造 `invocation_state`（**不分配 `invocation_object`，不写入进程 capability 表**），入队目标端点（或 Phase 3 的同步 KernelView 直执）。
2. **直接等待（绕开 `epoll`）**：
   - 若请求已同步完成（如同步 KernelView），跳过睡眠直接进入取结果阶段；
   - 否则当前线程直接在 `state->wait_queue()` 上执行 `do_wait_result`（等待 `signals() & NA_SIGNAL_COMPLETED`），超时直接复用 `operation_budget_us` 转换的绝对 deadline，无需额外挂接 `deadline_watch` 堆对象！
3. **结果直拷与清理**：
   - 唤醒后直接通过 `claim_result` + `peek_result_bytes` 将结果拷入 `response_bytes_ptr`，保留并激活返回的资源句柄（若有），最后 `commit_result` 释放 `invocation_state`。
4. **异常处理（严格保持语义一致）**：
   - **信号中断**（`wait_result::interrupted`）：调用 `state->cancel()`，若未交付则直接回写 `NOT_DELIVERED / CANCEL_REQUESTED` 并返回 `NA_STATUS_OK`（或按需返回 `NA_STATUS_INTERRUPTED`）；若已派发则取消请求并返回 `NA_STATUS_INTERRUPTED`（不泄漏 `responder`）。
   - **`BUFFER_TOO_SMALL`**：若未设置 `MATERIALIZE_ON_SMALL`，报告 `required_bytes/required_resources` 并丢弃结果返回 `NA_STATUS_BUFFER_TOO_SMALL`；若设置了 `MATERIALIZE_ON_SMALL`，动态物化 `invocation_object` 安装到句柄表并回填 `materialized_invocation`，调用方扩容后调 `invocation_take_result` 即可无损取回结果。
   - **用户态拷贝 `EFAULT`**：回滚目标句柄预留并恢复/清理结果，无资源泄漏。

#### 消费者收益
- `servicekit` 的 `Client::invoke_blocking`、mlibc 的 POSIX 同步适配（`open`/`stat`/`read`/`write`/`close` 等通过 `File`/`Directory`/`Terminal` 的同步调用）全部无缝切换至 `_na_invoke_call`，**同步 RPC 立刻压至 2 次核心 syscall（Client `invoke_call` + Server `receive` & `reply`）**。

---

### 5.3 异步客户端免 per-RPC `epoll_ctl`：基于 `ClientEnd` 的完成队列路由

#### 问题根因
即使同步 RPC 使用了 `INVOKE_CALL`，Tokio 异步服务（如 `vfsd` 并发调用 `exfatd`/`ext4d`、`exfatd` 并发调用 `pcied`）仍需同时发起多个在途异步 RPC（QD=4..64）。当前每条在途 RPC 都要生成一个独立 `Invocation` 句柄并执行 `epoll_ctl(ADD)` + `epoll_ctl(DEL)` + `handle_close`。

#### 详细方案（严格遵守“仅通过 `epoll` 暴露 readiness”的架构红线）
不引入独立于 `epoll` 的新等待机制，而是允许**异步调用将完成事件路由回其所属的 `ClientEnd`（或专用的 `CompletionEndpoint` 能力对象）**，让 Tokio 客户端只向 `epoll` **长期注册 1 个句柄**：

1. **增量 ABI**：
   - 新增 `NA_SIGNAL_CALL_COMPLETED = (1ULL << 6)`（或复用 `ClientEnd` 上的 `NA_SIGNAL_READABLE`——目前 `ClientEnd` 从不使用 `NA_SIGNAL_READABLE`，仅使用 `WRITABLE` 与 `PEER_CLOSED`！[invocation.cc](../naos/src/kernel/ipc/invocation.cc#L705-L711)）。
   - `na_submit_frame_t` 新增标志 `NA_CALL_FLAG_COMPLETE_ON_CLIENT = (1u << 2)`，并利用 `reserved0` 作为调用方传入的 `uint64_t correlation_token`（如 Tokio 任务槽位 ID）：
     - 传入该标志调用 `NA_SYSCALL_INVOKE_SUBMIT` 时，**`invocation` 输出指针可为空（不分配用户可见 `Invocation` 句柄！）**，内核将 `invocation_state` 绑定到该 `ClientEnd` 的有界完成链表 `completed_queue_`（受端点 `max_messages` 约束）；
     - 当服务端 `responder_reply` / `responder_fail` 或超时完成时，内核将该 `invocation_state` 挂入 `ClientEnd->completed_queue_`，置位 `ClientEnd` 的 `NA_SIGNAL_READABLE` 并触发 `ClientEnd->notify_readiness()`（唤醒已常驻在 Tokio `epoll` 中的唯一 `ClientEnd` 注册！）。
   - 新增 `NA_SYSCALL_CLIENT_TAKE_COMPLETED(na_handle_t client_end, na_result_frame_t *frame, uint64_t *correlation_token)`（Syscall #67）：
     - 从 `ClientEnd->completed_queue_` 弹出一个已完成的 `invocation_state`，在 `frame`（新增/复用字段回填 `correlation_token`）中返回结果字节与资源句柄，并销毁 `invocation_state`；若队列为空返回 `NA_STATUS_WOULD_BLOCK`。
     - 取消在途请求时支持 `NA_SYSCALL_CLIENT_CANCEL_TOKEN(client_end, correlation_token)`（低频异常路径）。

2. **Tokio `servicekit::Client` 改造**：
   - `Client` 创建时将其 `ProtocolClientEndpoint` 向 Tokio Mio 注册**一次**（整个连接生命周期内不再 `ADD/DEL`）；
   - `Client::invoke` 分配一个本地槽位 `token`（含 `oneshot`/内联 `Waker`），提交带 `NA_CALL_FLAG_COMPLETE_ON_CLIENT` 的 `invoke_submit`，然后 await 该槽位；
   - 客户端的共享 reader 驱动（或当前 await 任务协同 drain）在 `ClientEnd` 变为 `READABLE` 时循环调用 `_na_client_take_completed` 批量收割所有已完成请求并唤醒对应 `Waker`；
   - **单次异步控制面 RPC 从 11–16 次 syscall 骤降至 4–5 次**（Client `submit` + `take_completed`；Server `receive` + `reply` + 均摊的 `epoll_wait`），且彻底消灭异步热路径上的 `epoll_ctl`、`invocation_object` 创建与 `handle_close`！

---

### 5.4 内核控制对象合并布局与 Per-CPU 缓存

- **单次分配合并**：在 `naos/libipc/include/naos/ipc_core.h` 增加 `size_t naos_ipc_invocation_storage_size(void)` 与 `naos_ipc_invocation_init_in_place(void *storage, const naos_ipc_invocation_config_t *config)`，使内核可将 `invocation_state` + `ipc_core::invocation` 内嵌在同一块连续内存中，将每次 RPC 的控制面核心分配从 4–5 次压缩为 **1 次（`INVOKE_CALL` 路径甚至无需 `invocation_object`）**。
- **Per-CPU 轻量空闲列表**：为 `invocation_bundle`（合并后的状态块）与 `invocation_request` 建立每 CPU 最多 32 个槽位的无锁/关中断本地空闲链表（KASAN 开启时绕过直走 slab quarantine），消除跨核 slab 锁竞争。

---

## 6. Phase 3：持久数据面会话与 KernelView 同步直执

### 6.1 会话级预注册共享内存池（Registered Bulk Regions）

#### 问题根因
即使 Phase 1 加入了 `NA_MEMORY_MAP_POPULATE` 消除了 `#PF`，只要每次 I/O 仍需走 `subspan(dup+restrict) → capability 传输 → memory_map → memory_unmap(TLB shootdown) → handle_close`，高频块/网络/文件 I/O 依然受困于 6 次额外 syscall、VMA 写锁与跨核 TLB IPI。

#### 设计方案（保持 NaOS 与 Linux 双平台契约等价）

1. **协议扩展（可选能力，向后兼容）**：
   - 在 `idl/system/` 新增可复用混入/标准方法模式（先应用于 `BlockDevice`、`File`、`NetDevice` 等高吞吐协议，通过 `@revision` 或 `@features` 位协商）：
     - `register_region(handle<memory_object, read/write + map + transfer, duplicate> mem, u32 access_flags) -> (u32 region_id)`
     - `unregister_region(u32 region_id) -> ()`
     - 数据面方法支持携带 `u32 region_id, u64 offset, u64 length`（取代每次传递 `MemoryObject` capability 句柄）。
   - **安全与配额边界**：
     - 服务端在 `register_region` 时完成一次权限校验（`admit_service_region`）、页对齐检查与配额检查（默认每会话最多 4 个注册区、总映射上限 16 MiB），调用一次 `MemoryObject::map_persistent()` 建立常驻只读/读写共享映射，记录 `(region_id, MappedMemory, granted_rights, size)` 到会话表；
     - 服务端对每次热路径读写请求执行 O(1) 校验：`region_id` 存在、`granted_rights` 满足读写方向、`offset + length <= size`（无溢出），随后直接返回切片 `&[u8]` / `&mut [u8]`；
     - 并发控制：使用每 region 的引用计数（`Arc<RegisteredRegion>`），`unregister_region` 或客户端断开时从会话表移除条目，待所有在途请求释放 `Arc` 后自动执行唯一一次 `unmap`，杜绝 UAF；
     - **与既有 `MemoryObject` 共享规则一致**：客户端同样调用一次 `map_persistent()`，双方在稳态读写期间**零 syscall、零 `#PF`、零 `map/unmap`、零 TLB shootdown**！

2. **客户端槽位分配器（`servicekit::SessionRegionPool`）**：
   - 在 `servicekit` 提供通用的 `SessionRegionPool`（NaOS 用单个 `MemoryObject` + `map_persistent`，Linux 用单个 `memfd` 一次 `SCM_RIGHTS` 注册，不再每请求重新 `register`）：
     - 例如 `exfatd` / `ext4d` 连接 `pcied` 时预注册 1 块 1 MiB 共享池，切分为 16 × 64 KiB 槽位支持 QD=16 并发；
     - `vfsd` 连接 `exfatd`/`ext4d`/`tmpfsd` 时同理预注册会话缓冲池。

3. **Linux 端等价升级**：
   - 在 `servicekit/src/linux_bulk.rs` 为持久 `region_id` 提供同等生命周期与权限校验（不随单次响应自动释放，仅在 `unregister_region` 或会话断开时释放），确保 Linux `cargo test --locked --workspace` 与 NaOS guest 语义完全一致。

---

### 6.2 非阻塞 `KernelView` 同步直执快路径

#### 问题根因
[invocation.cc](../naos/src/kernel/ipc/invocation.cc#L1575-L1616) 对所有 `NA_BINDING_KERNEL_VIEW` 请求一律分配 `process_object` 与 `kernel_dispatch_request` 并入队 `ipc-dispatch` 线程，造成 2 次多余线程切换与全局队列锁争用。

#### 详细方案
1. **路由表显式标注执行模式**（[kernel_view_dispatch.hpp](../naos/includes/kernel/ipc/kernel_view_dispatch.hpp)）：
   ```cpp
   enum class kernel_dispatch_mode : u8
   {
       deferred_worker = 0,     // 默认：沿用 ipc-dispatch（可能阻塞/睡眠/长耗时）
       inline_nonblocking = 1,  // 明确审定为非阻塞、有界耗时、可安全在调用者线程同步执行
   };
   ```
2. **首批允许 `inline_nonblocking` 的方法清单**（逐项审计无阻塞锁、无 `wait_queue` 睡眠、栈深 < 1 KiB）：
   - `ServiceDirectory`: `resolve`、`list_prefix`、`create_view`、`register`、`unregister`
   - `MemoryObject`: `get_info`（不含可能等待写映射排空的 `seal`）
   - `SystemInfo` / `SystemStatus` / `ProcessObservation`: 只读快照类查询
   - `RtcClock` / `InputEventSource` 非阻塞元数据查询
3. **同步执行流程**：
   - 在 `invoke_submit_impl` 与 `invoke_call` 中，若目标路由为 `inline_nonblocking`：
     - 直接在当前线程栈上构造 `kernel_view_context` 并调用 handler；
     - handler 直接调用 `state->complete_reply(...)` 发布结果；
     - 对于 `INVOKE_CALL`，调用无需进入 `wait_queue`，直接将结果拷回用户态返回（**0 次线程切换、0 次 `kernel_dispatch_request` 分配**）；
     - 对于异步 `INVOKE_SUBMIT`，`invocation` 返回时即处于 `NA_SIGNAL_COMPLETED` 就绪状态。
4. **严格边界**：任何标注 `inline_nonblocking` 的 handler 在 Debug/KASAN 下通过 `preempt`/blocking 断言校验不得进入 `wait_queue_t::do_wait`，否则立刻触发内核断言暴露误标。

---

## 7. Phase 4：调度直切与门禁驱动的 `libipc` SPSC Ring

### 7.1 IPC 同步调度直切（Direct Handoff）与受控 Idle 自旋

1. **同核 Direct Handoff（仅限明确阻塞-唤醒配对路径）**：
   - **触发条件 1（Client → Server）**：客户端执行 `NA_SYSCALL_INVOKE_CALL`，入队后立即需要阻塞，且服务端线程正在当前 CPU 的 `epoll` 等待队列中睡眠（已被本次 `notify_readiness` 置为 `ready` 且无更高优先级 RT 线程就绪）。
   - **触发条件 2（Server → Client）**：服务端执行 `responder_reply`（或 `reply_and_receive` 且无下一条消息需要阻塞），且被唤醒的客户端线程在当前 CPU 上就绪。
   - **实现机制**：在 `wait_queue_t::do_wait_result` 进入 `scheduler::schedule()` 时传入 `thread_t *handoff_hint`；若 `handoff_hint` 位于本核就绪队列、未超 CFS 公平容忍阈值（例如 `hint->vtime <= min_vtime + handoff_slack_ns`）且无 RT 任务抢占，则优先选中 `handoff_hint` 直接 `switch_thread`，消除一次额外调度延迟。
   - **安全与公平约束**：严格保留 CFS `vtime` 正常记账，防止恶意客户端-服务端乒乓霸占 CPU 饿死其他进程；通过内核启动参数 `ipc_handoff=on|off` 控制，便于 A/B 对比。

2. **多核跨核唤醒优化：受控 Idle 短自旋**：
   - 在 [cpu_idle.cc](../naos/src/kernel/cpu_idle.cc) 的 `idle_enter(expected_idle_ns)` 中支持内核参数 `idle_spin_us=<0..20>`（默认 `0` 保持 `sti; hlt`）：
     - 开启时（例如 `idle_spin_us=5`），CPU 进入 idle 前先轮询检查本核 `need_schedule` / `runqueue_length`（配合 `pause` 指令，若支持 `MONITOR/MWAIT` 可优先使用 `mwait` C0/C1），最多自旋指定微秒数再进入 `hlt`；
     - 显著降低多核（尤其 KVM 虚拟化）跨核 IPC 唤醒时的 `hlt` 退出与 IPI 尾延迟，需单独计量空载功耗/宿主机 CPU 占用后再决定是否默认启用。

### 7.2 门禁驱动的 `libipc` SPSC Ring 接入

严格延续 [DATAPLANE_MEASUREMENTS.md](DATAPLANE_MEASUREMENTS.md#4-gating-结论g3不进入-w6-接入) 的工程纪律，**不盲目用 Ring 替换 `ProtocolEndpoint`**，而是定义明确的定量准入门禁：

- **开启门禁（满足任一条件即可触发）**：
  1. 完成 Phase 1–3 后，在 `netd ↔ pcied(virtio-net)`、`nvmed` 或 `displayd` 高并发负载下，即便队列深度（QD ≥ 16）打满且采用预注册共享内存池，每请求控制面 syscall（`submit + receive + reply + take`）仍占总 CPU 时间的 **≥ 30%**；或
  2. 网卡小包（64 B–1500 B）转发速率在控制面 RPC 上触顶（例如 < 100 kpps）。
- **接入形态（保持控制面与数据面解耦）**：
  - 通过现有 `ProtocolEndpoint` 协商创建一对共享 `MemoryObject`（使用已验证的 `naos_ipc_ring_init/create/send/claim/commit`，[ipc_core.h](../naos/libipc/include/naos/ipc_core.h#L298-L353)）及一对内核 `eventfd` 门铃；
  - 生产者批量写入若干描述符/小包到共享内存环后，读取消费者共享头部的 `consumer_sleeping` 原子标志，**仅当消费者处于睡眠状态时才写一次 `eventfd`（Doorbell Coalescing）**；
  - 消费者一次唤醒批量收割环内全部就绪项，将稳态控制面 syscall 摊薄至 **< 0.1 次/请求**。

---

## 8. 锁序、安全边界与风险缓解

### 8.1 锁序不变式核对

所有新增或修改的同步路径必须严格遵守既有锁层级（禁止逆序嵌套）：

```text
Level 1 (可睡眠 Mutex):
  epoll::registration_growth_lock_
  kobject::readiness_bucket_alloc_lock[64]
  ipc::orphan_graph_lock

Level 2 (关中断自旋锁 / 读写锁 - 资源与内存):
  resource_table_t::native_map_lock (rwlock)
  vm::info_t::vma_.lock (rwlock) -> vm::info_t::paging_spin_

Level 3 (关中断自旋锁 - IPC 对象):
  protocol_state::lock_ / channel_state::core_lock_
  invocation_state::lock_ / invocation_state::core_lock_

Level 4 (关中断自旋锁 - 通知与等待):
  kobject::readiness_lock_ -> epoll::lock_
  wait_queue_t::lock

Level 5 (叶锁 - 调度与定时器):
  cpu_data_t::rq_lock -> timer_queue::lock
```

关键注意事项：
- `kobject::notify_readiness()` 持 `readiness_lock_` 回调 `epoll::on_readiness_change()`（拿 `epoll::lock_`），**严禁在 `epoll::lock_` 内调用 `target->capability_signals()`**（因后者会拿 Level 3 的 `protocol_state::lock_` 或 `invocation_state::lock_`）。Phase 1.6 的批量出队快照严格保持在 `epoll::lock_` 之外查询信号。
- `INVOKE_CALL` 的 `wait_queue` 等待必须在释放 `protocol_state::lock_` 与 `invocation_state::lock_` 之后进入。
- `switch_thread` 中的 `XSAVE` 运行在已关中断且持有 `rq_lock` 上下文中：`XSAVE` 写入预先分配且常驻物理内存的 4 KiB 对齐内核页，绝不触发缺页或睡眠。

### 8.2 主要风险与缓解措施

| 风险项 | 潜在后果 | 缓解与防护措施 |
| :--- | :--- | :--- |
| **FPU 惰性保存遗漏边界路径** | 用户态浮点/SIMD 寄存器跨信号/fork/迁移损坏（静默数据错乱） | 编写专项多核压测：多线程密集执行 SSE2/AVX 向量校验计算，同时高频触发 syscall、timer IRQ、信号投递、`fork` 与跨核迁移，校验每一轮 XMM0–XMM15 与 MXCSR 比特完全一致 |
| **PCID 失效遗漏导致陈旧 TLB** | `unmap`/`protect` 后读到旧物理页或越权写（严重安全漏洞） | 遵循 `active_cpu_mask` 与 `tlb_generation` 双校验；在 SMP 4 vCPU 下运行高频 `map/protect/unmap` + `COW fork` + `MemoryObject` 共享/私有混合一致性压测；保留 `pcid=off` 启动开关 |
| **Per-CPU 信用池导致全局上限被轻微超额或虚假耗尽** | 满额背压测试失败 | 全局总限额 = 各核已借出信用总和 + 全局剩余池；当全局剩余不足时执行“回收空闲核盈余或按精确请求量申请”，保证任何时刻全系统占用**绝不超过** `NA_CHANNEL_GLOBAL_MAX_*` |
| **预注册 Session Region 权限/生命周期泄漏** | 客户端注销或服务崩溃时 UAF 或越权访问 | 服务端用 `Arc<RegisteredRegion>` 托管 `MappedMemory`，每个请求仅持不可变范围校验与短期借用；连接关闭时强制清空会话表并随最后一个在途请求释放 `unmap` |
| **内核同步直执 `KernelView` 误标阻塞函数** | 在非预期上下文阻塞或长尾卡顿 | 仅限显式白名单方法开启 `inline_nonblocking`；Debug 构建在同步执行区设置 `thread->forbid_sleep = true`，任何误入 `wait_queue::do_wait` 立即 panic 暴露 |

---

## 9. 测试与分期验收计划

### 9.1 宿主机快速测试（Stage 1）

每阶段改动先通过宿主机全量测试：
```bash
# 1. freelibcxx & libipc C ABI 合同测试
cmake -S . -B build-debug -DCMAKE_BUILD_TYPE=Debug -DFREELIBCXX_TEST=ON
cmake --build build-debug --target freelibcxx_test naos_ipc_core_test -j
ctest --test-dir build-debug --output-on-failure

# 2. 跨平台 Rust 服务与 servicekit 合同测试
cargo test --locked --workspace
```
新增宿主机用例必须覆盖：
- `libipc`：`complete_reply_adopt`（正常/重复回复/客户端已关/分配失败回滚）、`peek_result_bytes` + `restore_result`、`invocation_init_in_place`、per-CPU budget 钩子满额拒绝；
- `servicekit`：`SessionRegionPool` 越界/只读拒写/重复注销/断开清理、Linux 与 NaOS 契约等价测试、`Server::next` 多端点公平性与无 $O(Q \times E)$ 扫描回归测试。

### 9.2 NaOS Guest 功能、压力与安全回归（Stage 2）

通过固定 NaOS Rust 工具链完整构建并运行 QEMU/KVM（同时覆盖 Debug、Release 与 KASAN 开启三组构建）：
1. **正常启动与既有回归**：headless 启动至 `gettyd`/`vcon` 就绪，跑通既有 `rust-smoke-suite`、capability 4096 满表回滚、`boot_smoke_mobj_share`、文件系统与网络冒烟。
2. **专项压力测试（经 `vcon` 执行）**：
   - `fpu-stress`：4 vCPU 下 8 线程同时执行 SSE 校验 + 持续 `syscall` + `SIGUSR1` 轰炸 + `fork`；
   - `pcid-tlb-stress`：4 vCPU 下多线程并发 `memory_map`/`protect`/`unmap` + 跨进程共享 `MemoryObject` 写穿与权限收紧验证；
   - `ipc-call-stress`：`INVOKE_CALL` 信号中断、超时、`BUFFER_TOO_SMALL` + `MATERIALIZE_ON_SMALL`、`EFAULT` 注入与并发 `close`；
   - `client-completion-stress`：单 `ClientEnd` 64 并发在途异步请求乱序完成、取消与对端突然关闭；
   - `session-region-stress`：多会话并发注册/注销与在途读写竞态。

### 9.3 交错 A/B 性能验收与转 ADR 条件

- 每完成一个 Phase，使用 `ipc-bench`（B1–B6）在 Release KVM 1/2/4 vCPU 下执行交错 A/B 采样，并将原始数字与构建提交号追加记录至独立测量文档（如 `doc/IPC_PERFORMANCE_MEASUREMENTS.md`）。
- **转 ADR 条件**：当 Phase 0–3 全部合入并通过全部功能/压力/A/B 门槛（G1–G5 达标，且任何常规小负载无 > 5% 回退）后，按仓库规范将本 PRD 转为 `doc/IPC_PERFORMANCE_ADR.md`（状态更新为 `Accepted（已实施）`）并同步 Phase 4 的门禁决策结论。

---

## 10. 实施闭环核对（2026-12-31）

- **Phase 0**：完成 `cpu_metrics_t` 指标扩展与 `/bin/ipc-bench`（B1–B6、B3-SESSION、stress）。
- **Phase 1**：完成 Switch-Only Eager FPU（`arch::cpu_info` 检测 `xsaveopt`/`invpcid`）、`kobject` 内联 readiness 观察者与 64 桶分片锁及 Per-CPU ID 批分配、`libipc` 零冗余拷贝回复与 256B 回复 SBO、`servicekit` 缓存与 $O(Q \times E)$ 修复及轮询公平游标、Mio O(1) Slab 与 `eventfd` 唤醒、Per-CPU 协议全局信用分片、`NA_MEMORY_MAP_POPULATE` 预填充以及 `epoll` 批量快照出队。
- **Phase 2**：完成 x86-64 PCID + `INVPCID` + `tlb_generation`（含 SMP `invpcid_all_nonglobal`）、`NA_SYSCALL_INVOKE_CALL`（#66，接入 `servicekit` 与 `mlibc`）、异步 `ClientEnd` 完成队列（#67/#68）、`libipc` 原位构造（`naos_ipc_invocation_init_in_place`）与 per-CPU 域预算钩子（`naos_ipc_domain_set_budget_hooks`）、内核 `invocation_state` 合并布局及 `invocation_request` 256B SBO + Per-CPU Freelist。
- **Phase 3**：完成 `SessionRegionPool` / `RegisteredRegionTable` 及 `BlockDevice`（`register_region`/`unregister_region`/`read_registered`/`write_registered`）与 `File`（`register_region`/`unregister_region`/`pread_registered`/`pwrite_registered`）IDL 扩展，接入 `pcied`、`ramdiskd`、`ext4d`、`exfatd`、`tmpfsd`、`vfsd` 与 `mlibc`；完成 `KernelView` `inline_nonblocking` 同步直执与 `inline_dispatch_depth` 禁睡断言。
- **Phase 4**：完成 `idle_spin_us=<0..20>` 启动参数与 `ipc_handoff=on|off` 同核 Direct Handoff 调度（受 CFS `wakeup_credit` 公平界约束、不抢占 RT）；完成 SPSC Ring 门禁评估（保留原语不替换通用协议栈）。实测数据见 [IPC_PERFORMANCE_MEASUREMENTS.md](IPC_PERFORMANCE_MEASUREMENTS.md)。
