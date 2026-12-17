# ADR · NaOS 用户态 bpf 与动态附加

- 状态：Proposed
- 日期：2026-12-12
- 首期面向 NaOS x86-64。按进程授权、镜像快照和符号查询遵循[进程观测公共契约](PROCESS_OBSERVATION_ADR.md)。[perf](USERSPACE_PERF_ADR.md) 自行完成 CPU 采样、展开和出图，可在未安装 bpf 的系统上运行。

## 1. 执行模型决策

交付 `/bin/bpf` 和系统登记的 `libnaos_bpf_agent.so`。对已启动、允许调试且未链接 BPF runtime 的原生程序，按函数入口附加一个观察程序。首期只有**目标进程内的 Agent 辅助线程异步执行 rbpf/JIT** 这一种模式。禁止回退到目标外执行。无需额外 worker 进程或常驻 `ebpfd`。

```text
目标业务线程命中函数入口
    → 内核将定长记录写入有界队列 → 业务线程继续
                         ↓
              目标进程的 Agent 线程
              批量读取 → rbpf JIT 过滤
                         ↓ Channel
              bpf attach 命令显示结果与统计
```

前台命令持有控制权，负责授权、查符号、启动、解绑和输出。命中记录直接交给 Agent，CLI 不转发原始事件。首期命令退出即结束本次附加。支持运行期间多次命中，不承诺命令退出后后台采集。业务线程承担调试异常和有界入队开销，不等待 Agent、JIT、IPC 或终端输出。异步模式不能同步替换实参、修改返回值或阻止原函数执行。

## 2. 命令、信任边界与启动顺序

```sh
bpf attach --pid 123 --symbol 'fixture!handle_request' --program filter.o --section .text --duration 10s
```

1. 从受限策略取得绑定当前目标的 Process view。要求 `process_image_inspect`、`process_debug_observe`、`process_load_module`，以及目标侧受限 JIT 授权。PID 仅用于查找。使用 `libnaos_symbols.so` 核对镜像和函数入口。名称歧义直接报告候选。
2. 创建有租期的调试会话并取得唯一事件读端。准备系统批准的 Agent、策略允许的 BPF 对象和结果 Channel。启动受管辅助线程，装载顺序见 §5。
3. Agent 完成对象校验、JIT 发布和事件读端初始化后回 `READY`。CLI 此时重新取快照，验证最初选中的映射仍在，提交执行断点。断点安装成功才声明附加成功。若安装失败，立即结束准备好的 Agent。
4. CLI 收取通过过滤的事件并输出统计。到期或中断时解绑。授权、装载、编译和发布失败均报告阶段与原因。解释器只在测试中对照 JIT 结果。

Agent 与目标共享地址空间及进程 capability 表。系统批准的 .so 身份不能替代对用户提交的 .o 的授权。首期只接收目标策略明确允许、封存且通过校验的可信程序。授权限定模块、对象身份、目标代次和资源预算。目标内结果只作诊断，不能作为可信审计证据。调试管理权、租约撤销权和其他进程的资源始终留在授权方或 CLI。独立栈与 TLS 不提供安全隔离。

## 3. 通用调试会话

