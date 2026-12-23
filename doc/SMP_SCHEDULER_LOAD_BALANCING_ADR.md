# ADR: NaOS SMP 调度器原子跨核迁移、初始负载均衡与多核基础优化

- **状态**: Accepted（Phase 1–5 已实施并通过多核 Debug / KASAN / Release 验收）
- **日期**: 2026-12-20
- **目标子系统**:
  - 调度器核心（`naos/src/kernel/scheduler.cc`、`naos/src/kernel/schedulers/*`、`naos/src/kernel/task.cc`、`naos/includes/kernel/cpu.hpp`、`naos/includes/kernel/task.hpp`）
  - 多核基础配套（`naos/includes/kernel/lock.hpp`、`naos/src/kernel/smp.cc`、`naos/src/kernel/mm/vm.cc`、`naos/src/kernel/mm/slab.cc`、`naos/src/kernel/mm/memory.cc`、`naos/src/kernel/arch/io_apic.cc`、`naos/src/kernel/arch/cpu_info.cc`）
- **相关文档**: [`doc/ARCHITECTURE.md`](ARCHITECTURE.md)、[`doc/KERNEL_FOUNDATION_PERFORMANCE_ADR.md`](KERNEL_FOUNDATION_PERFORMANCE_ADR.md)

---

## 1. 背景与问题陈述

当前 NaOS 在多核（SMP）环境下存在两个结构性调度缺陷，导致所有系统服务与用户进程集中在 BSP（CPU 0）运行，且无法安全开启自动负载均衡：

### 1.1 自动迁移协议存在跨核竞态（丢唤醒 / 队列破坏）
- `naos/src/kernel/scheduler.cc` 中硬编码了 `automatic_migration_enabled = false`，自动迁移处于永久关闭状态。
- 现有迁移采用非原子的两阶段异步交接：源核在 `commit_migrate()` 将线程从 `runable_list` 摘除后，写入全局单槽 `thread_to_reschedule`，置位 `on_migrate`，再通过 `IPI_reschedule` 异步通知目标核执行 `reschedule_func -> on_migrate`。
- **窗口期与 TOCTOU 竞态**：
  1. 在“源核已摘除、目标核尚未更新 `thread->cpuid` 并入队”的窗口期内，`update_state` / `update_state_async` / `update_state_sync` 直接按旧 `thread->cpuid` 发送状态更新 IPI，目标旧核队列已无该线程，导致丢唤醒或触发队列状态异常 panic。
  2. 即便在发送前轮询等待 `on_migrate` 清零，由于 `SMP::call_cpu` 是异步入队到 `call_cpu_queue` 并由 `high_task` softirq 延迟执行，线程仍可能在入队后、执行前发生迁移（TOCTOU）。
- **其他关联缺陷**：
  - `completely_fair_scheduler::on_migrate` 将 `vtime` 粗暴重置为 `0`，且 `cpu_task_list_cf_t::min_vruntime` 初始化为 `0` 后从未维护，导致迁移线程与新线程严重饿死目标核老线程。
  - `round_robin_scheduler::on_migrate` 在硬中断内持全局 `reschedule_lock` 调用 `memory::New`，存在中断上下文分配与锁竞争隐患。
  - `migrate_pre_check()` 未在周期结束时重置 `data.calcing_load_fac = 0`，且负载统计漏算当前正在运行的线程。
  - `set_cpu_mask()` 直接改写 `thd->cpumask`，未同步刷新 CFS AVL 树的 `subtree_affinity_mask`，也未处理当前核被排除的情况。

### 1.2 线程创建缺乏跨核初始负载均衡
- `task::new_thread()`、`completely_fair_scheduler::add()` 与 `round_robin_scheduler::add()` 均无条件将 `thread->cpuid` 设为 `cpu::current().id()`。
- 由于早期启动链（`vfsd`、`pcied`、`initd`）全部从 BSP（CPU 0）拉起，所有派生的系统守护进程和用户进程全部继承在 CPU 0 上，AP 核心长期处于 `idle` 状态。

---

## 2. 目标与非目标

