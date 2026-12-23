# ADR: NaOS Tickless 时钟（NOHZ idle / Full NOHZ + TSC-deadline）

- **状态**: Accepted（已实施，设计说明与验收记录见 [`TICKLESS_CLOCK_DESIGN.md`](TICKLESS_CLOCK_DESIGN.md)）
- **日期**: 2026-12-22
- **范围**: x86-64 内核定时器、调度、CPU 时间记账、profiler

## 0. 已确认的决议

| # | 决议 |
|---|---|
| D1 | 新增内核参数 `nohz=off\|idle\|full`,默认 `idle`(`on`=`idle`) |
| D2 | `full` 纳入范围,需显式开启 |
| D3 | 保底 tick 为 1Hz;**CPU 空闲且没有到期定时器时不保留保底 tick**(回绕型时钟除外,见 §4) |
| D4 | profile 采样改用独立的采样源,不再借用调度 tick |
| D5 | syscall 路径多一次原始 TSC 读取,已接受 |
| D6 | `on_tick`(定时器处理路径)必须优化 |
| D7 | 必须支持 LAPIC TSC-deadline 模式 |
| D8 | 孤儿 channel 回收重试:只在线程创建失败时排定一次性定时器,由 BSP idle 唤醒后重试(R3.4) |
| D9 | AMD-Vi 故障轮询:本期不做中断驱动,静默时退避到 100ms,有事件立即回到 1ms(R3.9) |
| D10 | 验收环境以 KVM `-cpu host,migratable=off,+invtsc` 为主,TCG 仅做功能验证(§10) |
| D11 | `full` 模式对所有 CPU 一视同仁,不设 housekeeping CPU(R5.11) |

## 1. 背景与现状(依据代码)

