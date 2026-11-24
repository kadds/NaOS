# ADR：NaOS 内核 Generic KASAN

- 状态：Accepted
- 范围：四级页表 x86-64 NaOS kernel C/C++
- 相关文档：[Kernel Log ADR](ADR_KERNEL_LOG.md)、[系统架构](ARCHITECTURE.md)

## 决策摘要

内核使用编译器 Generic KASAN outline 插桩、NaOS 自有 freestanding runtime、shadow memory 和分配器生命周期钩子，检测受插桩访问中的越界与释放后访问。KASAN 覆盖范围由一个内核构建选项统一开启，独立于 Debug/Release；普通 userland 和 hosted library 不使用内核 KASAN ABI。

## 背景

NaOS 是 freestanding 内核，不能依赖 hosted `libasan`、heap、异常、VFS、用户态服务或普通日志线程处理错误。检查还必须适用于优化构建、SMP、IRQ 和启动阶段；错误报告自身不能因分配、等待或递归插桩而失效。

## 决策

### 插桩边界

- 使用 Generic outline 检查；不采用 inline shadow probe。
- `NAOS_KASAN_SHADOW` 是唯一的覆盖开关。开启时，对内核 C++ 和 kernel-only archive 启用访问、stack/global redzone 与 use-after-scope 插桩；Debug 和 Release 采用相同覆盖语义。
- runtime、shadow 操作、报告闭包、raw 内存操作和启动入口不插桩。相关代码不得隐式依赖 hosted runtime 或允许递归进入 KASAN callback。
- 编译器 ABI 必须与 runtime 实际提供的入口一致。必需 ABI 不受支持时，构建或链接失败；不提供空实现掩盖缺口。
- use-after-return 只在编译器产生可支持的 fake-stack ABI 时启用。kernel Rust、userland sanitizer 和抽样 guard pool 不属于本 ADR 的范围。

### Shadow 地址与映射

每个 shadow byte 描述 8 个业务地址：

```text
shadow(address) = (address >> 3) + 0xdfffe00000000000
```

在当前四级页表布局中，shadow 保留区为 `[0xffffd00000000000, 0xffffe00000000000)`，对应的业务地址域为 `[0xffff800000000000, 2^64)`。地址和边界均按半开区间解释。

Shadow 使用 supervisor、NX、普通 RAM 映射。完整且对齐的 shadow 区间在物理 backing 连续并满足 2 MiB 对齐时使用 2 MiB leaf；边界、稀疏区和分配受限区使用 4 KiB leaf。只为明确支持的内核映射建立 backing；不把未知地址映射到共享的可访问零页，也不为 KASAN 拆分业务 huge page。Shadow fault 是内核诊断故障，不能进入 pager、lazy allocation 或 usercopy 恢复路径。

Shadow 页在业务地址被使用或发布前准备完成。启动顺序分为 bootstrap、shadow-ready、生命周期跟踪和访问检查启用阶段；必要 backing 无法建立时，KASAN 内核启动失败，不静默退化为部分覆盖。每个可运行的 CR3 和 AP 栈在进入插桩代码前都必须能访问相同 runtime 与 shadow。

Vmalloc shadow 按需准备。映射和 shadow 更新属于同一事务；失败时回滚映射与元数据。首版 shadow backing 按 high-water 增长并保留至关机，以避免相邻 VMA 共用 shadow 页时错误回收。

### Shadow 编码与访问检查

- `0` 表示 8 字节全部可访问；`1..7` 表示 granule 前 N 字节可访问；高位 poison 值表示整个 granule 不可访问。编译器保留的 stack/global poison 含义不得重用。
- 对象起点至少按 8 字节对齐；不同对象不共享 shadow granule。部分尾 granule 只开放请求长度内的字节。
- 检查先处理零长度、溢出和支持的地址域，再扫描覆盖范围内的全部 granule。不能只查首尾 granule，也不能逐数据字节检查。
- 检查与实际访问不是原子操作。对象发布、引用计数、锁和回收同步仍由原有生命周期协议保证。

### 内存生命周期

分配器在对象可见前开放精确 payload，在释放完成且无合法读者后 poison。KASAN 元数据不替代分配器状态或对象同步。