### 2.1 目标（Goals）
1. **消除跨核迁移与状态更新竞态**：迁移交接与跨核唤醒/阻塞操作完全原子化，无中间窗口、无 TOCTOU、无丢唤醒。
2. **安全启用自动周期迁移**：默认开启 `automatic_migration_enabled = true`，在多核高并发唤醒/创建/退出场景下稳定运行。
3. **跨核 CFS 公平性**：正确维护每核 `min_vruntime`，新线程、睡眠唤醒线程及迁移线程的 `vtime` 与目标核对齐。
4. **线程创建初始负载均衡**：新创建的普通线程与未显式绑核的进程均匀分散到可用 CPU，同时严格尊重 per-CPU 绑核线程（如 `softirqd`）的亲和性约束。
5. **消除唤醒热路径开销**：移除跨核 `update_state*` 对 `memory::New<update_state_ipi_param>` 和 `SMP::call_cpu` 的依赖。

### 2.2 非目标（Non-Goals）
- 本期不实现 NUMA / L3 Cache 拓扑感知调度（待 CPU 拓扑元数据修正后作为后续迭代）。
- 本期不实现唤醒时跨核迁移（wake-affine / `select_task_rq_fair`），聚焦创建时均衡 + 周期性推迁移（push migration）。
- 本期不改变调度策略大类（仍保持 RR 优先于 CFS 的双调度类结构）。
- 本期将多核基础配套项按 P0/P1/P2 分级纳入路线图：P0（锁原语、TLB shootdown、Slab 缓存）与调度器改造紧密衔接，P1/P2 作为后续阶段独立交付，不阻塞核心调度器上线。

---

## 3. 架构与详细设计

### 3.1 Per-CPU 运行队列锁与数据结构改造

1. **`cpu::cpu_data_t` 新增字段**：
   - `lock::spinlock_t rq_lock;`：保护本核 RR 与 CFS 队列（`runable_list`、`block_list`、`min_vruntime`）。
   - `std::atomic_bool scheduler_ready{false};`：在 `scheduler::init_cpu()` 完成本核队列初始化后以 `release` 置 `true`。
2. **`task::thread_t` 改造**：
   - `cpuid` 改为 `std::atomic<u32> cpuid{0}`。
   - 新增内嵌 `rr_thread_metadata rr_scheduler_data`（替代 `round_robin.cc` 中动态分配的 `thread_data_rr_t`），彻底消除调度器热路径堆分配。
3. **清理旧异步迁移全局状态**：
   - 删除 `thread_to_reschedule`、`reschedule_ready`、`reschedule_lock`、`reschedule_task_push`、`cancel_reschedule`、`thread_attributes::on_migrate` 及 `update_state_ipi` / `update_state_ipi_param`。

### 3.2 锁协议与防死锁规范

- **叶子锁约束（Leaf Lock）**：获取任意核的 `rq_lock` 必须关中断；持 `rq_lock` 期间**禁止**申请堆内存、禁止获取 `process->thread_list_lock`、`wait_queue_t::lock`、`call_cpu_queue_lock` 或其他高层锁。
- **单核定位锁 `lock_thread_rq(thread_t *thd)`**：
  1. 关中断；
  2. 读取 `u32 cpu_id = thd->cpuid.load(std::memory_order_acquire)`；
  3. 获取 `cpu::get(cpu_id).rq_lock`；
  4. 复验 `thd->cpuid.load(std::memory_order_relaxed) == cpu_id`；若不一致则解锁重试。
- **双核有序锁 `lock_two_rqs(u32 a, u32 b)`**：
  - 若 `a == b`，仅锁 `a`；
  - 否则严格先锁 `min(a, b)`，再锁 `max(a, b)`，杜绝 AB-BA 死锁。

### 3.3 原子跨核迁移协议

当源核 `src` 决定将候选线程 `thd` 迁移到目标核 `dst`（`src != dst`）：
1. 关中断，调用 `lock_two_rqs(src, dst)`。
2. 在双锁内复验迁移前置条件：
   - `thd->cpuid.load(relaxed) == src`
   - `thd->state == thread_state::ready`
   - `thd != cpu::get(src).get_task()`（非正在运行）
   - `!thd->exit_lifecycle.started()`
   - `(thd->cpumask.mask & (1ul << dst)) != 0`
   - 若任一条件不满足，直接解双锁放弃本次迁移。