定时器核心已是 dynamic-tick 结构:LAPIC one-shot、每 CPU 一棵 deadline AVL 树、队列空时取消硬件定时器、clock 与 event_source 解耦([timer.cc](file:///home/fox/code/naos/naos/src/kernel/timer.cc)、[local_apic.cc](file:///home/fox/code/naos/naos/src/kernel/arch/local_apic.cc)、[event_source.hpp](file:///home/fox/code/naos/naos/includes/kernel/time/event_source.hpp))。

### 1.1 周期性使用者

| 使用者 | 周期 | 位置 |
|---|---|---|
| 调度 tick,每 CPU 自我重挂 | 5ms | [scheduler.cc:224, 480](file:///home/fox/code/naos/naos/src/kernel/scheduler.cc#L480) |
| 墙钟 `time_tick`(仅 BSP) | 1s | [clock.cc:22](file:///home/fox/code/naos/naos/src/kernel/clock.cc#L22) |
| 终端刷新 | 约 16.7ms | [terminal.cc:483](file:///home/fox/code/naos/naos/src/kernel/terminal.cc#L483) |
| AMD-Vi 故障轮询 | 1ms | [amd_vi_kernel_adapter.cc:205](file:///home/fox/code/naos/naos/src/kernel/iommu/amd_vi_kernel_adapter.cc#L205) |
| BSP 空闲循环靠 tick 唤醒 `HLT`,以重试孤儿 channel 回收 | 5ms | [idle_task.cc:325](file:///home/fox/code/naos/naos/src/kernel/task/builtin/idle_task.cc#L325) |
| profile 采样借用 LAPIC 定时器中断 | 会话频率 | [interrupt.cc:101](file:///home/fox/code/naos/naos/src/kernel/arch/interrupt.cc#L101) |

### 1.2 依赖"每 tick 一次"的逻辑

- RR 时间片:`rest_span--` 每 tick 减一([round_robin.cc:143](file:///home/fox/code/naos/naos/src/kernel/schedulers/round_robin.cc#L143))。
- CFS:`vtime += vtime_delta` 每 tick 加一次([completely_fair.cc:393](file:///home/fox/code/naos/naos/src/kernel/schedulers/completely_fair.cc#L393))。
- 线程 user/sys 时间、CPU 的 user/kernel/idle 时间分类,均在 tick 时按"被中断时所处状态"采样([scheduler.cc:478](file:///home/fox/code/naos/naos/src/kernel/scheduler.cc#L478))。
- 负载均衡:10ms 窗口与 `load_calc_times` 按 tick 数累计。
- 负载平均值只在 BSP 的 tick 上采样。
- `get_current_clock()` 返回 `time_tick` 缓存值,实际精度 1 秒。

### 1.3 定时器中断路径的开销(现状)

- **每次编程**(`arm`):`local_disable`(读+写 LVT)、写 divide、写 initial count、`local_enable`(读+写 LVT),约 6 次 xAPIC MMIO 访问,每次写后带 `mfence`。虚拟机里每次 MMIO 都可能 VM-exit。
- **每次触发**:`local_disable`(2 次)、`program_counter(0)`(2 次)、`EOI`(1 次),再加上重新装载。
- **软中断分发**:`on_interrupt` 先 `raise_soft_irq(timer)`,再由 `do_irq` 尾部 `global_soft_irq_func` 扫描所有 soft vector 的 pending 位,对每个有 pending 的 vector 取读锁、遍历注册表后才调用 `on_tick`。
- **时钟读取**:一次定时器中断里 `begin_irq`、`end_irq`、`on_tick` 的循环、`rearm` 各自读一次时钟。
- **时钟换算**:TSC clock 的 `now_ns()` 使用 `try_mul_div_floor(delta, 1e9, freq)`([tsc.cc:35](file:///home/fox/code/naos/naos/src/kernel/arch/tsc.cc#L35)),需核实是否走宽整数除法。
- **每个 CPU 启动时**要用 20ms 的忙等去校准 LAPIC 定时器频率(没有 CPUID.16 时,[local_apic.cc:calibrate_frequency](file:///home/fox/code/naos/naos/src/kernel/arch/local_apic.cc))。

## 2. 目标与非目标

**目标**
- G1:空闲 CPU 在没有到期定时器时不产生定时器中断(TSC、pvclock 时钟下)。
- G2:`nohz=full`:CPU 上只有一个可运行任务时不产生调度 tick,只保留 1Hz。
- G3:调度、墙钟、CPU 时间统计的正确性与 tick 频率无关。
- G4:用户可见的睡眠、timerfd、futex 超时、`clock_gettime` 语义不变;`CLOCK_REALTIME` 分辨率提升到亚毫秒。
- G5:定时器编程与中断路径的开销显著下降(见 §7)。
- G6:可观测、可开关、可回退。

**非目标**
- MWAIT 深层 C-state 与 ARAT 管理(另立项)。
- x2APIC 启用(当前代码里被注释掉,不在本期)。
- PMU 采样。
- 用户态 ABI 变更。

## 3. 内核参数

| 参数 | 取值 | 默认 | 说明 |
|---|---|---|---|
| `nohz` | `off` / `idle` / `full`;兼容 `on`、`1`(=`idle`)、`0`(=`off`) | `idle` | 见 §5 |
| `lapic_timer` | `auto` / `oneshot` / `tscdeadline` | `auto` | `auto`:满足 §6 条件时用 TSC-deadline,否则 one-shot;`tscdeadline` 强制,不满足则 panic 并给出原因 |

通过现有的 [cmdline](file:///home/fox/code/naos/naos/includes/kernel/cmdline.hpp) 解析。启动日志必须打印最终生效的组合与降级原因,例如:

```
nohz: mode=full requested=full clock=tsc lapic-timer=tsc-deadline fallback-tick=1Hz(busy only)
nohz: mode=off requested=idle reason=clock-pit
```

**降级规则**

| 条件 | 结果 |
|---|---|
| 选中的时钟是 PIT | `nohz` 强制 `off`(PIT 约 1ms 回绕,1Hz 保底 tick 无法覆盖) |
| 选中的时钟是 ACPI PM | `idle`/`full` 允许,但保底 tick 在空闲时**也保留 1Hz**(24 位计数器约 4.7s 回绕,扩展计数器按半量程约 2.3s 判定) |
| `full` 但无 `constant_tsc`(无法使用原始 TSC 记账) | 降为 `idle` |
| TSC 与 pvclock 时钟 | 无限制 |

## 4. 保底 tick(1Hz)

- **适用对象**:
  - 处于 `busy_stopped` 状态(见 §5.3)的 CPU:持续保留。
  - 时钟源为 ACPI PM 时:所有 CPU 在任何状态下保留。
- **不适用**:TSC 或 pvclock 时钟下的 `idle_stopped` CPU 不保留。
- **保底 tick 的处理函数**(`housekeeping_tick`):
  1. 补账(user/sys/irq 时间)。
  2. 按时间补算负载平均。
  3. 检查本 CPU 就绪队列和迁移请求,必要时恢复 5ms tick。
  4. 时间片检查(见 R4.3)。
- 保底 tick 不做的事:周期性负载均衡窗口累计(改由事件触发,见 R4.8)。

## 5. 功能需求

### 5.1 阶段 0:前置修正(与 tickless 无关,可独立交付)

| ID | 需求 |
|---|---|
| R0.1 | `timeclock::get_current_clock()` 改为即时计算:RTC 基准 + 单调时钟,不依赖 `time_tick` 缓存。相同表达式用于 timerfd REALTIME 与 `clock_gettime(REALTIME)` |
| R0.2 | CFS 的 `vtime` 推进改为按实际执行时间计:`vtime += delta_ns * vtime_delta / tick_ns`(使用定点,避免截断;`tick_ns` 取 5ms 以保持与现有数值的兼容) |
| R0.3 | RR 时间片由"tick 次数"改为"纳秒预算":原 `(static_priority+1000)/100` 个 tick 等价换算为 `× 5ms` |
| R0.4 | 负载均衡的 10ms 窗口与 `load_calc_times` 改为基于时间戳 |
| R0.5 | 负载平均改为惰性计算:读取时与任一 CPU 的 tick 处理中,若距上次采样 ≥ 5s,则按流逝周期数 `n` 补算 EWMA(按 `n` 次同一采样值)。采样权限用原子 CAS 争抢,不再限定 BSP |
| R0.6 | `time_tick` 删除 |
| R0.7 | CPU 时间记账改为"状态机 + 时间戳":每 CPU 持有 `acct_state`(`idle`/`user`/`kernel`/`irq`)与 `acct_stamp`;`account(new_state, now)` 把 `now - acct_stamp` 记入旧状态。阶段 0 里由 tick 调用,以便为阶段 5 铺路 |

### 5.2 阶段 1:LAPIC 编程路径优化与 TSC-deadline

#### 5.2.1 One-shot 路径瘦身(所有机器通用)

| ID | 需求 |
|---|---|
| R1.1 | LVT timer 初始化后保持 unmasked,one-shot 模式;`arm` 只写一次 initial count。去掉每次 `arm` 里的 `local_disable`/`local_enable` 读改写 |
| R1.2 | 中断触发后不再写 `local_disable` 与 `program_counter(0)`(one-shot 到 0 自动停止)。陈旧中断由现有的 `armed_`/generation 检查丢弃 |
| R1.3 | `cancel` 仍写 initial count=0 以停止计数 |
| R1.4 | divide 配置只在 `start_cpu` 时写一次 |
| R1.5 | 每次 `arm` 的 APIC 寄存器访问次数 ≤ 1 次写(外加至多 1 次 `mfence`);每次触发+EOI 的访问次数 ≤ 1(EOI) |

#### 5.2.2 TSC-deadline 事件源(新)

| ID | 需求 |
|---|---|
| R1.6 | 新增 `arch::APIC::tsc_deadline_event_source`,实现 `timeclock::event_source` 接口,与 one-shot 事件源并存 |
| R1.7 | 使用条件(全部满足才可选):`CPUID.1:ECX[24]`(TSC-deadline);TSC 频率已知(见 R1.9);并且满足下列之一:(a)不变 TSC(`CPUID.80000007:EDX[8]`);(b)运行在 hypervisor 下且已选用 KVM pvclock 并带 stable 位。原因:本内核空闲只使用 `HLT`(C1),TSC 不停;QEMU `-cpu host` 默认不暴露不变 TSC 位,若强制要求会让 KVM 下永远选不到 TSC-deadline |
| R1.8 | 编程方式:LVT timer 置 TSC-deadline 模式(bit18:17=10b)并 unmask;`arm` 为 `wrmsr(IA32_TSC_DEADLINE=0x6E0, rdtsc() + ticks)`;取消/停止为 `wrmsr(0x6E0, 0)`。切换 LVT 模式后按 Intel SDM Vol.3 §10.5.4.1 做必要的 fence。不需要 divide 与 initial count |
| R1.9 | TSC 频率来源优先级:CPUID.15H → 已选 TSC clock 的 `frequency_hz` → pvclock 的 `tsc_to_system_mul/shift` 反推 → 用参考时钟校准(现有 TSC `calibrate`)。每 CPU 共用同一个全局频率值 |
| R1.10 | ns→TSC ticks 转换:向上取整,64 位饱和;使用预计算的定点乘数(见 R2.5),不在热路径里做宽整数除法 |
| R1.11 | 不再需要 20ms 的 LAPIC 频率校准;`start_cpu` 的启动耗时相对 one-shot 校准路径下降(见 AC-P9) |
| R1.12 | 保持与 one-shot 相同的 generation 语义:`arm` 的 generation 必须单调递增;陈旧中断被丢弃;`is_armed`/`armed_generation` 行为一致 |
| R1.13 | 过去的 deadline:写入后立即触发,不视为错误(在 `deadline_request.is_valid()` 之后的竞态下是正常情况) |
| R1.14 | 不允许早于 deadline 触发:TSC 频率估计取保守值(`floor`),ticks 取 `ceil`;若硬件早触发,`on_tick` 的时间重判会重新编程,并计入 `early_fires` 计数 |
| R1.15 | `lapic_timer=auto` 时优先 TSC-deadline;不满足则回到 one-shot;`start_cpu` 失败时回退 one-shot 并告警,不 panic(强制模式除外) |
| R1.16 | 所有 CPU 使用同一种事件源类型(避免混合行为);AP 在 `start_cpu` 失败时与 BSP 的选择保持一致并 panic |

### 5.3 阶段 2:定时器处理路径(`on_tick`)优化

| ID | 需求 |
|---|---|
| R2.1 | **专用快速路径**:事件源中断处理器在 EOI 之后,通过每 CPU 的专用标志 `timer_due` 直接调用 `timer::handle_due()`,绕过通用 soft vector 的 pending 扫描、注册表读锁和 `soft_handler` 委托。执行上下文与现状相同(中断关闭、中断栈、preempt 关闭、`in_soft_irq` 语义保持) |
| R2.2 | 超出 `max_due_timer_callbacks_per_tick`(现为 32)的剩余工作仍然重新触发,不得无界占用中断上下文 |
| R2.3 | **时钟读取次数**:一次定时器中断,在只有一个到期回调的情况下,时钟读取 ≤ 2 次(进入时 1 次;所有回调执行完之后重新评估 1 次)。`begin_irq`/`end_irq` 的时间戳与 `on_tick` 共用同一次读取,回调执行后才重新读取 |
| R2.4 | `rearm` 在一次中断处理里最多执行一次,放在回调全部处理完成之后,而不是每处理完一个回调就重新评估 |
| R2.5 | TSC clock 的 `now_ns()` 使用预计算的 `mult`/`shift` 定点换算(类似 clocksource),避免热路径宽整数除法。要求:换算误差 ≤ 1ppm,保持单调,不溢出 |
| R2.6 | 新的 earliest deadline 与当前已编程的 deadline 相差 < 1µs 时不重新编程 |
| R2.7 | `get_event_clock()`/`get_event_source()` 在每 CPU 数据中缓存指针,不重复检查 `has_init` 与类型 |
| R2.8 | 保持语义:回调不早于 deadline;`cancel` 的并发语义(等待活动回调完成、回调内自取消返回 false)不变;`diagnostics()` 计数器含义不变 |
| R2.9 | 新增并暴露计数器:`timer_irqs`、`timer_irqs_spurious`、`early_fires`、`rearm_skipped`、`callbacks_run` |

### 5.4 阶段 3:Idle tickless(`nohz=idle`)

Tick 状态机(每 CPU):

| 状态 | 含义 |
|---|---|
| `periodic` | 5ms 调度 tick 运行(`nohz=off`,或需要 tick) |
| `idle_stopped` | 当前运行 idle 线程,调度 tick 已取消 |
| `busy_stopped` | 单任务运行,5ms tick 已取消,仅 1Hz 保底(仅 `full`) |

| ID | 需求 |
|---|---|
| R3.1 | 切入 idle 线程且本 CPU 就绪队列为空(含 RT 与 CFS)时,取消该 CPU 的调度 tick,进入 `idle_stopped` |
| R3.2 | 离开 idle(新线程入队、迁移进来、被唤醒)时,在把线程提交给调度之前恢复 `periodic`,保证新线程第一次切入后即受时间片约束 |
| R3.3 | 恢复 tick 时:补记 idle 时间(`now - acct_stamp`);重新装载下一次 tick 的 deadline 为 `now + 5ms` |
| R3.4 | 孤儿 channel 回收:现状是 `channel-gc` 内核线程由等待队列事件唤醒(无轮询);idle 循环里的 `retry_orphaned_channel_collector` 只用于"创建该线程因分配失败而重试"([channel.cc:2105-2160](file:///home/fox/code/naos/naos/src/kernel/ipc/channel.cc#L2105))。改为:仅在线程创建失败时,在 BSP 上按现有退避(100ms 起,最大 1s)排定一个一次性定时器,其到期中断唤醒 idle 的 `HLT`,由 idle 循环(非定时器上下文)重试创建;创建成功后不再排定。idle 循环不再无条件依赖周期唤醒 |
| R3.5 | 空闲且没有定时器时,TSC 与 pvclock 下该 CPU 的硬件定时器处于未装载状态(`HLT` 直到被中断/IPI 唤醒) |
| R3.6 | ACPI PM 时钟下,所有 CPU 保留 1Hz 保底 tick,保证 24 位计数器扩展不丢周期 |
| R3.7 | 所有 CPU 的 `HLT` 路径不再要求 tick 唤醒来做轮询类工作(通过评审确认) |
| R3.8 | 终端刷新:有脏数据才排定一次刷新(最长 1/60s 合并窗口),无脏数据不排定。`panic_mode` 行为不变 |
| R3.9 | AMD-Vi 故障处理:本期保持轮询(现有 IOMMU 事件日志没有接入自身的 MSI,接入需要新的中断路由,范围过大),但加入退避:连续 1 秒无事件后,轮询间隔升到 100ms;任何事件出现立即回到 1ms。风险:故障隔离(quarantine)的检测延迟在静默期最多增加到 100ms,需安全评审确认。**使用 AMD-Vi 的机器空闲时约 10 次/s 定时器中断,不满足 P7,属于文档化例外**;中断驱动作为后续独立需求 |
| R3.10 | 提供 `nohz` 模式的运行时只读查询(日志与 metrics),不要求运行时切换 |

### 5.5 阶段 4:独立 profile 采样源

| ID | 需求 |
|---|---|
| R4.1 | 采样不再依赖调度 tick 或共享的 LAPIC 定时器中断路径。新增每 CPU 的"采样 deadline"槽位,与 timer 队列的 earliest deadline 取最小值后一起编程到事件源 |
| R4.2 | 采样 deadline 到期时,在**硬中断上下文**直接调用 `task::sample_profile_on_timer_irq(regs)`(这需要被中断的 `regs_t`),随后按 `period_ns` 以**绝对时间**推进下一个采样点(`next += period`,不累积漂移;若落后超过一个周期则追赶到 `now + period`) |
| R4.3 | 无 profile 会话覆盖该 CPU 时,采样槽位为空,零开销 |
| R4.4 | 会话启动/停止/过滤变化(`tids`、`cpus`)时,通过现有 IPI 通道通知目标 CPU 更新采样槽位 |
| R4.5 | 采样与调度 tick 状态互不依赖:`idle_stopped`、`busy_stopped` 下采样频率不变;采样不阻止 tick 停止 |
| R4.6 | 保持 profile 协议与记录格式不变([profile_session.hpp](file:///home/fox/code/naos/naos/includes/kernel/task/profile_session.hpp)) |
| R4.7 | 采样中断里 `timer_was_kernel_space` 的判定改为直接读 `regs->cs`,不再依赖中断路径上的另一处 `set_timer_kernel_space` |

### 5.6 阶段 5:Full nohz(`nohz=full`)

**进入 `busy_stopped` 的条件**(全部满足,在 `schedule()` 提交切换之后与每次状态变化时检查):
1. 当前线程不是 idle,且是 CFS 或 RR 线程。
2. 本 CPU 就绪队列(RT + CFS)中没有其他可调度线程。
3. 本 CPU 没有待处理的 `affinity_pending`、迁移请求或 `need_schedule`。
4. 本 CPU 的时钟满足 `constant_tsc`(§3)。

**退出 `busy_stopped`(恢复 5ms tick)的触发**:
- 就绪队列出现第二个可运行线程(入队、迁移进来、被唤醒)。
- RT 线程就绪。
- 当前线程的 CPU 亲和性变化导致需要迁移。
- 当前线程切换(需要重新评估进入条件)。
- 保底 tick 里发现上述条件之一。

| ID | 需求 |
|---|---|
| R5.1 | 停止调度 tick 后保留 1Hz `housekeeping_tick`(§4) |
| R5.2 | 恢复触发点放在 `scheduler::add`、`update_state(ready)`、`migrate_locked`、`set_cpu_mask` 里,与已有的 `request_reschedule` 处于同一处理链,持锁顺序为 `rq_lock` → tick 状态,恢复动作不在持有 `rq_lock` 时分配内存 |
| R5.3 | **vtime 记账**(替代 tick 采样):在以下边界调用 `account(new_state, tsc_now)`,只做加法与赋值,不做换算:syscall 入口(`klib.S` 的 `swapgs` 之后,已有 `naos_record_syscall` 钩子)、syscall 出口(`sysretq` 之前)、中断入口/出口([interrupt.S](file:///home/fox/code/naos/naos/src/kernel/arch/interrupt.S))、异常入口/出口([exception.S](file:///home/fox/code/naos/naos/src/kernel/arch/exception.S))、线程切换 |
| R5.4 | 记账使用**不带序列化的原始 `rdtsc`**,累加原始 TSC 周期数(`u64`);换算为 ns 延后到读取(metrics、`/proc`、profile 统计)时。不使用 `read_tsc_ordered()` 与 pvclock 读取。线程迁移到另一 CPU 时,以该 CPU 的 `acct_stamp` 重新起算(需要 `constant_tsc` 且各 CPU TSC 同步,否则 `full` 降级为 `idle`) |
| R5.5 | 仅在 `nohz=full` 时启用边界记账代码路径,`off`/`idle` 不付出任何额外开销。用启动时选择的函数指针或跳转补丁实现,而不是每次分支判断 |
| R5.6 | 每线程的 `statistics.user_time/sys_time` 与每 CPU 的 `user/kernel/idle/irq` 时间在 `full` 下由边界记账维护,`periodic` 与 `idle` 下仍由 tick 维护,语义一致(同一单位、同一累加) |
| R5.7 | CFS:`busy_stopped` 期间 vtime 按实际执行时间推进,在恢复 tick、每次 `schedule()`、保底 tick 时补账。RR:时间片预算同样补账。唯一任务无需抢占,其他任务入队时的 `should_preempt` 判定使用补账后的数值 |
| R5.8 | 负载均衡:`busy_stopped` 的 CPU 不主动均衡;由 `periodic` 的繁忙 CPU 推送。保底 tick 若发现本 CPU 就绪队列增长则恢复 tick |
| R5.9 | CPU 本地的定时器(IPC deadline、futex 超时、timerfd、sleep)照常按 deadline 触发,不受停调度 tick 影响 |
| R5.10 | `need_schedule` 与抢占点语义不变:`busy_stopped` 的 CPU 仍通过 reschedule IPI 与唤醒路径响应抢占 |
| R5.11 | 不设 housekeeping CPU:所有 CPU 都可进入 `busy_stopped`。全局周期性职责(负载平均)已改为惰性计算(R0.5),不依赖任何固定 CPU |

## 6. 条件与降级总览

| 条件 | `off` | `idle` | `full` |
|---|---|---|---|
| 时钟=PIT | 是 | 降为 off | 降为 off |
| 时钟=ACPI PM | 是 | 是(所有 CPU 1Hz 保底) | 是(所有 CPU 1Hz 保底) |
| 时钟=TSC/pvclock | 是 | 是(空闲无 tick) | 是 |
| 无 `constant_tsc` | 是 | 是 | 降为 idle |
| 有 TSC-deadline 且(不变 TSC 或 KVM pvclock stable) | 事件源自动选 TSC-deadline | 同左 | 同左 |

## 7. 性能需求

### 7.1 度量方法与基线

- 基线在任何实现开始前采集,记录于本 ADR 的附录或设计文档,所有目标按基线的相对值或绝对值判定。
- 每 CPU 的 `timer_irqs`、一次定时器中断 `begin_irq→end_irq` 的耗时(已有 `irq_time_ns`)、`arm` 的 TSC 周期数、APIC 寄存器访问计数、clock 读取计数。
- 采样周期不少于 30 秒,重复 5 次取中位数,报告 p50/p99。
- 对比维度:`nohz` ∈ {off, idle, full} × `lapic_timer` ∈ {oneshot, tscdeadline} × 时钟 ∈ {tsc, pvclock} × SMP ∈ {1, 4}。

### 7.2 性能预算

| 编号 | 项目 | 目标 |
|---|---|---|
| P1 | 每次 `arm` 的 APIC 寄存器 MMIO 写次数(one-shot) | ≤ 1(基线约 4 写 + 2 读) |
| P2 | 每次 `arm` 的 MSR 写次数(TSC-deadline) | = 1 次 `wrmsr`,不读 LVT |
| P3 | 一次定时器中断 APIC 寄存器访问次数(含 EOI) | one-shot ≤ 1;TSC-deadline ≤ 1 |
| P4 | 单个到期回调的定时器中断总耗时(`begin_irq→end_irq`) | 相对基线下降 ≥ 30%(one-shot),TSC-deadline 再下降 ≥ 20% |
| P5 | 一次定时器中断的时钟读取次数 | ≤ 2(单回调) |
| P6 | TSC `now_ns()` 耗时 | 相对基线下降 ≥ 50%(或 ≤ 20 周期,取其一) |
| P7 | 空闲 CPU 的定时器中断频率(TSC 或 pvclock) | idle/full 模式 ≤ 1/s;空闲无定时器时 ≤ 0.2/s 的目标值为 0 |
| P8 | `full` 下单任务独占 CPU 的定时器中断频率 | ≤ 1.2/s(1Hz 保底 + 偶发) |
| P9 | AP 启动的 LAPIC 定时器初始化耗时 | TSC-deadline 下去掉 20ms 的校准,每 CPU 减少约 20ms |
| P10 | null syscall 延迟(`nohz=off` 与 `idle`) | 与基线相比波动 ≤ ±1% |
| P11 | null syscall 延迟(`nohz=full`,tick 已停) | 相对基线增加 ≤ 80 TSC 周期,且 ≤ 5% |
| P12 | 上下文切换(两线程 ping-pong)延迟 | `off`/`idle` 相对基线波动 ≤ ±2%;`full` ≤ +3% |
| P13 | `nohz=off` 下整体吞吐(例如编译式 CPU-bound 负载) | 不劣于基线 -1% |
| P14 | 虚拟机内每秒 VM-exit 次数(可选,宿主机侧采集) | idle 场景下比 `off` 降低 ≥ 95% |

### 7.3 热路径纪律(实现约束)

- 热路径(syscall 进出、中断进出、`arm`、`handle_due`)内不得分配内存、不得取阻塞锁、不得调用日志。
- 热路径内的时间值保持 TSC 原始周期,避免除法。
- 每 CPU 数据避免跨缓存行共享(`acct_state`、`acct_stamp`、tick 状态各自对齐到每 CPU 数据结构,不与其他 CPU 写入的字段共享缓存行)。
- 对 `full` 的 syscall 边界代码,汇编实现中不引入额外的分支预测难点(采用启动期补丁或每 CPU 函数指针,不做运行期 `if`)。

## 8. 可观测性

每 CPU 累计并通过现有 metrics 通道暴露,同时每 10 秒(可配置)写入 `kernel_out.log` 一行汇总:

| 计数器 | 含义 |
|---|---|
| `timer_irqs` / `timer_irqs_spurious` / `early_fires` | 定时器中断总数、陈旧数、早触发数 |
| `tick_stops` / `tick_restarts` | 停止与恢复次数 |
| `tick_restart_reason[*]` | 恢复原因:`wakeup`、`migrate_in`、`rt_ready`、`affinity`、`housekeeping`、`mode` |
| `nohz_idle_ns` / `nohz_busy_ns` | 在 `idle_stopped`/`busy_stopped` 状态累计的时间 |
| `housekeeping_ticks` | 保底 tick 次数 |
| `arm_count` / `arm_skipped` | 编程次数与被跳过的次数 |
| `apic_reg_reads` / `apic_reg_writes` / `tsc_deadline_writes` | 定时器相关寄存器访问次数 |
| `sampler_hits` | profile 采样次数 |
| `acct_boundary_events` | `full` 下的边界记账次数 |

## 9. 验收标准

所有测试遵循 AGENTS.md:

- 用 `util/run.py` 起 QEMU,每次运行使用独立的 build 目录;用 `util/vcon.py` 采集输出。
- 不由 `util/run.py` 读取串口日志;判定逻辑放在测试专用的包装脚本里。
- 不用 Python 读取或解析 C++ 源码做测试;行为测试用内核内的 smoke 与 QEMU 运行。
- 测试入口放在被提交的 `/etc/init.sh` 或通过 `vcon` 调用,不放进 `init` 的正常启动路径。
- 所有 smoke 的结果同时发送到原生 `_s_log` 路径与 stdout。

### 9.1 功能验收

| ID | 场景 | 通过条件 |
|---|---|---|
| AC-F1 | `nohz=off` | 行为与基线一致:每 CPU 约 200 次/s 调度 tick,所有回归测试通过 |
| AC-F2 | `nohz=idle`,TSC 时钟,4 核空闲 30s | 每 CPU 定时器中断 ≤ 1/s(目标 0);`tick_stops` 与 `tick_restarts` 成对增长,无泄漏 |
| AC-F3 | `nohz=idle` 下 ACPI PM 时钟(`hpet=0 acpipm=1`,禁用 TSC)空闲 30s | 每 CPU 约 1/s(1Hz 保底);单调时间在 10 分钟空闲后与参考时钟误差 < 1ms |
| AC-F4 | `nohz=idle` 下 PIT 时钟 | 日志显示降级为 `off`,行为同 AC-F1 |
| AC-F5 | `nohz=full`,单个 CPU-bound 线程独占 1 个 CPU 30s | 该 CPU 定时器中断 ≤ 1.2/s;线程 user 时间占比 ≥ 99%,误差 < 1% |
| AC-F6 | `nohz=full`,上述 CPU 上新增第二个 CPU-bound 线程 | 在 10ms 内恢复 5ms tick;两线程 CPU 时间比与 nice 权重一致,误差 < 5% |
| AC-F7 | 休眠精度:`nanosleep`/timerfd/futex 超时/IPC deadline,各 10000 次,时长 100µs、1ms、10ms、100ms、1s | 绝不早于设定值;p99 延迟与 `off` 相比增加 ≤ 20µs(TSC-deadline)或 ≤ 50µs(one-shot);`early_fires` / 总触发 < 0.1% |
| AC-F8 | `CLOCK_REALTIME` | 1 秒内连续读取 100 万次,严格不递减;相邻读数分辨率 < 1ms;`CLOCK_MONOTONIC` 与 `CLOCK_REALTIME` 的差值在运行期间的漂移 < 1µs/s |
| AC-F9 | 并发压力:4 核,线程频繁 sleep/wake/migrate 10 分钟(3 种随机种子) | 无 panic、无断言、无线程饥饿(任何就绪线程等待 ≤ 100ms) |
| AC-F10 | load average | 空闲 5 分钟后 1/5/15 分钟值下降方向正确;从空闲突然加载 4 个 CPU-bound 线程,1 分钟值在 60 秒内收敛到 3.5~4.0 |
| AC-F11 | CPU 时间统计 | 在 `off`/`idle`/`full` 下,对同一负载(用户态循环、syscall 循环、混合),各 CPU user+kernel+idle+irq 总和与墙钟误差 < 1%;`full` 与 `off` 下各分类占比的差 < 2 个百分点 |
| AC-F12 | profile 采样 | 请求 99Hz,运行 30s:`nohz=off/idle/full` 下实际采样数与请求值偏差 < 5%;样本中 kernel/user 标识正确;采样中断期间不阻止 tick 停止(`tick_stops` 照常增长) |
| AC-F13 | profile 无会话 | 采样槽位为空,`sampler_hits`=0,定时器中断频率与无采样时一致 |
| AC-F14 | 终端 | 无输出时空闲 30s,终端刷新定时器触发 0 次;有输出时 60Hz 以内合并,画面刷新延迟 ≤ 17ms |
| AC-F15 | 孤儿 channel 回收 | 正常路径:`channel-gc` 线程创建成功后,不排定任何定时器,idle 循环不依赖周期唤醒;故障注入(模拟线程创建分配失败):按 100ms→1s 退避重试,成功后停止排定 |
| AC-F16 | TSC-deadline 选择与回退 | `lapic_timer=auto` 在支持的 CPU/VM 上选 TSC-deadline;人为关闭 CPUID 位后回退到 one-shot,日志有明确原因;`lapic_timer=tscdeadline` 在不支持时 panic 并给出原因 |
| AC-F17 | 启动与 AP 启动 | BIOS 与 UEFI、1/2/4/8 核均能启动到 shell;所有 CPU 日志显示同一种事件源 |
| AC-F18 | 回绕型时钟保护 | ACPI PM 时钟下保留 1Hz;人为将保底 tick 设为 5s 时,日志检测到回绕丢失(开发期自检,非发布行为) |
| AC-F19 | 并发取消与回调 | 对定时器 `cancel` 的并发测试(回调进行中取消、回调内取消、跨 CPU 取消)结果与基线一致 |
| AC-F20 | 暂停/恢复(KVM pvclock) | 虚拟机被暂停 10s 再恢复后,单调时间不倒退;定时器按新时间重判,不连续触发风暴(单次触发回调数 ≤ 32 的预算内分批处理) |

### 9.2 性能验收

| ID | 对应预算 | 方法 | 通过条件 |
|---|---|---|---|
| AC-P1 | P1、P2、P3 | 计数器 `apic_reg_*`、`tsc_deadline_writes` 除以 `arm_count` | 满足 §7.2 的次数上限 |
| AC-P2 | P4、P5 | 每 CPU 触发 1 万次单回调定时器,取 `irq_time_ns`/次数与时钟读取计数 | 相对基线耗时下降达标;时钟读取 ≤ 2 次/中断 |
| AC-P3 | P6 | 内核内 micro-benchmark,1000 万次 `now_ns()` | 平均 ≤ 20 周期或下降 ≥ 50% |
| AC-P4 | P7、P8 | 同 AC-F2、AC-F5 | 达标 |
| AC-P5 | P9 | 比较 AP 启动日志中 LAPIC 定时器初始化耗时 | 每 CPU 减少 ≥ 15ms |
| AC-P6 | P10、P11 | 用户态程序 1 亿次 null syscall,取 `rdtsc` 差/次数,5 次中位数 | 满足 §7.2 |
| AC-P7 | P12 | 两线程 pipe/channel ping-pong 100 万次 | 满足 §7.2 |
| AC-P8 | P13 | CPU-bound 负载总耗时,`nohz=off` 对比基线 | ≥ 基线 -1% |
| AC-P9 | P14(可选) | 宿主机 `perf kvm stat` 或 `kvm_stat`,空闲 60s 总 VM-exit 数 | 比 `off` 降低 ≥ 95%(宿主机工具不可用则标注为未验证) |

### 9.3 回归与质量验收

| ID | 要求 |
|---|---|
| AC-Q1 | 所有构建配置(Debug、Release、KASAN)编译通过,无新增警告 |
| AC-Q2 | `clang-format` 通过 |
| AC-Q3 | 现有 userland smoke(含 Rust smoke、C++ smoke)在 `nohz=off`、`idle`、`full` 下全部通过 |
| AC-Q4 | KASAN 构建下新增的边界记账与中断路径无 KASAN 报告 |
| AC-Q5 | 持锁顺序与中断上下文约束在设计文档里写明,并经代码评审确认(不新增嵌套锁环) |
| AC-Q6 | 文档:`doc/ARCHITECTURE.md` 增加 tickless 章节(参数、状态机、降级规则、时钟要求) |

## 10. 测试矩阵

| 维度 | 取值 |
|---|---|
| `nohz` | off、idle、full |
| `lapic_timer` | oneshot、tscdeadline |
| 时钟 | TSC、KVM pvclock、ACPI PM、PIT |
| SMP | 1、2、4、8 |
| 固件 | BIOS、UEFI |
| 加速 | KVM、TCG(TCG 仅做功能验证,不做性能判定) |

**验收环境说明**:[util/run.py](file:///home/fox/code/naos/util/run.py#L279) 当前 KVM 用 `-cpu host`,TCG 用 `Haswell-v4`;二者都不暴露不变 TSC 位。性能与 `full` 验收需要把 KVM 的 CPU 参数改为 `host,migratable=off,+invtsc`(需要对 `run.py` 做一处小改动,该改动属于验收环境准备,不属于内核实现)。TCG 下没有 pvclock,也不满足 R1.7,会回退 one-shot,仅用于功能验证。`kernel-irqchip=split` 下 LAPIC 仍在内核中,TSC-deadline 可用。

组合不全部执行;必选组合:
1. `idle` × TSC-deadline × TSC × 4 核(主路径)。
2. `full` × TSC-deadline × pvclock × 4 核(KVM 主路径)。
3. `idle` × one-shot × TSC × 4 核。
4. `idle` × one-shot × ACPI PM × 2 核(回绕保护)。
5. `off` × one-shot × TSC × 4 核(基线与回归)。
6. PIT 降级路径 × 1 核。

## 11. 风险

| 风险 | 影响 | 缓解 |
|---|---|---|
| tick 停止/恢复与唤醒、迁移竞态 | 线程饥饿或漏抢占 | 恢复动作放在入队与 `request_reschedule` 链路,断言覆盖,AC-F9 压力测试 |
| `full` 的边界记账放在 syscall 与中断热路径 | 性能回退、记账偏差 | 启动期补丁,原始 TSC,AC-P6 的预算红线 |
| TSC 跨 CPU 不同步 | 迁移后记账错误 | 要求 `constant_tsc` 且 `full` 才启用,不满足降级为 `idle` |
| TSC 频率估计偏差 | TSC-deadline 早触发或偏晚 | 保守取整,`on_tick` 时间重判,`early_fires` 计数,AC-F7 |
| 虚拟机不暴露 TSC-deadline 或 KVM 的实现差异 | 无法选用 | `auto` 回退 one-shot,AC-F16 |
| 把定时器处理放到专用快速路径 | 破坏现有软中断语义 | 保持中断关闭、同一栈、同一抢占约束,R2.1、R2.8 |
| 回绕型时钟丢时间 | 单调时间错误 | PIT 降级;ACPI PM 保留 1Hz;AC-F3 |
| profile 采样需要 `regs_t` | 现有 timer 回调没有该上下文 | R4.2:硬中断上下文直调 |
| 时间片从 tick 计数改为时间计量 | 调度行为变化 | 阶段 0 单独交付,AC-F11、AC-F6 对比基线 |
| 惰性负载平均的假设(空闲时全局负载为 0) | 短时误差 | AC-F10 验证 |

## 12. 里程碑与顺序

| 阶段 | 内容 | 相对工作量 | 依赖 |
|---|---|---|---|
| 0 | 前置修正(R0.x) | 中 | 无 |
| 1 | One-shot 瘦身与 TSC-deadline(R1.x) | 中 | 无,可与 0 并行 |
| 2 | `on_tick` 快速路径(R2.x) | 中 | 1 |
| 3 | Idle tickless 与周期使用者清理(R3.x) | 中 | 0、2 |
| 4 | 独立 profile 采样源(R4.x) | 中 | 2、3 |
| 5 | Full nohz(R5.x) | 大 | 0、3、4 |

建议顺序:基线采集 → 0 与 1 → 2 → 3 → 4 → 5。每个阶段结束都跑一遍 §9 中对应的验收项,并提交度量数据。

## 13. 开放问题(剩余)

已全部决议,见 §0 的 D8~D11。后续待办(不在本期):AMD-Vi 事件日志中断驱动;`nohz_full` CPU 掩码(仅当出现需要保留 housekeeping CPU 的实测问题时再引入)。

## 14. 后续演进:C-state(C1/C2/C3…)支持

状态:**不在本期实现**,但本期的接口设计不得堵死这条路。

### 14.1 背景

目前空闲 CPU 只用 `HLT`(见 [idle_task.cc](file:///home/fox/code/naos/naos/src/kernel/task/builtin/idle_task.cc) 的 `cpu_halt()`),相当于 C1。更深的 C-state 能省更多电,但唤醒更慢,且会带来与 tickless 直接相关的硬件约束。

| 状态 | 大致含义 | 唤醒延迟(量级) | 备注 |
|---|---|---|---|
| C0 | 正在执行 | - | |
| C1 / C1E | 停止指令执行,时钟门控 | 约 1µs | `HLT` 进入 |
| C2 | 停更多时钟 | 数十 µs | |
| C3 | 刷新 L1/L2 缓存,更深的门控 | 约 100µs | LAPIC 定时器、TSC 在旧 CPU 上可能停 |
| C6/C7/C10 | 断电,上下文被保存到 SRAM | 数百 µs 到 ms | 现代 CPU 的主力深睡状态 |

每个状态有两个关键数字:**唤醒延迟**(exit latency),以及**目标驻留时间**(target residency,睡得不够久反而比不睡更费电)。

进入方式:`HLT` 由硬件/虚拟机监控器决定深度;`MWAIT` 带 hint 可以指定目标状态(状态表来自 ACPI `_CST` 或 CPUID.5 的 MWAIT 子状态);部分 AMD/老平台用读 I/O 端口(`P_LVL2/3`)进入。

### 14.2 与 tickless 的关系

- **tickless 是前提**:周期 5ms tick 会把每次空闲上限卡在 5ms,深睡状态因驻留时间不够根本用不上。停掉 tick 之后,空闲时长由"下一个定时器 deadline"决定,才能选深状态。
- **需要新的内核能力**:"本 CPU 下一个定时器还要多久"(用于选深度)。
- **硬件约束**(在深状态下可能失效):
  - LAPIC 定时器可能停止。是否安全由 `CPUID.6:EAX[2]`(ARAT,Always Running APIC Timer)指示。没有 ARAT 的 CPU 进入 C3+ 会丢定时器中断,需要用 HPET 做广播,或限制深度。
  - TSC 在旧 CPU 的深状态下可能停止。需要不变 TSC 保证(本期的 `constant_tsc` 与 `nostop_tsc` 在 [cpu_info.cc](file:///home/fox/code/naos/naos/src/kernel/arch/cpu_info.cc#L453) 里读的是同一位,将来要分开)。
  - TSC-deadline 在 C-state 下的行为也依赖 ARAT。
- **丢唤醒的竞态**:`sti; hlt` 本身靠 "STI 延迟一条指令生效" 避免丢唤醒。`MWAIT` 需要用 monitor/mwait 配合"中断也可打断"的位(ECX bit0),并在监视的标志位上做 `need_resched` 检查。
- **虚拟机**:KVM 里通常不暴露 MWAIT,且 guest 里的 C-state 对宿主机功耗基本没有意义;`HLT` 本身就会让 vCPU 让出。C-state 的收益主要在**物理机**。

### 14.3 本期需要预留的接口(不实现深状态,只做抽象)

| ID | 需求 |
|---|---|
| R6.1 | 引入 `cpu_idle` 抽象:`idle_enter(expected_idle_ns)`、`idle_exit()`,本期只有 `HLT` 实现。idle 循环通过它进入空闲,而不是直接调用 `cpu_halt()` |
| R6.2 | `timer` 提供每 CPU 的 `next_deadline_ns()` 查询(仅读,无锁或短临界区),返回最早到期时刻;为空返回 "无限" |
| R6.3 | [cpu_info](file:///home/fox/code/naos/naos/includes/kernel/arch/cpu_info.hpp) 增加特性位:`arat`(CPUID.6:EAX[2])、`monitor_mwait`(CPUID.1:ECX[3])、`tsc_deadline`(CPUID.1:ECX[24]);并把 `constant_tsc` 与 `nostop_tsc` 拆成两个独立位 |
| R6.4 | 启动日志打印这些位的取值,便于后续判断某机型是否可以启用深状态 |
| R6.5 | tickless 路径的设计文档里明确写出:"HLT 是当前唯一的空闲进入方式,将来的深状态必须满足 ARAT 或提供定时器广播",避免后来者误以为 tick 停止在任何空闲状态下都安全 |

### 14.4 将来独立立项时的验收方向(仅供参考)

- 物理机上 `powertop` 类统计显示 C6 驻留率提升,包功耗下降。
- 唤醒延迟:定时器精度劣化不超过所选状态的 exit latency。
- 没有 ARAT 的机型自动限制到 C1/C2。
- 提供 QoS 接口(例如延迟上限),让低延迟任务可以禁止深睡。
