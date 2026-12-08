# ADR：NaOS 内核基础组件性能设计

- 状态：Accepted（架构方向已采用；实施与性能验收仍在进行）
- 日期：2026-12-08
- 范围：NaOS x86-64 内核 capability 表、基础容器、readiness、RawChannel、定时器、调度、VM、分配器和日志
- 相关文档：[总体架构](ARCHITECTURE.md)、[Capability 与 Invocation ADR](OBJECT_CALL_ADR.md)、[KASAN ADR](ADR_KASAN.md)、[内核内存原语 ADR](KERNEL_MEMORY_PRIMITIVES_ADR.md)

## 决策摘要

高频内核路径优先减少每次操作的分配、全局扫描、关中断工作和跨 CPU 等待，同时保留现有 ABI、对象所有权、错误返回及并发语义。先完成容量、失败回滚和生命周期正确性，再引入有界缓冲、稳定节点、按需索引和后台回收。性能结论只依据可复现的基线与候选测量；结构变化或单次启动数据本身不构成性能收益证明。

## 背景

Capability、readiness、IPC、调度、VM 与分配器互相处于高频路径。临时映射、重复查找、热路径分配和长时间持有共享锁会把单次开销放大为启动延迟及尾延迟。优化必须同时保留 MOVE 回滚、close 与并发 lookup、wait/wake、KASAN、异常上下文和资源耗尽等既有契约。

## 决策

首期让 capability 表达到已发布的 4096 项容量，并保证分配失败时的事务完整性。随后移除稳态 I/O 每轮的页映射、普通消息收发的全局回收和调度切换的节点分配。优先减少关中断区间内的扫描和跨 CPU 等待。性能优先级由实际调用频率和尾延迟数据确认。

| 批次 | 交付 | 完成标准 |
| --- | --- | --- |
| 0 · 基线 | 记录当前版本的调用次数、分配、锁等待、队列扫描、IPI 和尾延迟。 | 可按提交、配置和负载复现。采样开销有独立记录。 |
| 1 · 容量和事务 | capability 表分段扩容，修正所有插入点的失败处理。 | 填满 4096 个有效条目后按 ABI 返回资源耗尽，失败或回滚后状态、计数和引用一致。 |
| 2 · 高频 I/O | epoll/Mio 缓冲复用、RawChannel 回收移出收发、句柄查找减重。 | 小批量 readiness 稳态没有临时映射，纯字节 Channel 收发不触发全局回收，句柄查找无冗余哈希与复制。 |
| 3 · 关中断路径 | 定时器取消直接定位，CFS 复用队列节点，修正被测出的跳表和索引开销。 | 取消无全局扫描，已存在 CFS 线程在运行、阻塞与唤醒之间转换不分配节点。 |
| 4 · 扩展性与专项 | 普通内核堆收敛、用户地址空间 TLB 定向失效、slab 与锁、进程枚举、ServiceDirectory、futex 分桶和日志。 | 每项以对应负载独立验收。普通堆完成入口、调用上下文与释放归属的统一，迁移项以实测收益决定合入。 |

每项优化独立提交，携带基线和验收证据。回退性能改动时保留已修复的容量、所有权和错误处理。

### Capability 表与 hashmap

#### 2.1 先修容量与事务

句柄表用 `KernelCommonAllocatorV` 同时分配链节点和整块桶数组。x86-64 每桶 8 B，负载达到 75% 时扩容。宿主机用当前 `freelibcxx::hash_map` 验证了 767 项占用 1024 桶，第 768 项申请 16 KiB 桶数组。生产内核的 `kmalloc` 单次上限为 8 KiB，超限进入 panic。现有 ABI 上限为 4096 项。现有插入接口会用迭代器报告失败，调用点没有统一检查。 [hashmap 扩容](../naos/freelibcxx/include/freelibcxx/hash_map.hpp) · [句柄表实现](../naos/src/kernel/resource.cc) · [分配器](../naos/src/kernel/mm/memory.cc) · [ABI](../naos/include/naos/abi.h)

首期保留链节点和 detach/attach，给句柄表引入分段桶存储。每段按页大小上限分配，桶数逻辑上继续按 2 的幂增长。按需构建分段，扩到 8192 个逻辑桶即可容纳 4096 个条目。新桶和新节点在关中断写锁之外准备，锁内重新验证表容量、来源条目和额度，然后迁移链接并发布。竞争使准备失效时复用或释放备用存储。锁内完成重新链接前，旧桶和节点仍由原表持有，保证准备失败可直接返回。扩容的锁持有时间单独计量。

