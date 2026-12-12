# ADR：NaOS 系统与性能统计

- 状态：Accepted（v1 统计接口与实现已采用；PMU 和网络统计延后）
- 日期：2026-12-12
- 范围：NaOS x86-64 kernel、Process/SystemStatus/SystemInfo capability API、IPC endpoint、VFS/BlockDevice owner metrics 及用户态诊断工具
- 相关文档：[总体架构](ARCHITECTURE.md)、[Capability 与 Invocation ADR](OBJECT_CALL_ADR.md)、[内核基础组件性能 ADR](KERNEL_FOUNDATION_PERFORMANCE_ADR.md)、[内核内存原语 ADR](KERNEL_MEMORY_PRIMITIVES_ADR.md)、[系统状态 IDL](../idl/system/system_status.naidl)、[SystemInfo IDL](../idl/system/system_info.naidl)

## 决策摘要

NaOS 提供按对象 owner 维护的累计统计快照。内核负责进程、线程、CPU、调度器、allocator、VM、DMA 和 IPC transport 实际拥有的数据；BlockDevice、filesystem 和其他服务报告各自拥有的 I/O。快照通过 capability 权限读取，字段用 validity 表明是否真实可用。

常开计数器采用每 CPU、thread-local 或分片更新，不在热路径生成 trace、周期性扫描全部对象或输出日志。延迟 histogram 默认关闭，由 endpoint 上单独的 `METRICS_CONTROL` right 显式启用。v1 包含 Process/Thread、CPU/Scheduler、内存、IPC、服务 I/O 和静态 SystemInfo；PMU 与网络指标作为后续独立工作。

## 背景

诊断工具需要区分线程等待与运行、CPU 时间分布、内存容量与碎片、IPC 热点及服务 I/O。把所有统计集中到内核会让内核推测用户态资源的所有权，也会把热路径计数、服务生命周期和文件缓存语义混在一起。另一方面，按读取时扫描或清零计数无法可靠支持两个快照之间的差值，也会引入全局开销。

现有 `ProcessStatus`、`ThreadStatus` 和 `SystemStatus` 已提供部分状态；本 ADR 统一它们的累计语义，并规定新增 owner API、权限、有效性及对象生命周期。

## 决策

| 范围 | 决策 |
| --- | --- |
| Process / Thread | 在现有状态 capability 上提供实例 ID、启动时间、VM 和缺页统计、CPU 时间、capability 与切换统计、线程状态、CPU affinity、runnable/blocked 时间、等待原因、syscall/IPC、唤醒、抢占及迁移计数。线程退出时只归档一次；已有 Process capability 可读取最终进程状态。 |
| CPU / Scheduler | 由调用方映射的 `MemoryObject` 分页读取 per-CPU 数据，避免把按 CPU 数增长的数组放在固定 IPC response 或内核栈上。user、kernel、IRQ、idle 是互斥时间桶；scheduler 时间是 kernel 时间的子集。调度统计描述实际运行路径，不隐含启用自动负载均衡。 |
| Memory / allocator | 报告物理页总量、usable/free/reserved、buddy order、slab、失败、COW、TLB shootdown、DMA 映射和唯一 pinned 页。runtime buddy 分配页按唯一 owner 分类到 heap、stack、page table、user anonymous、shared 或 kernel-other；分类和不一致时不设置精确有效位。跨类别的 DMA pin 与共享映射单独报告。 |
| IPC | Channel、invocation 和 protocol endpoint 维护各自的累计计数。受权 histogram 记录 round-trip、queue wait、receiver wakeup、message copy 与 capability transfer；scheduler handoff 在真实事件边界可测量前保持 unsupported。 |
| I/O | BlockDevice、filesystem 与服务各自维护有 generation 的 owner snapshot。VFS 汇总成功的文件读写字节；POSIX `wait4` 从 VFS 汇总已等待子进程的 I/O，用成功字节数按 512 字节折算 `time -v` 的 file inputs/outputs。内核不反读 VFS 数据，也不伪造 cache 或 block-backend 计数。 |
| SystemInfo | 静态 CPU、cache、内存布局、页大小、启动参数、uptime、boot ID、固件、APIC、IOMMU、PCI topology 和 build ID 通过只读 `SystemInfo` 提供。内核只报告自己掌握的事实；`platformd` 通过受限发布权提供固件和平台拓扑，并携带 generation/lineage。CPU topology 使用调用方映射缓冲区分批返回。 |
| CLI | `ps` 保持 POSIX 行为；BusyBox `ps -T` 展示线程状态，`free` 展示 allocator 与内存统计。统计实现不要求新增非标准 `ps` 选项。 |
| 权限 | Process/Thread 数据需要 Process `INSPECT`。全局枚举单独需要 `SystemStatus.PROCESS_LIST`。SystemInfo 读取需要 inspect，平台发布权只授予 `platformd`。IPC histogram 控制权与普通 inspect 分离。服务统计由资源 owner 的 capability 保护。 |