3. **在同一双锁临界区内原子完成交接**：
   - 若为 CFS 线程：按 `src` 的 `min_vruntime` 计算相对偏移 `delta`。
   - 从 `src` 对应调度类的 `runable_list` 摘除 `thd`。
   - `thd->cpuid.store(dst, std::memory_order_release)`。
   - 若为 CFS 线程：按 `dst` 的 `min_vruntime` 重定锚 `vtime`。
   - 插入 `dst` 对应调度类的 `runable_list`。
   - 更新两核及线程的 `migrations_out`、`migrations_in`、`runqueue_length` 与跨核时钟有效性标记。
   - 判断是否需要抢占 `dst`（`dst` 当前为 idle、或迁入线程属于 RT 而 `dst` 跑 CFS、或二者同属 CFS 且迁入线程 `vtime` 更小）。
4. 释放双锁；若需要抢占，发送一次 `SMP::reschedule_cpu(dst)`。

### 3.4 轻量 `IPI_reschedule` 与 `update_state*` / `remove` 重构

- **`IPI_reschedule` 硬中断处理器（`reschedule_func`）**：
  - 仅执行 `if (auto *cur = current()) cur->attributes |= thread_attributes::need_schedule;`，返回 `ok`。无锁、无队列操作、无内存分配。
- **`update_state` / `update_state_async` / `update_state_sync`**：
  - 统一通过 `lock_thread_rq(thread)` 直接在所属核队列上执行 `update_state_locked(owner_cpu, thread, state)`。
  - 若 `state == thread_state::ready`：
    - `owner_cpu == current_cpu` 且 `thread != current()`：置本核 `current()->attributes |= need_schedule`。
    - `owner_cpu != current_cpu`：解锁后发送 `SMP::reschedule_cpu(owner_cpu)`。
  - `update_state_async` 完成后直接递减 `wake_reference`；`update_state_sync` 天然同步完成，无需自旋等远端 IPI。
- **`remove(thread, func, user_data)`**：
  - 在 `lock_thread_rq(thread)` 内将状态转为 `stop` / 摘除队列。
  - 若 `thread` 正在远端核 `owner_cpu` 上处于 `running` 状态，需触发 `owner_cpu` 切出，并保证清理微任务在 `thread` 离开内核栈后执行；若已非 `running`，可直接安全调度清理回调。

### 3.5 上下文切换的内核栈安全（`finish_switch`）

必须保证被切出的线程 `prev` 在完全离开其内核栈之前，不会被其他核从 `runable_list` 迁移并并发运行：
1. `schedule()` 在获取本核 `rq_lock`（关中断）后执行 `prepare_switch_out(cur)` 与 `pick_available_task()`。
2. **持 `rq_lock` 跨越 `task::switch_thread(cur, next)`**（`_switch_task`）。
3. 切入 `next` 的栈后，立刻调用 `scheduler::finish_switch()` 释放当前核 `rq_lock` 并按原中断状态恢复。
4. 首次调度的新线程在 `_kernel_thread` 入口进入业务函数、开中断之前，同样调用一次 `scheduler::finish_switch()`。

### 3.6 CFS `min_vruntime` 维护与 `vtime` 对齐

1. **单调 `min_vruntime` 更新（`update_min_vruntime(rq)`）**：
   - 在 `schedule_tick()`、`add`、`prepare_switch_out`、`pick_available_task`、迁移出队/入队后调用。
   - 取 `cur`（非 idle 且属 CFS）与 `runable_list.front()` 的最小 `vtime` 作为候选值 `v`，仅当 `v > rq->min_vruntime` 时推进 `rq->min_vruntime = v`。
2. **新线程锚定**：`thd->vtime = static_cast<i64>(dst_rq->min_vruntime)`。
3. **跨核迁移对齐**：
   - 离开源核：`delta = clamp(thd->vtime - src_rq->min_vruntime, -max_vtime_credit, max_vtime_lag)`。
   - 进入目标核：`thd->vtime = dst_rq->min_vruntime + delta`。