核对 `install`、批量 reserve/activate、duplicate、restrict、fork clone 和清理路径。只在成功提交后计入条目并执行相应回调，批量操作失败撤回本次所有预留，保持源条目和权限。检查输出句柄数组、引用收集数组和转移临时数组的最大容量，以及大批量参数下所选分配器的大小约束。句柄值继续在进程生命周期内单调分配。

锁保护条目状态和对象引用的取得，lookup 成功返回自己的有效引用，后续 close 不影响已接纳的操作。MOVE 在途条目继续占额度，回复或队列事务失败时可恢复原 handle、generation、rights、scope 和 backing object。回滚复用原节点和原有可用桶容量，回调继续在表锁之外执行，提交/回滚只消费一次转移凭据。 [架构中的句柄契约](ARCHITECTURE.md#native-objectcapability-boundary) · [Capability 并发语义](OBJECT_CALL_ADR.md#96-close-与并发-lookup) · [转移回滚](../naos/src/kernel/resource.cc)

#### 2.2 再降低稳态查找成本

- 保持通用容量运算有溢出检查。确认桶数恒为 2 的幂后，定位桶使用掩码。对 kernel-issued 整数 handle 使用直接整数混合，比较顺序、稀疏、长期 churn 和无效键的分布，再决定策略。PID、session 和 group 的现有专用哈希单独测量。
- `lookup_native` 使用在锁内有效的条目指针检查状态，再直接复制最终快照并保留对象引用。close 和转移路径在证明事务等价后合并重复的查找与摘链。
- 提供明确的更新与容量预留路径。更新已存在键时避免无意义的扩容和节点重分配。保留现有调用方依赖的替换、迭代与分配失败语义，检查字符串键构造和重哈希是否重复复制或计算。
- 分段槽表和开放寻址作为后续候选。由命中与未命中的探测长度、内存占用、锁时间和转移回滚复杂度决定。采用任何方案前，先证明外部 handle 的单调性、内部节点或槽位的稳定性，以及满表时原 handle 可无分配恢复。

### Readiness 与 IPC

#### 3.1 epoll 与 Mio

Tokio 的默认事件容量为 1024。每个事件 16 B，当前 kernel `epoll_wait` 每次按该容量建立至少 16 KiB 的临时向量。它进入 `vmalloc`，释放时广播 TLB IPI。NaOS Mio 在每次 `select` 也分配一份结果向量。 [内核入口](../naos/src/kernel/syscall/channel.cc) · [VM 分配器](../naos/src/kernel/mm/memory.cc) · [Mio NaOS 后端](../naos/third_party/mio/src/sys/naos/mod.rs) · [Tokio runtime 配置](../naos/third_party/tokio/tokio/src/runtime/builder.rs)

- Mio 把 ABI 结果缓冲移入可复用的事件存储，按容量变更扩充，保留单 selector 与 Tokio generic readiness 集成。
- 内核为进入收集阶段的等待者提供独占、可复用的有界暂存。常见小批量用内联或已缓存块，较大的结果按实际就绪量占用有界分段。阻塞期间释放暂存租约。多个线程等待同一 epoll 时各自拥有结果，错误、超时和进程退出均归还暂存。先保证当前批次的结果存储可用，再消耗 ready token。用户结果仍经 fault-safe usercopy，复制时不持 epoll 或目标锁。
- 保留现有容量参数和 level/edge 语义。同次收集上报的数量受请求容量约束，未交付事件按原有队列语义保留。验证等待谓词与收集之间的竞态、旧 generation 通知、并发修改/删除、零超时、用户复制故障和 close。结果与复制故障的可观察语义进入回归测试。
- `epoll_ctl` 另加 handle 到槽位的索引和空闲槽链。监听 token、slot generation、退役阶段和 ready queue 继续校验，常态查找和空槽分配避免全表扫描。内核 readiness 继续经 epoll 暴露。

#### 3.2 RawChannel 孤儿回收

早期实现曾让普通收发同步进入全局回收。当前生命周期回调和成功的资源消息入队只设置 pending 并唤醒后台 collector，纯字节收发不触发全局回收；collector 在注册表快照上使用 state 内 epoch 标记做 O(1) 成员和可达性判定，并按 source channel 分批扫描、在批次间释放图锁。最终丢弃前会统一 gate 所有不可达候选，避免并发 root/operation 在清理过程中进入；lookup-time admission 与 close 共享资源表读写锁的线性化点。队列统计与可达性 visitor 通过 libipc bounded C ABI 每批最多扫描 16 条消息，批间释放图锁并让出 CPU；整个收集周期仍扫描完整注册表快照，发生相关图变更时会放弃本轮快照并重试。 [收发与回收实现](../naos/src/kernel/ipc/channel.cc) · [libipc C ABI](../naos/libipc/include/naos/ipc_core.h)

以可能产生垃圾的状态变化登记候选并合并唤醒。包括移除根、删除或转移在途端点边，以及最后一个活动操作退出使候选可回收。登记在可能关中断的路径有固定工作上限。回收 worker 使用预算和可继续的 worklist，保存遍历进度，验证候选仍未重新可达后才丢弃消息和销毁对象。候选生命周期与 epoch 覆盖根的重新发布、正在执行的操作和并发访问，持续无关流量也应允许稳定的孤儿组件完成回收。额度压力触发同一有界回收机制，保留现有背压行为和对象生命周期限制。当前实现已加 lifecycle gate、lookup-time operation pin 和每批 16 条消息的 discard 锁预算；仍需将队列 visitor 与完整候选集合纳入明确收集周期预算并测量锁持有上限。

只收发字节且未改变可回收资格的热路径，验收要求为零全局回收和零回收临时分配。覆盖嵌套端点、全无根环、仍然有根的环、并发 close/receive、取消 claim 和资源限制时的进度。队列和 claim/commit 继续由 libipc C ABI 管理，内核适配层负责 capability 根和对象生命周期。

### 定时器、调度和基础容器

| 组件 | 改造方案与兼容性 |
| --- | --- |
| 定时器 | 当前每 CPU 队列共用全局锁，cancel 在关中断期间逐队列扫描。以 watcher locator 直接定位所属 CPU 与节点，按 CPU 同步队列，候选实现为可按节点索引取消的堆。对正在执行的回调保留同步取消契约，等待完成移出队列锁并确保目标回调能运行。最早事件变化只通知所属 CPU，保持 deadline generation、绝对单调时钟和有界回调预算。调度 tick 后续可复用已分配的周期节点。 [定时器](../naos/src/kernel/timer.cc) · [时钟 ADR](KVM_PVCLOCK_EVENT_TIME_ADR.md) |
| CFS 与 blocked 队列 | 运行及阻塞队列用保存在 `thread_t` 内的节点。运行队列使用可按节点删除、能直接找最小项的有序结构，排序仍用 `vruntime/tid`。阻塞链表按线程直接摘链。调度循环在选中同一线程时避免无意义的节点周转，能复用的同一计时点共享采样。保留实时类优先级、就绪/阻塞转换、跨 CPU 唤醒、退出语义和现有迁移策略。 [CFS](../naos/src/kernel/schedulers/completely_fair.cc) · [状态转换](../naos/includes/kernel/schedulers/thread_transition.hpp) |
| 跳表、VMA | 已知迭代器删除非首节点时仍从头扫描。计量位置与遍历步数。定时器、调度优先采用匹配各自操作的结构。VMA 评估可稳定按节点删除的有序索引，映射重叠校验使用前驱/后继的前提是表已保证区间不相交。验收覆盖查页、插入、部分解映射、COW 和 W^X 别名准入。 [跳表](../naos/freelibcxx/include/freelibcxx/skip_list.hpp) · [VM](../naos/src/kernel/mm/vm.cc) |
| 进程枚举 | 快照为每个输出 PID 在同一把关中断锁下扫描全表。保留点查索引，增加有序 PID 索引或一次扫描选择一批。锁内固定本批对象引用与顺序，锁外创建输出能力。用创建/退出交错验证分页游标、排序、引用生命周期和对象可见性。 [进程快照](../naos/src/kernel/task.cc) |
| ServiceDirectory、futex | ServiceDirectory 为 URI 到现有槽位建索引，保持权限检查、URI 全字节等值和 publication identity。futex 分桶对当前进程地址空间身份与地址一起混合，保持现有键匹配语义。用多进程相同布局、不同页相同偏移的正常负载验证锁竞争与唤醒步数，并测试超时、中断、退出和无丢失唤醒。 [ServiceDirectory](../naos/src/kernel/service_directory.cc) · [futex](../naos/src/kernel/syscall/task.cc) · [等待队列](../naos/src/kernel/wait.cc) |
| 短命容器和位图 | 先处理高频、有明确容量的临时向量，复用缓冲或引入少量内联容量，按最坏容量核算内核栈。链表热路径优先复用宿主对象中的节点。位图已有机器字扫描和 `ctz`，在高占用实测显示重复扫描时增加起点提示或空闲字索引，验证释放后的可见性和选位约定。 [vector](../naos/freelibcxx/include/freelibcxx/vector.hpp) · [位图](../naos/freelibcxx/include/freelibcxx/bit_set.hpp) |

### VM、分配器、锁和日志

#### 5.1 普通内核堆收敛

当前 `KernelCommonAllocatorV` 使用 slab，单次分配上限为 8 KiB。`MemoryAllocatorV` 对超过 4 KiB 的请求使用 `vmalloc`，释放时即使是 slab 小对象也先查询 VMA。`KernelVirtualAllocatorV` 显式负责虚拟映射。这三个入口的尺寸、失败和对齐约定有差异，容器选错入口会触发 panic 或把临时缓冲变成页表操作。 [现有入口](../naos/includes/kernel/mm/new.hpp#L52) · [分配与释放](../naos/src/kernel/mm/memory.cc#L266)

| 分配用途 | 目标接口与职责 |
| --- | --- |
| 普通对象与容器缓冲 | 以现有普通内核堆入口收敛调用点，并保留与 `freelibcxx::Allocator` 的适配。小对象沿用 slab。中等块评估用直接映射的 buddy 页块承载，阈值按分配延迟、内部浪费和高阶页碎片确定。 |
| 独立虚拟映射 | 保留显式 `vmalloc/vfree` 及其 allocator 适配。需要虚拟连续区间、独立映射生命周期或相应映射语义的调用方主动选择该接口。 |
| 页帧、启动分配、DMA 与专用对象缓存 | 页帧继续通过 buddy/zone 管理。启动分配、DMA/IOMMU 资源和 `thread_t`、`process_t` 等类型缓存保留各自的对齐、地址约束、生命周期和释放接口。 |

迁移按以下顺序交付。

1. **冻结普通堆契约。** 明确零长度、合法对齐、可支持的尺寸、内存不足和调用上下文。可失败入口遇到溢出或耗尽返回失败，调用方按自己的事务回滚。审查当前 `memory::New/NewArray` 及容器构造路径，数组尺寸先检查乘法溢出，只有已取得存储才执行 placement new。依赖分配必成的调用点单独处理。IRQ 或持原始锁的调用只进入明确支持该上下文的路径，分配与释放采用同一上下文约束，保持现有 NMI 边界。 [构造辅助函数](../naos/includes/kernel/mm/new.hpp#L10) · [buddy 对齐与失败接口](../naos/src/kernel/mm/zone.cc#L153)
2. **让释放按分配来源分流。** slab 小对象直接用已有页元数据识别所属组。若采用 buddy 页块作为普通堆后端，为其记录独立的归属和释放所需信息，避免与页表、DMA 等原始页帧混用。小对象和页块路径均避免通用 VMA 查询。保留 KASAN 对精确业务范围的开放和释放后 poison，以及 slab quarantine 的既有约束。 [slab 页归属](../naos/src/kernel/mm/slab.cc#L312) · [KASAN 分配器契约](ADR_KASAN.md)
3. **逐批迁移 `MemoryAllocatorV` 调用点。** 先区分普通缓冲、依赖独立映射的缓冲和特殊资源，再按子系统迁移。每批核对释放配对、对齐、最大容量及失败传播，测量页表操作、占用和尾延迟。完成迁移后移除按字节数隐式切换到 `vmalloc` 的通用入口。句柄表分段扩容与 epoll 缓冲复用各自先行验收，无需等待普通堆收敛。

#### 5.2 VM、slab、锁和日志

- **TLB。** 等 epoll 等临时映射减少后重测 shootdown。对同一地址空间的相邻失效合并提交。用户映射维护可运行 CPU 集合和失效代次，切换地址空间时完成对应同步，避免与正在迁入的 CPU 竞争。物理页回收与权限撤销仍等所有相关 CPU 确认。全局内核映射沿用全局同步路径。测试 SMP 下同时访问、切换、解除映射、重新分配、权限收紧以及对象生命周期。 [页表](../naos/src/kernel/arch/paging.cc) · [TLB IPI](../naos/src/kernel/smp.cc)
- **slab 和锁。** 先量化各尺寸类锁的持有时间与等待时间，再给有收益的高频尺寸类引入有界的每 CPU 批量缓存、远端释放归还和压力下 drain。验证 KASAN poison、quarantine、失配释放和计数。自旋锁先直接尝试获取，竞争时用只读等待降低争用，发布与获取使用明确的内存序。单独评估读写锁的写者尾延迟、公平性及关中断持锁时长。 [slab](../naos/src/kernel/mm/slab.cc) · [锁](../naos/includes/kernel/lock.hpp)
- **日志。** 消费者按环头、有效范围和序号定位记录，维护溢出 gap 语义；合并正常提交的 sink 唤醒，保留睡眠到唤醒的正确发布顺序。测量高并发日志下锁等待、唤醒和丢弃数，单测启动记录接管、绕回、慢 sink 以及 panic/NMI 读出。 [日志实现](../naos/src/kernel/log.cc) · [日志 ADR](ADR_KERNEL_LOG.md)

## 后果

### 正面影响

- 满表和分配失败仍有确定的 ABI 错误及原子回滚路径，后续性能改造不会以破坏所有权语义为代价。
- readiness 暂存复用、纯字节 RawChannel 收发与后台回收分离、定时器直接定位和调度节点内嵌等设计，减少稳态临时映射、扫描和动态分配。
- 资源、队列和批处理采用明确上限，便于控制关中断区间及锁持有时间。

### 成本与限制

- 分段扩容、索引、epoch 快照、工作队列和并发回滚增加状态机与生命周期复杂度，需要宿主和 guest 两侧分别验证。
- 每线程 readiness 暂存和后台 worker 占用有界内存与调度资源，具体上限仍需结合负载测量。
- 多项改造尚缺冻结的交错 A/B、完整负载矩阵或 guest 故障注入结果；当前记录不支持宣称总体端到端性能提升。

## 实施记录

- **Capability hashmap：结构改造完成，容量与错误路径验收部分完成。** 桶存储已分段扩容，扩容分配失败会保留旧表；`install_native`、`reserve_native`、`duplicate_native`、`restrict_native` 和 fork clone 都在资源表锁外准备节点与 bucket reservation，在锁内重校验并无分配提交。整数 key 使用直接 avalanche mix，2 的幂桶容量用掩码定位。批量 reserve/take 检查输出与预备数组容量，MOVE detach 失败可回滚；clear 的 release callback 不因临时数组分配失败而丢失。修正了批量容量估算在 75% 阈值处少预留一档的问题，并将带副作用的 `push_back` 检查拆为顺序 size 检查。Debug opt-in QEMU guest smoke 已填满 4096 项、确认第 4097 项返回耗尽；满表时 channel receive 返回资源耗尽，释放一个无关 handle 后重试成功且消息只交付一次。宿主 fail-after-N allocator 测试现覆盖 `install_native` 节点与两阶段 bucket 扩容、`reserve_native` 输出/预备数组/每个节点/两阶段 bucket 扩容、`duplicate_native` 与 `restrict_native` 节点和 bucket 扩容、fork clone 两个预备数组/节点/bucket 扩容失败；失败后表无半提交、source 仍有效、句柄可重试，并验证 restrict rollback/commit 与 root hook 平衡。相关 Release CTest 5/5 通过。MOVE batch 测试覆盖 `take_native_batch` 预备失败后源状态不变、接收端预留失败后的 restore，以及 commit 恰好释放一次，Release CTest 3/3 通过。新增满 4096 项 receiver table 的 host CTest，验证 MOVE detach 后接收端预留耗尽会恢复原 source，释放一项后重试 reserve/activate/commit 成功，定向 CTest 1/1 通过；这验证资源表事务，不代表 channel syscall guest 覆盖。另有固定种子的 512 次随机插入/关闭与查找、排空和重填测试，校验扩容、元数据及 acquire/release 平衡；capability churn/MOVE Release CTest 4/4 通过。满表跨进程 MOVE channel receive 回滚、Release 反汇编检查尚未完成。
- **RawChannel：部分完成。** 生命周期变化和成功的资源消息入队都会设置 pending 并唤醒后台 collector；纯字节收发不请求全局回收。注册表使用 intrusive 双链表，插入/unlink 为 O(1)。遍历使用 state 内 16 B epoch scratch 做快照成员、可达标记和队列端点引用计数，移除了地址堆排序、每边二分查找及两块按 state 数量分配的数组。入边统计和可达性遍历通过 libipc bounded C ABI visitor 按每批最多 16 条消息执行；每侧队列的游标使用单调序号与固定上界，续扫直接定位队列偏移，纯字节消息入队/出队不使扫描重启，资源消息变化要求丢弃本轮快照并重试。当前每条消息最多携带 256 个资源，因此每批最多触及 4096 个资源槽回调。每批释放图锁并让出 CPU；扫描按 source channel 获取图锁，32 个 state 后也会主动让出 CPU。扫描期间发生生命周期变化或资源边修改会放弃这轮标记并重扫。worker 创建失败后由 BSP idle 重试，退避从 100 ms 指数增长到 1 s 上限；重试检查利用 scheduler 已有的 5 ms timer wake，不在 timer 回调中分配或创建进程。最终回收前以 state lifecycle gate 同步 root acquisition 和 operation admission；资源表 lookup 在读锁内取得短期 operation pin，确保并发 close 之后已接纳的调用仍受保护。被扫描跳过的活跃操作在最后一个操作退出时请求重扫。孤儿队列丢弃按每批最多 16 条消息释放图锁并让出 CPU；所有候选在首次破坏队列前统一 gate。Release QEMU 到 shell；gate、visitor 分批遍历与分批丢弃已通过 Release 编译和 headless 启动 smoke，孤儿环回收、worker 创建失败注入和并发 close/receive 仍未 guest 验证。队列中的 endpoint 以图边计数，表根、kernel owner、未分类 endpoint 和队列外 transit 仍是根；资源消息的入队/取出与 collector 图扫描通过单独门闩保持一致，纯字节流量不拿该门闩。丢弃孤儿消息时精确扣减图边计数，避免第二次全注册表队列扫描。每 channel 的队列锁持有现已按消息数有界；完整收集周期预算、队列 churn 下的重启次数及锁持有时间尚未 guest 验收。
- **Timer、CFS、ServiceDirectory：结构改造部分完成。** Timer 使用每 CPU 队列锁与 watcher lifetime 上的双 AVL 索引，取消按 ID 在所属队列 O(log n) 定位，tick 读取缓存最早 deadline 为 O(1)；回调取消竞态和性能仍未 guest 验收。CFS 使用嵌入 `thread_t` 的 scheduler metadata、intrusive AVL ready tree 和 O(1) blocked list；就绪/阻塞/唤醒及迁移不再分配每线程节点，子树 affinity 位图可剪枝 migration 候选搜索。同线程继续运行时新增 fast path：当当前线程仍可运行且没有更早的 ready key 时跳过 AVL 入树/出树；idle、阻塞/退出/迁移和更优候选仍走原切换路径。scheduler/CFS 宿主状态转换测试 7/7 通过；每 CPU 队列容器仍在初始化时分配，自动迁移当前关闭且没有 guest 性能数据。ServiceDirectory 使用开放寻址 URI 索引、稳定槽位、空闲槽复用和 publication-order 链表；扩容重建在 spinlock 外串行化。`cleanup_owner` 每批各扫 entries/listeners 一次并 O(1) unlink，重建仍需线性扫描，索引性能尚未测量。
- **进程快照与 futex：结构改造完成，验收未完成。** 进程快照单次遍历进程表，以最多 64 项的 max-heap 选择最小 PID 页并锁内固定引用；排序、handle-map 查找、capability 创建和输出填充移到进程表锁外。futex 桶哈希混合稳定 process identity 与虚拟地址，wait-queue 精确匹配语义不变。两项均缺 guest 负载和锁争用数据。
- **MemoryAllocator 释放：部分完成。** 释放按内核 mmap 地址区间选择 `vfree`，其余地址直接走 `kfree`，避免 slab 小对象释放前的 VMA 查询。kernel `New`/`BootstrapNew` 仅在分配成功后执行 placement new，`NewArray` 拒绝零长度和乘法溢出，删除辅助函数接受空指针；freelibcxx 的 `Allocator::NewArray` 也拒绝零长度和乘法溢出。Release kernel 目标编译通过；没有专项性能基线，不能据此宣称延迟或吞吐已有量化提升。各 allocator 的耗尽行为、上下文约束及普通缓冲调用点迁移仍待统一。
- **epoll/Mio 暂存与控制索引：部分完成。** 内核每线程复用 readiness vector，并将每次最多收集数限制在 256 个事件（4 KiB），避免每轮等待建立临时 vmalloc 映射；Mio `Events` 持有并复用 raw ABI event vector。epoll_ctl 用 handle→slot 与 watcher-token→slot 开放寻址索引以及 O(1) free-slot 链，扩容/重哈希在 spinlock 外完成；readiness 回调平均 O(1) 查找，析构不再在 spinlock 下分配临时数组。Release kernel 与 pinned NaOS toolchain 的目标构建通过；尚无 guest 行为或性能数据。多线程各自保留最多 4 KiB 内核 scratch，epoll/Mio 的验收矩阵仍待执行。

**当前启动阶段样本（Release，QEMU/KVM，2 vCPU，512 MiB，未启用 KASAN）**：使用 `tests/boot_smoke.py` 的 host monotonic 计时，在串口日志到达标记时采样，轮询间隔 1 ms，n=5。`BSP runtime main entry` → `Bsp kernel main is running` 的 p50 为 42.700 ms，p95 为 47.360 ms，min/max 为 37.901/47.360 ms。该区间覆盖 BSP runtime 初始化到内核主初始化完成；`timer::init()` 是区间内的一项工作，不是计时起点或专用终点。QEMU 启动 → `initd: INFO: shell started` 的 p50 为 12.981818 s，p95 为 13.262286 s，min/max 为 12.717069/13.262286 s。此前记录过同一内核标记区间的候选样本 p50 71.336 ms、p95 74.800 ms（n=5）；本轮 p50 低 40.1%，但旧样本未保留构建提交与完整配置，仍不是冻结的 A/B 基线。此前提到的 750 ms 没有可核对的起止标记，不能据此宣称同区间提升。

本轮 headless Release 验证的内核 span（`python3 tests/boot_smoke.py --build-dir build-release --timeout 45 --no-gdb --nographic --check-boot --measure-kernel-span 'BSP runtime main entry' 'Bsp kernel main is running' --startup-samples 5 q`）为 p50 **41.247 ms**、p95 **42.456 ms**、min/max **39.131/42.456 ms**，n=5。这个序列化日志标记区间对应 BSP runtime main entry → Bsp kernel main is running。Release 启动 → shell 的最近单样本为 **14.799062 s，n=1**（全量重建后的 headless `--check-boot --measure-startup --startup-samples 1`）；此前单样本为 13.978931 s、14.120691 s 和 14.920781 s。宿主负载没有冻结，以上是 headless 启动与功能检查数据；构建提交、负载和重复样本尚未与冻结基线交错，因此不能把数值差异解释为性能 A/B 提升。

本轮 Debug 构建（`CMAKE_BUILD_TYPE=Debug`，KASAN 关闭）完整默认目标构建通过。普通 headless 启动到 shell 为 **7.133316 s，n=1**；启动 smoke 检查 `Bsp kernel main is running` 与 `initd: INFO: shell started` 标记。Debug 下 libipc、CFS/scheduler、memory primitives、framebuffer byte I/O 和 capability churn/MOVE 定向 CTest **24/24 通过**。之后扩展的 opt-in capability guest smoke 在 Debug 下再次到 shell，并通过 4096 项满表、channel receive 失败后重试交付测试；该次启动到 shell 为 **8.771546 s，n=1**。这些是单次功能验证数据，不与 Release 或此前的 750 ms 说法构成可比 A/B。

上述内核区间按 `bsp_runtime_main()` 调用顺序包含：`cpu::init()` 建立 BSP per-CPU 运行时数据和 soft-IRQ wait queue；`irq::init()` 分配 IRQ 表、安装异常/中断/soft-IRQ 回调、初始化 tasklet 并启用 IDT；注册 page-fault listener；`arch::init2()` 在 ACPI 已配置时启用 PCI fault interrupt 与 SCI；`timer::init()` 建立本 CPU timer queue、选择并启动 KVM pvclock/LAPIC event source、执行校准并读取 RTC；`SMP::init()` 复制 AP trampoline、启动 AP、分配 AP 栈、等待各 AP 报到并注册 TLB/call IPI；然后初始化 terminal、I/O manager、device maps、kernel process/idle thread 与初始服务，最后初始化 8042 和安全可用时的 interrupt remapping。SMP trampoline 路径包含固定 10 ms INIT 等待及 200 µs SIPI 重试等待。结束标记之后才执行 ACPI deferred services 和 idle scheduler 启动；较早的架构/ACPI 表初始化在起始标记之前。kernel log 在 event clock 初始化前记 raw TSC ticks、之后记 event-clock 微秒，因此跨越 `timer::init()` 的串口时间戳不可直接相减；性能数字使用 host monotonic 标记到达时间。

以上实现记录不改变后续批次的完成标准。Stage 0 的冻结 A/B 基线、capability 满表跨进程 channel receive MOVE 回滚、RawChannel worker 完整周期预算/续跑与 worker 创建失败注入，以及本轮 Timer/CFS/ServiceDirectory/进程快照/futex/epoll 改动的 guest 行为与性能验收仍是开放事项。

## 验证记录与开放事项

### 正确性与集成

- capability 在宿主 C++ 测试中覆盖扩容边界、逐点分配失败和随机插删；在 NaOS 中验证单进程 4096 项真实可用，第 4097 项得到接口规定的耗尽结果，关闭后可重新分配。验证重复替换、保留条目、满表时 MOVE 回滚、dup/restrict/fork 的失败原子性、旧 handle 拒绝、计数和引用平衡。分配失败夹具只在专项测试启用。
- 普通堆覆盖零长度、尺寸溢出、支持的及超出支持范围的对齐、旧 4 KiB 与 8 KiB 分流边界、内存不足、并发释放和分配器归属校验。验证失败后没有构造对象或遗留分配，并覆盖启动切换、所声明的 IRQ/持锁调用上下文，以及 Debug、Release 和 KASAN 的分配与释放行为。
- 每个阶段通过相关 C++ 测试与 SMP QEMU smoke。容器先跑 freelibcxx 测试，IPC 跑 libipc C ABI 合同测试，再验证内核适配器的 capability、fault、ready queue 和 deadline。涉及跨平台 Rust/servicekit 时先跑 Linux workspace preflight，再按仓库约定使用固定的 NaOS Rust 工具链跑实际 guest。覆盖 Release、Debug 和相关 KASAN 场景，正常启动达到交互 shell。
- QEMU 由仓库 launcher 在各自 build 目录运行，独立测试脚本检查当地串口日志。内核测试使用 opt-in 夹具，用户态 smoke 由显式 `/etc/init.sh` 调用并同时输出到 stdout 和原生日志。 [仓库测试约定](../AGENTS.md) · [启动测试 wrapper](../tests/boot_smoke.py)

### 性能证据与判定方法

基线与候选在同一机器、CPU 数、构建配置、KASAN 状态和加速器下交错运行。记录提交、命令、输入、预热、样本量和计时来源。优先用可关闭的每 CPU 计数器和抽样，记录采样本身的开销，避免在热路径逐次输出日志。以单核和多核对照，至少覆盖 1、2 和受测机器可用的一组较高核心数。报告吞吐、中位数、P99、最大关中断时长、峰值暂存和相关结构计数。Guest 用于实际 NaOS 路径验收，宿主实验用于隔离容器算法成本。 [已有数据面测量的边界](DATAPLANE_MEASUREMENTS.md)

| 负载 | 必报指标与验收 |
| --- | --- |
| 句柄与 hashmap | 32、256、767/768、4096 项，覆盖顺序、稀疏、命中/未中、插删与替换。记录节点分配、重哈希耗时、桶链分布及锁内时间。替换已有键的普通更新路径零重哈希。Release 句柄定位组合无动态整除和固定 8 B 拷贝调用。 |
| epoll | 客户端容量 16、1024、4096，分别测空轮询、少量就绪、大批就绪和多等待者。默认容量热循环每轮临时 `vmalloc/vfree` 以及由此产生的 TLB IPI 均为零。 |
| RawChannel | 固定消息长度，增大无关 Channel 数，并加入资源转移和孤儿组件 churn。报告每条消息的回收次数与 P99、工作预算和未回收候选数。稳态字节消息的回收工作量与无关 Channel 数解耦，稳定孤儿在负载运行中可回收。 |
| 定时器与调度 | 定时器使用跨 CPU 的大量挂起、提前取消和成批到期。调度使用同 CPU 与跨 CPU 的阻塞/唤醒往返并增加可运行线程数。记录扫描步数、动态分配次数、唤醒 P99、deadline lateness 和关中断时间，满足批次 3 的结构验收。 |
| 普通堆与 slab | 测小对象同核/跨核释放、4 KiB 与 8 KiB 附近的尺寸、16 KiB 临时缓冲和长时间混合尺寸分配。普通小对象释放的 VMA 查询数为零。候选页块后端记录 `vmalloc/vfree` 次数、TLB IPI、分配 P99、峰值占用、页块浪费和高阶页可用性，再决定阈值。 |
| VM、索引和日志 | 分别测 map/protect/unmap、PID/URI 查找与分页、同桶 futex 和日志突发。记录 IPI 目标数、锁争用、扫描步数、持有内存、日志 gap/丢弃及 P99。每项保留小规模负载对照。 |

暂定性能门槛为主目标负载的 P99 耗时降低至少 15%，或单位操作的 CPU 成本降低至少 15%。常见小规模负载的 P99 和吞吐回退控制在 5% 以内。阶段 0 按实测噪声冻结工作负载、样本数和判定口径。结构性计数达标与性能收益各自记录，容量和正确性修复按接口合同验收。