## 统计契约

- 累计计数使用 64 位，自对象或系统创建后递增；读取不清零，调用方用相邻快照计算差值。
- 时间单位为纳秒，并通过 `sample_time_ns`、`sample_sequence` 和 `clock_domain` 标明采样关系。跨 CPU 时间只有在 clock domain 保证下才可相减。
- 未支持或暂不可读的字段通过 validity/feature 位表示，不用零冒充有效数据。页数快照同时报告 `page_size`。
- PID、TID、endpoint、设备和服务指标配有稳定实例或 generation 标识，避免对象销毁后 ID 重用造成统计串线。
- CPU 的 user/kernel/IRQ/idle 时间互斥；`scheduler_time_ns <= kernel_time_ns`。`available_pages` 在当前无回收机制下等于 `free_pages`，`reclaimable_pages` 不上报为有效值。
- `dma_mapped_pages` 表示映射数；`dma_unique_pinned_pages` 表示至少存在一个 DMA pin 的唯一物理页数，包含因硬件状态不确定而隔离的 backing。
- `kernel_stack_pages` 表示映射/活动栈视图；`kernel_stack_owned_pages` 表示 buddy 分配 owner 视图。`kernel_pages` 仅为带 validity 的保守估算。

## 实现边界与用户态数据

全局 `SystemStatus.get` 可以遍历进程和线程，但不在热路径定期运行。地址空间状态由 per-process cache 保存，并在 page fault、VMA/PTE 变化时失效；稳定地址空间快照避免重复扫描页表，首次或 dirty 快照仍可能扫描 VMAs/page tables。

VFS 和设备 owner 负责报告其 cache/backend 事实。当前 root RAM mount 没有 cache 或 block backend，因此这些计数保持为零且不置为已测量。用户态文件缓存、网络栈和 PCI 策略不移入内核。`Process.wait_children_with_process_io` 仅用于 `wait4` 的 I/O usage 路径；`WNOHANG` 无子进程结果不会触发 VFS 查询。

## 非目标与延后项

- PMU programmable counters、perf-event capability 和 `perf stat` 支持延后到独立 ADR；不属于 v1 已实现接口。
- 网络统计等待 NaOS 网络服务及其 owner protocol 落地。
- 不实现 eBPF、调用链 tracing、采样 profiler 或默认开启的 histogram。
- 不添加尚无系统语义的 UID、资源域、NUMA 内存分配策略或自动 CPU 负载均衡。
- SystemInfo 暴露已采集的 CPUID identity 和选定 feature words；完整的厂商专用扩展 leaf catalog 作为后续字段扩展，不影响现有 v1 快照语义。
- 没有内存回收机制时不报告有效的 reclaimable 内存；共享映射总量保持 mapping count 语义。

## 后果

指标由其权威 owner 提供，服务重启和设备重置通过 generation 区分。普通计数不依赖周期性采样；需要尾延迟分析时由授权调用方短期开启固定大小 histogram。新增大规模快照优先写入调用方映射内存，避免按 CPU 或设备数量扩张内核栈和固定消息结构。

Release QEMU/KVM 的一次 histogram 开关测量为吞吐提升 3.94%、p95 回退 2.77%；另一次 p95 回退 5.4%。这些数据作为观察值，不改变累计计数、权限或默认关闭策略。功能实现不以重复启动 QEMU 做性能基线为前置条件；后续性能报告应记录构建、CPU、加速器、负载和样本数。

## 实现映射

- Process/Thread/SystemStatus UAPI：[system_status.h](../naos/include/naos/system_status.h)、[Process IDL](../idl/system/process.naidl)、[SystemStatus IDL](../idl/system/system_status.naidl)
- SystemInfo 与分页 CPU topology：[SystemInfo IDL](../idl/system/system_info.naidl)、[CPU 信息采集](../naos/src/kernel/arch/cpu_info.cc)
- DMA pinned accounting：[DMA metrics](../naos/includes/kernel/mm/dma_metrics.hpp)、[DMA domain](../naos/src/kernel/pci/dma_domain.cc)
- IPC endpoint metrics：[IPC metrics UAPI](../naos/include/naos/ipc_metrics.h)、[invocation endpoint](../naos/includes/kernel/ipc/invocation.hpp)
- VFS owner snapshots 与进程 I/O usage：`naos/src/usr/rust/vfsd`、`naos/src/kernel/ipc/invocation_process.cc`
- 诊断命令：`naos/src/usr/busybox` 中配置的 `ps`、`free` 与 `time` applets