4. **睡眠唤醒限幅**：`stop -> ready` 时 `thd->vtime = max(thd->vtime, rq->min_vruntime - wakeup_credit)`，兼顾 I/O 响应延迟与防饥饿。

### 3.7 线程创建跨核初始负载均衡

1. **选核策略 `select_initial_cpu(thread_t *thd, scheduler_class cls)`**：
   - 过滤候选核：`id < cpu::count()`、`cpu::get_if_initialized(id) != nullptr`、`cpu.scheduler_ready.load(acquire) == true`、`(thd->cpumask.mask & (1ul << id)) != 0`。
   - 若无候选核，回退到 `cpu::current().id()`。
   - 瞬时负载：`load(i) = runqueue_length(i) + (cpu[i].get_task() != cpu[i].get_idle_task() ? 1 : 0)`。
   - 从全局原子轮转游标 `next_initial_cpu.fetch_add(1, relaxed) % cpu_count` 开始扫描，选择 `load(i)` 最小的核（优先空闲核；同负载时避开 CPU 0）。
2. **Per-CPU 绑核内核线程保护**：
   - 新增 `create_thread_flags::pin_current_cpu`（并在 `new_thread` / 创建路径于 `scheduler::add` **之前** 设置 `thd->cpumask = current_cpu_mask()`）。
   - `idle_task.cc` 中 BSP 与 AP 创建 `softirqd` 时显式携带 `pin_current_cpu`，确保每个核的 `softirqd` 固定在本核启动。
3. **`scheduler::add(thread, cls)`**：
   - 调用 `target_cpu = select_initial_cpu(thread, cls)`；
   - 关中断锁 `rq(target_cpu).lock` -> 写 `thread->cpuid.store(target_cpu, release)` -> 初始化调度元数据与 `vtime` -> 插入 `target_cpu` 队列 -> 解锁；
   - 若 `target_cpu != current_cpu`，发送 `SMP::reschedule_cpu(target_cpu)`。
   - 因 `rq_lock` 是叶子锁且无需同步等远端 IPI，在 `commit_start` 持 `process->thread_list_lock` 期间调用完全无死锁风险。
4. **`set_cpu_mask(thread, mask)` 同步修复**：
   - 持 `lock_thread_rq(thread)` 更新 `cpumask`；
   - 若线程在 CFS `runable_list` 中，先摘除再插入以刷新 `subtree_affinity_mask`；
   - 若当前所属核不在新 `mask` 内：对 `ready` 线程通过有序双锁原子迁移到合法核；对 `running` 线程置 `need_schedule`，切出时执行迁移。

### 3.8 自动迁移触发条件修复

修复 `migrate_pre_check()` 与 `timer_tick()` 中的周期均衡逻辑：
- 满 `load_calc_times` 周期计算完 `recent_load_fac` 后，**重置 `data.calcing_load_fac = 0`**。
- 负载采样包含当前运行的非 idle 线程：`(rr_count + cfs_count + (cur != idle ? 1 : 0)) * 100`。
- 目标核候选同样要求 `scheduler_ready == true`。
- 增加每核迁移冷却时间（如 `>= 10ms`），避免边界负载下乒乓迁移。

---

## 4. 边界条件与并发不变量

| 场景 | 约束与处理方式 |
| --- | --- |
| 早期启动（AP 尚未进入 `init_cpu`） | `scheduler_ready == false` 的核不参与选核与迁移目标，自动回退到 BSP。 |
| 单核环境（`cpu::count() == 1`） | `select_initial_cpu` 直接返回 0；周期迁移直接跳过，无额外跨核开销。 |
| 线程正在退出（`exit_lifecycle.started()`） | 禁止作为迁移候选；`update_state(ready)` 仍按既有规则忽略晚到唤醒。 |
| 进程延迟启动 `commit_start` | 持 `process->thread_list_lock` 调用 `scheduler::add`，仅获取目标核叶子锁 `rq_lock`，严格满足锁序。 |
| 跨核 TSC 非单调平台 | 迁移时沿用现有逻辑将 `thread->state_metrics_valid` 置 `false`，避免负时间差。 |