借鉴 [Linux PTRACE_SEIZE](https://man7.org/linux/man-pages/man2/ptrace.2.html) 的非停止附加及 [uprobe 文件偏移模型](https://docs.kernel.org/trace/uprobetracer.html)。内核处理进程授权、断点、调度、队列和回收，BPF 对象、符号和过滤语义留在用户态。以下为 NaoIDL 风格评审示例，正式 schema 再分配方法 ID、scope、UUID 及权限位。

```text
Process.open_debug @rights(process_debug_observe)
  request   u64 exec_generation, u32 queue_capacity, u64 lease_ns
  response  handle<debug_session> session

DebugSession.take_event_reader()
  -> handle<event_reader, read + wait + transfer, move> reader
DebugSession.add_exec_breakpoint(exec_generation, mapping_generation,
                                 mapping_id, image_identity, file_offset, tid)
  -> u64 breakpoint_id
DebugSession.remove_breakpoint(breakpoint_id)
DebugSession.detach()
DebugSession.status() -> state, end_reason, hits, dropped_hits

EventReader.read_events(buffer, offset, capacity_bytes)
  -> written_bytes, next_record_bytes, dropped_hits, state, end_reason
```

- **权属。** 会话只允许取一次 reader。该读端只能 MOVE 给同租约授权的目标，交付时去掉 TRANSFER 并绑定辅助线程。Agent 只有等待与批量读取权。CLI 保留管理权和终态查询权。输入缓冲区沿用可写、可映射、有 TRANSFER 权限的 MemoryObject 参数，检查有效 view 和容量。交付完整记录才推进游标。读端关闭或线程退出使生产停止。
- **断点。** 内核检查当前快照代次、映射身份、可执行范围和文件偏移。tid 为 0 时匹配所有现有和新建业务线程，指定 TID 时绑定线程实例。始终排除本会话辅助线程，防止自触发。x86-64 使用有限的硬件执行断点，切换和迁移时更新状态。成功回执覆盖已在其他 CPU 运行的线程，槽位不足整体失败，目标原代码页不变。
- **命中。** 只消费属于本会话的执行断点。预分配队列记录版本、长度、单调时间、CPU、TID、探针 ID、镜像代次、入口地址和序号。队列满时丢弃本次记录并计数，随后继续原指令。其他调试异常保留 [SIGTRAP 语义](../naos/src/kernel/arch/exception.cc#L133)。命中路径禁止分配、每次打印日志、等待消费者或执行 BPF。
- **结束。** epoll 通知可读或终态。终态与计数独立于数据队列。移除操作完成相关 CPU 的断点清理后返回。detach 幂等，正常停止可有界排空，撤销按[租约规则](PROCESS_OBSERVATION_ADR.md#L5)立即封闭读取。关闭与故障收尾见 §5.4。

后续 debugger 可另行定义 `interrupt_thread`、一次性 `StopToken`、`get_regset` 和 `resume`。受控暂停需要独立授权，保留原有作业控制暂停。首期不依赖这组接口。

## 4. BPF 对象、Rust libc 与 JIT

### 4.1 Agent 内的执行

Agent 通过只读映射解析封存的 `ET_REL / EM_BPF` 文件。首期限制为小端、单一明确的可执行 section、无重定位、无 helper 的观察程序。校验指令集、控制流上限、私有栈、初始化状态和事件字段访问范围。不能证明有界的程序一律拒绝。每次附加只编译一次，输入为固定小端事件副本和私有 VM 栈，返回 0 丢弃，非零保留。程序无目标内存访问接口。对象大小、指令数、单次执行预算、队列和输出字节均受策略上限控制。[rbpf ELF 示例](https://github.com/qmonnet/rbpf/blob/v0.4.3/examples/load_elf.rs#L53-L66)

### 4.2 兼容边界

1. **固定 JIT 基线。** 从已核对的上游提交 `9d20f94cda158fb15232776e5213ed178d184090` 建立适配分支，开启 rbpf 的 `std` 和原生 x86-64 JIT。该提交的 JIT 用 `libc::mmap` 分配 `RW` 页，发射并修补机器码后调用 `libc::mprotect` 切为 `RX`，最后用 `libc::munmap` 回收。NaOS 适配为代码缓冲区显式申请下面的 JIT 映射权限。Linux 测试使用上游的普通匿名映射路径。[上游 JIT 分配与发布](https://github.com/qmonnet/rbpf/blob/9d20f94cda158fb15232776e5213ed178d184090/src/jit.rs#L1155-L1195)
2. **保留原生错误语义。** 为 Rust `libc` crate 补充 NaOS 的 mmap、mprotect、munmap、MAP_FAILED、映射和保护标志及线程局部 errno 绑定。Agent 链接专用 C ABI 兼容层，经 naos-sys 访问 VM。仅此边界将失败转换成 POSIX 返回值和正 errno。rbpf 的 NaOS 适配在失败处立即读取兼容层错误，保留原始 NaOS status 及操作阶段。原生 Rust PAL 沿用原生 transport status 和协议错误，不让全局 `std::io::Error::last_os_error()` 依赖该槽，不给普通 Rust 程序引入 mlibc。C/C++ 路径仍由 mlibc 提供，避免同一符号存在两个 provider。[Rust Native ADR](RUST_NATIVE_USERLAND_ADR.md#L311) · [std 错误约定](../naos/third_party/rust-naos/library/std/src/sys/io/error/naos.rs#L6)
3. **给 JIT 专用映射一次 `RW → RX` 的权限。** 现有 `memory_protect` 对普通映射只能收紧权限。首期为获授权的进程引入显式 JIT 映射，拟由 NaOS 专用 `MAP_JIT` 标志请求。授权由受限的 ServiceDirectory 路径提供，普通匿名映射沿用既有权限规则。JIT 页只允许私有匿名映射，初始为 `RW`，发射完成后对整个映射进行一次 `RX` 发布。内核在发布执行权限前消除可写映射并完成必要的跨 CPU TLB 同步。`RWX`、未授权申请、部分映射发布和发布后恢复写权限均拒绝。发布失败不得留下可执行的部分结果，清理由映射的所有者负责。生成代码的地址在成功发布前不交给执行器。[现有 VM 权限收紧](../naos/src/kernel/mm/vm.cc#L1481)

目标策略只为该租约下的受管线程和专用映射授予发布权。映射标志不能单独授予权限。拒绝扩展整个进程的普通匿名映射权限。撤销时先停止新发布和新执行，在途执行退出后回收代码页。

## 5. ld-naos 与辅助线程

### 5.1 入口与 TLS 契约

采用 [TLS ADR 的子线程 ABI](RUST_NATIVE_TLS_ADR.md#L91)。**所有新线程在第一条用户态指令前都有可用的 TP/TCB**。普通线程使用应用 TLS。受管辅助线程使用与系统 loader 版本匹配的初始 TLS 模板、独立栈与公共 TCB 前缀。模板和布局由发行时的 loader ABI 定义，内核只验证已准备的内存范围并安装不透明 TP。禁止从尚未准备好 TLS 的普通 Rust 代码启动。

| 时点 | 主体与责任 |
| --- | --- |
| prepare 之前 | 用户态模块启动逻辑取得已登记的 loader 描述、附加入口和初始 TLS 布局。复用驻留 loader。静态目标使用同一系统登记的自包含引导镜像。为新线程备好初始 TLS、TCB 和栈。无法提供合法初始环境则拒绝附加 |
| `prepare_thread` | 内核验证租约、代次、登记入口、栈、TP 与资源，创建未运行线程。不运行 ELF 构造器或 dlopen |
| `Thread.start()` | 在调度前重查授权和代次，提交资源并安装 TP。新线程进入目标内的 `loader_attach_entry`。首次引导只做一次自重定位与 loader 初始化，驻留 loader 沿用现有模块表 |
| 线程运行后 | 该线程调用 ld-naos 的封存镜像装载入口，与 dlopen 复用同一个核心。完成 Agent 重定位、TLS 和初始化后调用版本化 Agent 入口，在同一线程运行事件循环 |
| 线程返回 | 先停止执行 BPF，完成 Agent 清理和 TLS 析构，再由 loader 释放模块引用，最后走不再访问 TLS 的退出路径。线程退出后回收栈和初始 TCB |

首次引导所需的 TCB 和初始模板必须能在不运行目标侧 loader 的情况下准备。由系统登记的 loader 描述提供固定布局与可复制的初始模板，用户态按公共 ABI 准备，内核验证来源和范围。运行期装载沿用同一个 TLS provider。首版只允许 Agent 在辅助线程使用独立的模块 TLS，既有应用线程无需重排静态 TLS。若模块要求修改其他线程的 TLS 布局，装载失败。跨 loader/Agent 调用由运行时管理 TP、allocator 和嵌套返回，禁止重复初始化应用 runtime。该契约须同步进入[动态链接器 ADR](USERSPACE_DYNAMIC_LINKER_ADR.md#L153) 的运行期扩展。现有 [loader 启动入口](../naos/src/usr/rust/ld-naos/src/start.S#L39) 与 [image_enter](../naos/src/kernel/task/image_enter.cc#L48) 仍只处理进程启动。

### 5.2 通用原语与资源提交点

保留通用能力。用户态 `start_module` 组合它们，内核无 BPF 或 AgentControl 接口。模块允许范围由目标策略及系统登记身份决定，入口限定为该模块声明并验证的附加入口。禁止调用方指定任意目标地址。

| 接口草案 | 契约 |
| --- | --- |
| `Process.open_address_space(exec_generation) -> AddressSpace` | 需要 process_load_module。仅能管理本次授权新建的区域，绑定目标和代次 |
| `AddressSpace.reserve(size, align) -> Region` | 保留有界区域，保留失败不改变原有映射 |
| `Region.write(offset, bytes)` | 限尚未发布的非执行启动数据。大对象由调用方直接映射、填充并 seal |
| `Region.map(object, object_offset, region_offset, length, permissions)` | 校验 view、授权、范围和 W^X。可执行来源限已登记、验证且封存的模块 |
| `Process.prepare_thread(entry, stack, thread_pointer, start_args, resources) -> Thread` | 固定本次使用的区域和资源描述，准备未运行线程，持有可取消的资源转移预留 |
| `Thread.start() / status() / stop()` | 一次提交，重复 start 查询同一次启动结果。stop 请求协作退出，未启动时取消准备。status 独立报告准备、运行、终止和失败 |

**资源的唯一提交点为 Thread.start 成功发布线程。** 复用 [libipc 资源转移与原子提交](OBJECT_CALL_ADR.md#L365) 的规则，显式校验 scope、绑定、版本、权限、索引、数量与 MOVE/DUPLICATE 方式。预留有期限，不能长期占用目标槽位。

1. 准备阶段只预留，目标看不到可用句柄。MOVE 的资源不能并发重复发送。取消、超时、代次变化或启动前失败撤销预留，仍存活的源端保有原资源，已关闭的源端不复活。回收未运行线程和专用区域。
2. 提交时原子完成 MOVE 消费、DUPLICATE 权限衰减、目标本地句柄激活和启动参数发布，之后线程才可运行。Channel endpoint 与事件读端只允许 MOVE。封存的模块与 .o 使用获准的只读映射 view。只传资源索引，禁止复用源进程的句柄数字。结果不明时用同一 Thread 查状态，禁止另建线程重试。
3. 提交后 dlopen、校验或 JIT 失败只清理接收方已取得的资源，不恢复已 MOVE 的源权限。Thread.start 成功仅表明线程已发布，READY 表明 Agent 初始化完成，断点安装回执才表明探针生效。

### 5.3 动态装载与通信

装载依赖 [ld-naos 运行时动态装载 ADR](USERSPACE_DLOPEN_ADR.md) 的受管线程、封存镜像、动态 TLS 和安全卸载契约。Agent 为自包含 x86-64 PIC ET_DYN，使用 `RTLD_NOW | RTLD_LOCAL`。版本化导出初始化失败时，先清理 Agent 资源，再释放模块引用。通用 loader 的错误独立于 Agent 返回的错误。

一份有界启动参数含版本、尺寸、section、对象长度和资源索引。启动资源为批准的 .so、承载 .o 的封存 MemoryObject、事件读端及一个双向 Channel endpoint。与 CLI 之间只用一对现有 Channel。私有消息头含版本、类型和长度，消息为 READY、ERROR、RESULT_BATCH、STOP 和 DONE。结果批次含序号和累计统计。无需原始事件中转、共享 ring 或第二个进程。

Agent 用 epoll 同时处理事件、控制和 peer-close，按有界批次工作。输出阻塞时限制待发字节并丢弃超额结果。分别统计内核丢样、BPF 主动过滤、结果丢弃和成功交付。控制与终态优先，队列满时仍可借会话及线程状态确认结束。CLI 校验消息版本、声明长度和实际字节数，拒绝畸形消息。撤销后停止输出并丢弃尚未消费的批次。

### 5.4 解绑与故障

主动解绑先停探针并等待各 CPU 清理断点，再通知 Agent 有界排空、返回 DONE。停止接收新事件后清理 JIT，回到 loader，待模块引用、回调和在途执行归零才允许卸载。驻留 loader 及其他调用者的模块引用保持有效。禁止在仍有线程执行时解除其代码映射。

DONE 只表示事件处理结束。Agent 返回前撤销本次注册的回调和后台工作，运行时在仍持有模块引用时完成辅助线程的模块 TLS 析构，再释放模块引用和线程上下文。CLI 通过 DebugSession 确认断点已撤，通过 Thread.status 取得终态和通用线程退出值。引导线程用退出值区分本次资源已释放、仍被引用、释放失败。缺少完整退出结果时只报告清理未确认。退出值属于用户态约定，内核不解释模块状态，CLI 无权直接读取目标模块表。详细规则见 [ld-naos 回调与卸载契约](USERSPACE_DLOPEN_ADR.md#L218)。

CLI 异常退出、控制通道关闭或租约失效由内核停止事件生产并唤醒等待者。Agent 不依赖 STOP 才能退出。超时报告清理中并禁止重新附加，禁止强杀持有应用锁的线程或提前释放映射。目标退出由地址空间销毁兜底，不能为了等待 CLI 或用户态析构而阻塞退出。首版同一目标同时只允许一个活动附加。

**故障边界。** 首期没有独立执行进程。目标策略必须明确允许可信 Agent 与目标共担故障。输入校验失败、授权失效、队列满、可预期的分配失败和 JIT 发布失败均应可恢复，禁止调用进程退出入口。若 Agent 或其依赖执行 abort、触发致命信号或破坏进程内存，目标也可能退出。CLI 按实际终态报告目标退出或原因未知，不能将通道断开一律解释为正常解绑。

## 6. fork 与 exec

Linux 的 [execve](https://man7.org/linux/man-pages/man2/execve.2.html) 成功时移除调用线程之外的其他线程。[fork](https://man7.org/linux/man-pages/man2/fork.2.html) 在子进程只保留调用线程，普通地址空间仍会复制，可用 MADV_DONTFORK 排除部分映射。Windows 的 [CreateProcessW](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessw) 创建新进程和主线程，句柄继承单独控制，适合对照 NaOS spawn。原进程内替换镜像仍按 NaOS exec 语义设计。

### 6.1 NaOS 的推荐定义

[现有 exec 准入](../naos/src/kernel/task.cc#L1808) 在其他线程存活时拒绝 exec。增加一个 Agent 不能使原本可成功的单业务线程 exec 返回 WOULD_BLOCK。建议内核为受管辅助线程记录所属租约和镜像代次。身份来自已登记启动事务，普通线程不能自报。保留对其他业务线程的现有准入规则，首期不扩大到任意多线程 exec。

- **准备阶段。** exec 与附加启动在同一进程生命周期边界串行裁决。exec 获得准入后拒绝新附加和新线程发布，取消尚未提交的辅助线程准备。先在独立地址空间完成可失败的镜像准备。准备失败释放准入，原镜像、代次和已有活动会话继续有效。
- **提交阶段。** 新镜像准备完成后，停止旧探针和新事件交付，取消辅助线程的等待，在内核可安全回收的边界确认它已离开旧地址空间及相关内核访问，再提交地址空间切换和代次递增。不得只跳过线程计数检查。旧地址空间整体销毁时无需执行旧模块析构，不等待 CLI、Channel 回复或用户态 loader 锁。若提交前无法安全完成，禁止释放旧地址空间，回退到旧程序并明确报告会话是否已终止。
- **fork。** 与装载、卸载及模块表变更协调。子进程仅保留调用线程，剔除租约、断点、会话、读端、Channel、Agent 专用栈、TLS、私有堆、JIT 和专用模块映射。共用 loader 保留正常应用模块与其引用，清除观察专属记录和失效缓存。VM、页表、资源表与 loader 快照必须一致，禁止留下指向已排除映射的指针或无人能释放的锁。父进程原会话继续。[VM fork](../naos/src/kernel/mm/vm.cc#L1754) · [动态链接器 fork 约定](USERSPACE_DYNAMIC_LINKER_ADR.md#L177)
- **隔离要求。** 辅助线程的等待可取消，常规事件循环不依赖应用锁、应用 allocator 或应用线程协作。loader 只在装卸时进入受协调的临界区。辅助线程不能独自维持应用生命周期，也不能替业务线程接收进程定向的应用信号。进程整体的作业控制暂停与退出仍有效。若目标运行时无法满足这些条件，附加前明确拒绝，不改变目标原有的 fork、exec 和退出结果。

## 7. 首期验收

| 范围 | 必须观察到的结果 |
| --- | --- |
| 运行位置 | 普通 C/C++ 目标启动后按符号附加。目标内独立 TID 执行真实 rbpf JIT，CLI 只收到结果。无新增工作进程，无 CLI 代执行，无 Agent 时附加失败 |
| TLS 和装载 | 静态目标与驻留 loader 目标均验证首条用户指令的 TP、首次自重定位、应用 TLS 不变、重复打开和最后引用释放。C/C++ 夹具实际调用 dlopen、dlsym、dlclose |
| Rust libc 和 JIT | 固定 Rust 工具链链接启用 std 的 rbpf。解释器与 JIT 对照。覆盖未授权、RWX、部分发布、回写、失败回收和跨线程 errno，原生错误码不变 |
| 正确性与背压 | 已知次数调用的未丢样结果可核对。阻塞 CLI 输出和放慢 Agent 时业务计数仍增长，队列有界、分别报告丢弃，支持取消。验证零自触发、原 text 不变、原 SIGTRAP 仍可用 |
| 授权与启动事务 | 覆盖错误目标、错误代次、越界区域、未登记入口、无权资源、准备后取消、提交回复丢失和提交后初始化失败。MOVE 端点任何时刻至多一个有效持有者 |
| 生命周期 | 业务线程新建及 CPU 迁移、槽位耗尽、撤销、CLI 崩溃、端点关闭、目标退出。对照未附加的同一程序验证 fork 成功且子进程无残留、exec 准备失败旧会话继续、成功 exec 无旧线程或越代事件。覆盖装载中 exec、慢消费者和在途 JIT |
| 清理和故障边界 | 收到 DONE 后人为延迟测试夹具的 TLS 析构，CLI 不提前报告资源已回收。受控分配失败时应用心跳继续，独立夹具异常退出时 CLI 能报告目标终止 |
| 独立性 | 不安装 perf 仍能运行 bpf。删除 bpf 与 Agent 后 perf 可独立采样和出图。两个工具共用符号库并分别验证权限 |

先运行 Linux 的 `cargo test --locked --workspace`，再用仓库固定 Rust 工具链构建完整默认目标。NaOS 验收通过显式 opt-in 的 `/etc/init.sh`，QEMU detached 运行后检查选定构建目录的 `kernel_out.log`。guest smoke 同时写入 `_s_log` 和 stdout。以上为计划验收，解释器可运行或仅能链接均不能证明已支持目标内 JIT。