- Slab 保留独立的物理 stride 与请求长度。redzone 和 bucket 内未请求部分保持 poison；free 无条件检查精确 payload 起点、所属 cache、slot index 和 live 状态。
- Slab 状态复用现有 bitmap，并在页描述符保存 owner；不建立持久的逐 slot 分配历史表。可选 quarantine 使用预分配描述符、有界队列和总字节预算；容量不足时按策略绕过延迟复用并计数。
- Buddy poison 以实际分配块为边界。若调用层没有保留原始字节长度，KASAN 不声称能检测该页块内部的精确请求尾越界。
- Vmalloc 按请求长度开放 payload、poison extent 尾部。释放先标记 freed，再撤销映射、完成全 CPU TLB 同步，最后回收 backing 和 VMA。
- Shadow、页表、线程栈、slab 等内部 backing 通过明确的所有权交接维护 shadow 状态，runtime 不检查自身元数据。

普通堆分配和释放不支持在 NMI 中执行；需要 NMI 分配时应使用独立、边界明确的紧急池。

### 栈、全局变量与启动

编译器负责受支持 C++ 栈对象和全局对象的 redzone。全局描述符在 shadow 准备后应用；注册 ABI 不能以空 stub 替代。栈 shadow 必须在编译器序言首次写入前映射，涵盖 BSP/AP、线程、IRQ、异常和 NMI 栈。用户态切换等非局部控制流在放弃旧内核栈帧前清除 stale shadow；栈只有在不再被处理器使用后才能 poison 或释放。

### 内存函数与 usercopy

公共 `memcpy`、`memmove`、`memset` 在 KASAN 构建中检查完整业务范围，再调用 raw 实现。编译器的 `__asan_mem*` ABI 也检查范围后调用 raw 实现，不能回调 checked 函数造成重复检查或递归。Raw 实现不插桩。

Usercopy 只检查 kernel buffer 一侧；用户地址仍由原有用户范围和 fault continuation 处理。只有 faulting RIP 精确匹配本次复制指令且 CR2 落在用户 operand 时才可恢复。Kernel buffer、shadow/runtime fault 和被中断路径不得被转换成普通用户 FAULT。

所有异常、IRQ、NMI、IPI 和 syscall 入口在首次调用编译代码前清 DF，同时保留被中断现场的 RFLAGS 供正确返回。KASAN 检查预期访问范围，不能检测 DF 错误改变后的真实机器访问方向。

### 报告与 SMP fatal path

访问检查不分配、不睡眠、不取普通锁、不做 IPC，也不唤醒日志 worker。Fatal reporter 使用预分配的 per-CPU 缓冲和 lock-free 状态；嵌套报告降级为最小诊断。输出不读取可能失效的业务地址，不依赖普通 logger、VFS 或服务。

报告 CPU 先取得 fatal owner，打印 KASAN 原因并刷新 panic terminal，再请求其他 CPU 停止，避免目标 CPU 持有 terminal 状态时冻结输出。普通 panic 与 KASAN panic 共用 fatal-stop 协议；错误类别由发起 CPU 的报告给出。SMP 复用 `IPI_CALL`：普通请求进入有界函数队列，fatal 状态在 IPI handler 中选择快照并停止路径；不新增专用 KASAN stop vector，也不等待 IPI 应答。

### 覆盖边界

Generic KASAN 不提供指针来源或对象内部字段验证。落在另一活对象中的越界、未插桩汇编访问、DMA 写入、未初始化读取和一般数据竞争不属于它的直接检测范围；并发 free 与访问仍违反对象同步协议时，检查与访问之间的竞态不能保证全部被捕获。

## 备选方案

### 链接 hosted `libasan`

不采用。它依赖 hosted runtime 与用户态执行环境，无法满足 freestanding 内核的启动、分配和 fatal 输出约束。

### Inline instrumentation

不采用。outline callback 保持检查逻辑集中，限制文本体积与每个访问点的插桩开销；shadow 布局、compiler ABI 和 runtime 仍由内核明确管理。

### 持久逐对象历史表

不采用。每次访问查表会扩大热路径成本并增加同步、分配和报告重入风险。KASAN 采用 shadow 与分配器现有状态；报告不承诺分配/释放 PC 或 generation 历史。

## 后果

该决策让优化内核可以使用同一套对象边界与生命周期检查，同时使普通启动不依赖 sanitizer runtime。代价是需要维护编译器 ABI、shadow 初始化和映射同步，并承担 shadow、redzone、栈扩张及 quarantine 的内存与性能成本。检查结果只覆盖受支持、受插桩且 shadow 生命周期已维护的访问。

## 参考

- [Linux KASAN](https://docs.kernel.org/dev-tools/kasan.html)
- [GCC Instrumentation Options](https://gcc.gnu.org/onlinedocs/gcc/Instrumentation-Options.html)
- [Clang AddressSanitizer](https://clang.llvm.org/docs/AddressSanitizer.html)