---

## 5. 多核基础配套问题与演进规划（调度器之外）

开启真实多核调度后，原本因任务集中在 BSP（CPU 0）而被掩盖的跨核锁争用、全核广播与单点串行瓶颈会立即显现。按优先级将配套治理项纳入本 ADR 统筹规划：

### 5.1 P0：多核扩展性关键阻塞项（紧随调度器上线处理）

1. **自旋锁与读写锁升级（`naos/includes/kernel/lock.hpp`）**
   - **现状问题**：
     - `spinlock_t::lock()` 采用不公平的直接 CAS 循环（无 TTAS 先读再 CAS），多核竞争 `rq_lock`、`buddy_lock` 等热锁时会引发严重的缓存行抖动（cache-line bouncing）与饥饿；`unlock()` 默认 `seq_cst` 语义过重。
     - `rw_lock_t` 在读者持续进入时会饿死写者，且 `unlock_read()`/`unlock_write()` 缺少非法状态断言（存在两处未完成 `TODO`）。
   - **目标方案**：
     - 将 `spinlock_t` 升级为 **Ticket Spinlock**（FIFO 公平、读端 `acquire`/写端 `release`、自旋仅读不写）。
     - 为 `rw_lock_t` 增加写者等待标记以消除写者饥饿，并补齐调试期非法解锁断言。

2. **TLB Shootdown 精准化（`naos/src/kernel/smp.cc`、`naos/src/kernel/mm/vm.cc`）**
   - **现状问题**：`SMP::flush_all_tlb()` 无条件向全部其他核心广播 `IPI_tlb` 并同步自旋等待所有核应答，且目标核直接重载整个 CR3，误伤无关进程 TLB。多核并发 `fork`/COW/`mmap`/`munmap` 时开销巨大。
   - **目标方案**：
     - 在 `mm_info_t` 中维护 `active_cpu_mask`（切入/切出地址空间时原子更新），TLB shootdown 仅向掩码内的活跃核心发送 IPI。
     - 支持按页范围的小规模失效使用 `invlpg`（超过阈值再退化为 CR3 重载），并合并批量页表修改的 shootdown。

3. **Slab Per-CPU 对象缓存与 Buddy 争用缓解（`naos/includes/kernel/mm/slab.hpp`、`slab.cc`、`memory.cc`）**
   - **现状问题**：`slab_group` 每次分配/释放均需获取 `slab_lock` 写锁；`buddy_lock` 为全局单锁。多核高频 IPC 消息、Channel、缺页、定时器分配会迅速在 `kmalloc-*` 与页分配路径形成锁瓶颈。
   - **目标方案**：
     - 为 `kmalloc-*` 热路径 slab 增加 Per-CPU 小型 freelist / magazine 本地缓存（本地快路径仅需关中断，跨核批量补充/回收再取 `slab_lock`）。
     - 评估为 Buddy 按阶数或 Per-CPU 页缓存（PCP）分担高频单页分配/释放压力。

### 5.2 P1：多核吞吐与功能完整性项

4. **2MiB 大页 COW 补齐（`naos/src/kernel/mm/vm.cc`）**
   - 补齐 `vm.cc` 中未完成的 `big page COW` 路径（按需拆分或整页拷贝），避免大页映射在 `fork` 写时复制场景出现异常。

5. **外部设备中断（IOAPIC / MSI）亲和性均衡（`naos/src/kernel/arch/io_apic.cc`、`irq.cc`）**
   - 默认中断路由目前偏向 BSP（CPU 0），高 I/O 场景（如 VirtIO block/net）会导致 CPU 0 硬中断与 `softirqd` 过载。
   - 改造 MSI 向量分配支持按在线核心轮转指定目标 APIC ID，将设备中断负载分散到多核。

6. **内核单 Worker 串行点横向扩展（`naos/src/kernel/task/builtin/idle_task.cc`）**
   - `kernel_dispatch_worker`（内核 IPC 分发）与 `pager_worker`（数据面缺页处理）当前均为单内核线程。
   - 后续按负载需求扩展为多线程 worker pool 或 per-CPU worker，消除多核并发调用下的串行排队。

### 5.3 P2：拓扑感知与底层细节完善

7. **CPU 物理拓扑识别修正（`naos/src/kernel/arch/cpu_info.cc`）**
   - 修正 `chip_index` 计算与核心/SMT/Cache 层级拓扑信息，为后续调度器演进至 Cache 亲和与 SMT 感知均衡提供准确数据基础。

---

## 6. 分阶段实施计划

### Phase 1：锁原语加固 + Per-CPU `rq_lock` 与去异步 IPI
- 优先将 `spinlock_t` 升级为 Ticket Spinlock，修复 `rw_lock_t` 写者饥饿与断言（P0-1）。
- 引入 `rq_lock`、`scheduler_ready`、原子 `cpuid`、内嵌 RR 元数据、`finish_switch` 栈保护。
- 重写 `update_state*`、`remove` 与轻量 `IPI_reschedule`。
- 保持 `automatic_migration_enabled = false`，验证全系统启动与多核唤醒零回归。

### Phase 2：CFS `min_vruntime` 与线程创建初始负载均衡
- 实现 `update_min_vruntime`、新线程与睡眠唤醒 `vtime` 锚定。
- 实现 `select_initial_cpu` 与 `pin_current_cpu`（覆盖 `softirqd` 等绑核线程）。
- 验证启动后系统服务与用户进程分布到多个核心。

### Phase 3：原子周期迁移上线与稳定性压测
- 实现有序双锁原子迁移与 `vtime` 跨核归一化。
- 修复 `migrate_pre_check` 与 `set_cpu_mask`。
- 将 `automatic_migration_enabled` 切换为 `true`，完成多核压测与指标验收。

### Phase 4：多核内存与 TLB 扩展性优化（P0-2 / P0-3）
- 实现基于 `active_cpu_mask` 与 `invlpg` 的精准 TLB shootdown。
- 为 `kmalloc-*` slab 引入 Per-CPU 对象缓存，降低多核并发分配锁争用。

### Phase 5：I/O 中断均衡、并发 Worker 与拓扑演进（P1 / P2）
- 补齐大页 COW、MSI 多核轮转亲和、按需扩展 `pager_worker`/`kernel_dispatch_worker`、修正 `cpu_info` 拓扑元数据。

---

## 7. 验收标准与测试计划

1. **构建与基础启动**：
   - 全量构建 `cmake --build build-debug -j` 通过，无新增告警。
   - 多核 QEMU（`-smp 4`）正常启动至交互 Shell，无 `KLOG_PANIC`、无死锁、无 `discarding stale RR runnable entry` 或 `CFS failed` 日志。
2. **多核分布可观测性**：
   - 通过内核系统指标（`cpu_metrics_t` / 观测工具）确认：`vfsd`、`pcied`、`initd` 及并发用户进程分布于所有在线核心，各 AP 核心的 `context_switches` 与 `user_time_ns` 均明显非零。
   - 每个核各自的 `softirqd` 仍固定运行在对应 CPU 上。
3. **并发正确性与压力验证**：
   - 高并发多线程 `wait_queue` / `futex` / IPC 唤醒压测：零丢唤醒、无永久卡死。
   - 高频 `fork` / `exec` / `exit` + `set_cpu_mask` 动态变更压测：无 use-after-free、无栈踩踏（配合 KASAN 构建验证）。
   - CPU 密集型负载倾斜测试：验证 `migrations_out` / `migrations_in` 增长且负载迅速收敛，无明显乒乓抖动。
4. **配套优化验收（Phase 4 / Phase 5）**：
   - Ticket Spinlock / `rw_lock_t` 在多核高争用压测下无饥饿与非法解锁触发。
   - 多核 `fork`/`mmap` 压测下 `tlb_shootdown` IPI 次数显著下降，不向无关核心广播。
   - Slab Per-CPU 缓存上线后，多核高频 IPC / 分配场景下 `slab_lock` 争用明显降低，内存回收无泄漏。
