# ADR：独立用户态 ld-naos 与 Multiboot 共享库集合

- 状态：架构决策已实施。实现和验证范围见 §4；不支持旧 ABI 或 `ET_EXEC`。
- 日期：2026-11-26，2026-12-01 转为 ADR
- 范围：NaOS x86-64、Multiboot2、进程启动 ABI、VM、Rust/C 用户态、构建部署与调试
- 相关文档：[总体架构](ARCHITECTURE.md)、[启动 ADR](INITRAMFS_BOOT_ADR.md)、[对象 ABI](OBJECT_CALL_ADR.md)、[用户态文件系统](USERSPACE_FILESYSTEM_ADR.md)、[TLS ABI](RUST_NATIVE_TLS_ADR.md)、[MemoryObject 共享](MEMORY_OBJECT_SHARING_ADR.md)、[MemoryObject seal](MEMORY_OBJECT_SEAL_PLAN.md)

## 1. 背景

内核负责进程映像切换、线程和 VM；动态依赖、符号、TLS 和 ELF 初始化函数由用户态 loader 协调。早期服务在磁盘系统根挂载前启动，因此 loader 本身必须作为 Multiboot2 模块提供。内核从启动模块中选择唯一的 `ld-naos`，用户态依赖仍通过 ServiceDirectory 和获准文件路径访问。

内核继续管理地址空间、线程和初始资源。ELF 动态装载在目标进程内完成，可直接使用该进程的 VM 和运行时状态。固定启动集合让早期服务无需磁盘库搜索，并给 libc、Rust std 和应用 allocator 一个共同的发布边界。

## 2. 决策

NaOS 只支持动态可执行文件。用户态可执行映像必须是 `ET_DYN` 并带唯一 `PT_INTERP` `/bin/ld-naos`；固定地址 `ET_EXEC` 和静态 ELF 均不受支持。内核验证目标为可执行 `ET_DYN` 并建立 ProcessStart，但不解析 `PT_INTERP`、不接受调用方提交的 interpreter handle。内核按启动策略从 Multiboot2 的 `ld-naos` 模块建立 loader 映像，作为实际初始映像启动；目标 ELF 由 ProcessStart 交给 loader，解释器路径由 loader 校验。早期 vfsd 目标同样由 Multiboot2 提供，并通过同一 loader 启动路径运行。所有组件按同树当前 ABI 重编译，不保留旧静态启动或旧 ABI 兼容分支。

首版使用立即绑定和固定的启动库集合。主程序可以来自启动模块或磁盘，系统库从启动集合解析。dlopen/dlclose 和动态 TLS 的后续设计见[运行时动态装载 ADR](USERSPACE_DLOPEN_ADR.md)。lazy binding、环境变量库搜索、IFUNC、text relocation、跨库 unwind、vfork 和热替换留待单独设计。servicekit 和 Tokio 可以静态链接，Rust std 优先动态化。Rust 原生 dylib 与固定工具链作为同一次发布交付。

启动库索引记录映像身份和别名，访问沿用 ServiceDirectory 权限。真实根挂载、磁盘工作器和设备授权仍按现有启动 ADR 执行。扩展应用 TLS 时，公共 TCB ABI 的变更须同步公共头、Rust fork、mlibc 和布局测试。

### 2.1 总体架构

```text
GRUB / Multiboot2
  kernel + ld-naos + 早期服务目标 + boot-published modules
                   |
内核：验证 ET_DYN 目标 -> 选择 ld-naos 模块 -> 建立 ProcessStart
      建立进程/线程、capability、IPC、VM/MemoryObject
                   |
ld-naos：自重定位 -> loader GD TLS / 私有 mimalloc
         -> 从 ProcessStart 取目标 -> 检查 PT_INTERP
         -> 映射/重定位/初始化 -> image_enter
                   |
目标程序：C/mlibc 或 Rust/std；驻留 loader 管理 dlopen 与动态 TLS
```

多进程共享同一 ld-naos/共享库的只读物理页；每个进程拥有自己的 loader 可变状态。加载来源与服务启动顺序是两回事，加载库不意味着启动服务。

早期模块的角色及受限 ServiceDirectory 由内核认可的启动配置决定，不由 loader 文件名、初始 RIP、用户可写 flags 或清单中的自报身份决定。库清单不授予设备/服务 authority。

### 2.2 内核与 loader 的 ABI

本节记录交接契约。当前 v1 的字段及上限以 [C ABI](../naos/include/naos/abi.h) 和 [Rust 解析器](../naos/src/usr/rust/naos-sys/src/process_start.rs) 为准。后续字段分配随对应机制一起交付。

#### 2.2.1 spawn/exec 输入与事务

- spawn/exec 输入包含目标 MemoryObject、argv/env、诊断名称、namespace 与显式继承资源；调用方不提交解释器对象。
- 内核依据已验证的 `ET_DYN` 目标和启动策略选择唯一 Multiboot2 `ld-naos` 映像。内核不读取目标的 `PT_INTERP`；loader 检查目标声明为 `/bin/ld-naos`。
- 所有用户输入在提交前有界复制；子进程的 handle 必须重新安装，不能直接复制父进程的数字。
- capability 安装复用既有资源传递/权限衰减核心，不另写一套 transfer 状态机。
- 地址空间、参数和资源全部准备完成前，子进程不得执行；deferred start 保持等价保证。
- 准备失败回收未启动映像与临时资源；不能提前消费调用者输入。exec 提交后源引用的消费和关闭规则必须唯一。
- 旧 bootstrap 中兼有的 console rebind 等非领取功能不能误删：迁移到正常进程资源上下文接口，并纳入 fork/重定向测试，不保留为隐藏的 bootstrap 兼容分支。

#### 2.2.2 ProcessStart

内核、ld-naos 和语言 runtime 使用同一份现行布局并一起重编译。布局变更直接替换旧定义，解析器只接受现行版本。

内核在新映像中构造只读、版本化记录及有界参数数据；以当前进程本地 handles 表达权限。逻辑内容：

| 类别 | 内容 |
|---|---|
| 布局 | struct_size、ABI 代数、已定义 flags、总长度及 offset/count 的合法范围 |
| 映像输入 | 目标 MemoryObject、可选 pager、诊断身份 |
| 参数 | 内核复制的 argv/env 与诊断名称；不能保留父地址空间指针 |
| 通用初始资源 | ServiceDirectory、可选 root/cwd Directory、stdio，以及显式继承资源 |
| 运行环境 | 页大小、loader 实际映射信息、有效启动策略 |

stdio 别名必须保留；初始 root/cwd 与内核权威路径上下文一致。服务专属设备、块租约等不能加入该契约，应通过 ServiceDirectory 获得。

POSIX fd 表属于 mlibc：大于 2 的 fd、共享 open-description、CLOEXEC 等由用户态序列化/恢复到有界继承描述中，内核只验证所传 capability 与不透明数据边界，不实现 POSIX fd 表。native/Rust 消费者不被迫采用 POSIX 编号。

ProcessStart 是**本映像的启动快照**，不是当前 fd/cwd 的权威来源。启动后关闭、重定向、chdir 不回写该快照；下一次 exec 根据活跃状态创建新记录。startup-only 映像输入可在映射持有 backing 后关闭，runtime 不得重新使用其中的过期 handle。

#### 2.2.3 loader 初始入口

- x86-64：RIP 为 loader bias + e_entry，RSP 为对齐的临时栈，RDI 指向 ProcessStart，初始 FS.base 为零。
- ld-naos 为 ELF64 little-endian x86-64 ET_DYN，无 PT_INTERP、无 DT_NEEDED、无 text relocation。
- 内核只验证并映射 loader 的 PT_LOAD、零填 BSS、校验入口及完整范围、对齐和溢出；不读取目标的动态信息。
- early entry 不使用未重定位的全局指针、TLS、allocator 或构造函数。首版自身仅接受约定的相对重定位；RELR 是否启用在构建契约中决定。
- 内核传递的 loader 映射信息与 ELF 推导结果须一致；自重定位后才能进入常规 Rust 路径。

#### 2.2.4 最终 image_enter

提供窄的当前进程映像交接接口，安装最终 entry、SP、主线程栈范围、TP，以及采用 brk 时的初始堆边界。

- 仅在本 exec generation 的装载阶段使用，成功一次；装载阶段禁止创建额外用户线程。
- 内核验证用户地址、权限、范围及对齐，更新线程/地址空间 bookkeeping，成功不返回，失败返回 loader 供清理退出。
- entry 必须处于可执行映射，栈和 TP 必须满足已发布 ABI；堆不能覆盖 loader、目标或既有 VMA。
- 内核不解析 PHDR、不运行构造函数，也不把调用者 RIP 在 loader 内视为特权凭据。
- 这是最终上下文交接，不提供恢复已被 exec 替换的旧映像的能力。

#### 2.2.5 loader 到语言 runtime

目标入口使用普通 argc/argv/envp/auxv；PHDR/PHENT/PHNUM、ENTRY、EXECFN 描述目标，BASE 描述 loader。RANDOM 使用真实随机源；安全启动策略来自内核认可的上下文，不能由 env 自报。

loader 在交给目标程序前生成只读 runtime descriptor，并通过 `AT_NAOS_RUNTIME` 放入目标 auxv。descriptor 指向当前进程的 loader API、lifecycle API、exec generation 和 runtime set；ProcessStart 与这些进程内接口不是第二套资源领取协议。

loader 与语言 runtime 之间使用当前 **C ABI 函数表**，通过启动上下文引用，不依赖普通全局符号查找碰巧得到正确实现。表具有结构尺寸及明确的对象所有权/释放规则；组件随同一系统构建，不实现旧 ABI 协商或兼容。不得跨边界暴露 Rust 私有类型布局。ld-naos 的私有 mimalloc 不进入应用符号 scope。

mlibc 与 Rust CRT 必须采用已建立的资源/TLS，不二次消费 bootstrap、不重新分配 TCB。统一顺序为：映射与重定位 → 正式 TLS → libc/native runtime 最小初始化 → 按依赖顺序执行 ELF 初始化函数 → 应用代码。最小 runtime 初始化不得依赖用户构造函数，也不能提前调用用户回调。

ELF 初始化/析构调度由 loader 唯一负责；CRT 通过 runtime 函数表登记线程与析构，不重复遍历主程序 init/fini 数组。语言自身的清理、atexit 注册及 loader 析构调用在统一退出路径衔接；正常退出运行登记的析构，`_exit` 和异常终止由内核回收映像，不执行用户析构。

所有受支持的动态可执行 ELF 必须带唯一、NUL 结尾且有界的 PT_INTERP，工具链声明 `/bin/ld-naos`。内核按启动策略选择 Multiboot2 中的 `ld-naos`，不打开或解析目标 PT_INTERP；loader 在映射目标前确认该字段与 `/bin/ld-naos` 一致。解释器本身是无 PT_INTERP 的 ET_DYN shared object。静态 ELF 与 ET_EXEC 不受支持。

### 2.3 启动模块、库来源与 ServiceDirectory

内核在启动阶段把获准的 Multiboot2 modules 发布为只读 MemoryObject service，URI 为 `naos://service/boot/module/{token}`。该机制沿用 ServiceDirectory 授权和资源表，不新增 BootImageStore、专用 ProcessStart capability 或 loader 专属内核查询 ABI。`ld-naos` 是内核按启动策略选中的解释器映像；其他模块只对被授予对应 URI 的进程可见。

mlibc 的路径快照 callback 对 bare SONAME 查询对应的 boot module URI；含路径分隔符的名称通过当前 VFS namespace 打开并建立只读快照。每个根映像和 `DT_NEEDED` 依赖都重新执行来源授权，随后由 loader 检查 ELF、对象身份、依赖和重定位。seal 与只读 view 保证已授权内容稳定，不授予额外的路径或进程启动权限。

GRUB modules 与服务授权由构建配置和 ServiceDirectory manifest 一起声明。启动时缺少或重复的 `ld-naos` 必须失败；系统库只从授予该进程的模块 URI 解析，不能因 basename、SONAME 或缓存命中绕过授权。显式路径仍受 VFS 权限约束。库集合的切换与完整系统镜像发布一起完成，不允许 loader 自行回退到磁盘同名文件。

### 2.4 VM、共享与装载规则

1. 根据全部 PT_LOAD 和 p_align 预留完整 `ET_DYN` 映像范围，再在自身预留区内精确安装段；不支持固定地址 ET_EXEC。
2. 保留区、段间空洞、guard pages 和失败回滚有确定语义。不能把 hint 当精确地址，也不能意外覆盖已有 VMA。
3. Loader 通过只读 SHARED 映射解析 sealed target。加载后的整页、对齐、有完整文件 backing 且最终字节与源相同的 R/RX run 直接引用同一 MemoryObject 的物理页。不同 load bias 不影响这类共享。
4. 可写段、含修改的重定位页和部分文件页使用私有 backing。GOT、指针和 RELRO 修改仅写入私有页。单映像 linker 仍使用重定位工作区。
5. BSS 私有零填；正确处理文件尾和段末的部分页，不能泄漏相邻 module 字节。共享装载格式不允许为了零填修改全局代码页。
6. 重定位期间不允许 W+X；完成后应用最终权限与 RELRO。protect 不能绕过 capability/view、MMIO 及映射权限约束。
7. fork 保留 private/COW 与显式 shared 区别；映射持有 backing 引用，关闭源 handle 不使映像失效。
8. 产物通过 MemoryObject 映射填充。生产者使用 NaoIDL 的 `MemoryObject.seal` 冻结整对象，再发布只读 view。Loader-first 要求可直接共享的 sealed view，省去整文件快照。Pager 来源需要稳定版本语义方可接入该路径，目前可用于原有加载入口。

对相同来源同一段，两个进程必须证明只读 frame 共享；各自改写数据、分配堆或修改 TLS 不影响另一进程。仅比较 ELF 文件大小不算共享验收。

### 2.5 TLS、allocator 与语言运行时

#### 2.5.1 统一 TLS provider

继续采用 AMD64 Variant II 和明确的公共 TCB；每线程只有一个当前 TP。用户态 TLS provider 维护主程序静态 TLS、动态模块编号、DTV、线程初始化与退出。内核只安装当前 TP，不解释语言对象或 ELF TLS。

##### 单 TP、loader 动态 TLS（实现中）

应用主程序的 `PT_TLS` 保持静态 TLS，供现有 local-exec ABI 使用。驻留 loader 自身及其静态依赖的 TLS（包括 Rust std 的 `thread_local!` 和 loader 专用 mimalloc 的 `_mi_heap_default`）作为一个保留的内部动态 TLS 模块，由同一 provider 通过 `__tls_get_addr` 解析。loader 保持常驻时，应用调用 loader API、loader 回调应用、信号处理及析构期间都使用该线程唯一的 TP；不在调用边界切换 TLS 上下文。

ld-naos 在首次堆分配前读取目标 `PT_TLS` 的大小和对齐，安装主线程唯一的 TCB，并为自身的 GD TLS 建立独立映射。目标重定位完成后原位填充主程序静态 TLS。内核在 `image_enter` 时核对当前 TP 和映射，保留 FS.base。Rust runtime 直接采用该 TCB；mlibc 在原地址初始化自己的 TCB 扩展和 DTV，不再设置第二个 TP，也不依赖 `Loader::initObjects()` 回调。初始 TLS 区前保留 64 字节，供 mlibc 的静态 TLS 余量使用。之后新线程在进入用户代码前同时获得主程序静态 TLS 和所有已登记动态模块的 TLS block。线程退出时先在当前 TP 下运行 TLS 析构，再回收模块 block。信号、loader 回调和析构不切换 TP。

采用该方案后，永久存在的 `application_tcb` 第二状态、`_s_loader_tcb_set`、`allocate_secondary_tls`/`activate_secondary_tls`、主线程运行时回调和每次 loader API 调用的 TP trampoline 都不再需要。内核的线程状态只保留当前 TCB/TP；应用 local-exec 与 loader global-dynamic 通过静态主模块和动态 loader 模块共存。

Rust 工具链支持该模型：[shared target](../naos/src/usr/rust/targets/x86_64-unknown-naos-shared.json) 的 `"tls-model": "global-dynamic"` 由 rustc [映射为 LLVM `GeneralDynamic`](../naos/third_party/rust-naos/compiler/rustc_codegen_llvm/src/context.rs)，`-Z build-std` 用该 target 重建 loader 所需 std。该 shared target 同时用于 `ld-naos` 和普通 `.so`；普通动态可执行文件使用独立 PIE target。loader、Rust shared objects 和 loader 私有 mimalloc archive 使用 GD；普通应用与普通应用 mimalloc 保持 local-exec。mimalloc 内部符号保持隐藏，不进入进程导出集。

##### 产物与启动约束

[`ld-naos` TLS manager](../naos/src/usr/rust/ld-naos/src/runtime/tls.rs) 将 loader 保留为内部模块索引 1，普通 DSO 从索引 2 开始；provider 为现有线程和新线程准备所有活动模块的 TLS block。模块索引不与 ET_DYN 映射地址混用。实现不需要内核理解 loader TLS 模块；内核只保存并安装当前 TP。

不能只切换 Rust 和 mimalloc 的 TLS model：GNU ld 会把可执行文件中的 GD 引用放松成固定 TP 偏移。探针确认普通 PIE 及 `--no-relax` PIE 都不保留动态模块查询，而 shared ET_DYN 会保留 DTPMOD64/DTPOFF64。现在 `ld-naos` 以无 PT_INTERP 的 ET_DYN cdylib 构建，使用 `-shared` 保留 GD 序列，同时仍从自重定位入口启动。

[`start.S` 自重定位器](../naos/src/usr/rust/ld-naos/src/start.S) 在进入 Rust 前验证并应用 RELATIVE、DTPMOD64 和 DTPOFF64：内部 DTPMOD64 GOT 项写入模块索引 1，DTPOFF64 从 `STT_TLS` 符号取得模块偏移。早期 GD 访问可回退到 bootstrap block；正式 provider 登记完成后走动态模块 block。该 ET_DYN 产物具有入口点和 PT_TLS，不含 PT_INTERP。

loader 初期 TLS block 在普通 Rust 分配器可用前通过匿名映射建立。provider 完成内部模块登记后，容器分配和 loader mimalloc 均通过同一个 GD TLS provider 取得 `_mi_heap_default`；新线程的 TLS block 在进入用户代码前准备好。

loader 内部 TLS、loader-owned 初始 TCB、mlibc 在同一 TP 上登记线程以及 DLOPEN QEMU smoke 已通过。Rust std 和 mlibc 目前可静态链接进 `ET_DYN` 主程序；独立 shared libc/libm 与动态 Rust std 不属于本期交付。

#### 2.5.2 mimalloc

- loader 静态链接 PIC 私有 mimalloc，隐藏内部符号并以 global-dynamic TLS 访问 `_mi_heap_default`；self-relocation 与 bootstrap TLS 发布发生在普通堆分配前，随后 loader allocator 使用统一 TLS provider。
- 应用可静态使用 mimalloc，也可从启动集合动态使用；C 和 Rust 的应用分配接口应指向确定的 provider。
- loader 与应用 allocator 允许分别存在，但禁止跨实例 free/realloc；跨边界对象用 opaque handle 与配套释放接口。
- Rust 配额 allocator 仍是策略层，不能在换 provider 时丢失配额记账。
- PIC、导出集、TLS、线程退出、fork、超大对齐及内存归还都要测试。现有无 libc 兼容 shim 不能把伪 stdio/errno 等全局符号泄漏到应用 scope。

#### 2.5.3 mlibc 与 Rust std

mlibc 与新 CRT 可静态链接进动态 `ET_DYN` 主程序，NaOS 的 dlfcn 和 link.h 入口转发给驻留 loader，不启动第二套 mlibc rtld。shared libc/libm 不在本期范围内。

Rust 使用仓库固定的工具链 fork 构建 NaOS std，目前静态链接到 `ET_DYN` 主程序。独立 std dylib 不在本期范围内。std 所需 `__naos_runtime_*`、allocator/compiler runtime 符号有唯一提供方；禁止重复应用 runtime、日志注册或互不协调的 TLS/allocator 实例。

Rust 原生 dylib 的所有类型布局和编译器依赖受同一构建集合约束；跨语言使用 C ABI。servicekit 动态化为可选后续工作，不阻塞核心架构的交付。

### 2.6 fork、exec 与失败语义

- fork 继承当前映像、模块表、已完成初始化、当前线程 TLS 与私有 COW 状态；不重新执行 ld-naos、构造函数或 ProcessStart 初始化。
- 首版支持单线程 fork；动态程序必须覆盖 fork 后重定向、exec、_exit。多线程 fork 作为独立后续增强，子进程到 exec 前遵守异步信号安全限制。
- loader/allocator/mlibc/native IPC adapter 提供 prepare/parent/child 协调，锁顺序固定；修正 TID、线程登记及被排除资源的缓存，不能继承无人可解锁的锁。
- 可继承 handle 在子进程保持相同数值和不增加的权限；线程绑定、一次性 responder/invocation 等按明确策略排除。Directory/Terminal 的既有 rebind 语义须逐项审查。
- 正在使用的 IPC scratch、共享缓冲和 reply ownership 不能成为子进程可重复提交的调用；资源过滤与用户态缓存失效必须一致。
- ProcessStart 只是 fork 继承的历史启动记录；下一次 exec 使用当前资源状态，而不是恢复启动快照。
- exec 提交前的输入/映射/资源错误返回旧程序；提交后 ELF 损坏、缺库、缺符号等由 loader 报错并退出新映像。不提供透明回滚。
- 初始失败诊断至少包括目标、依赖 key、阶段、错误码；用户态 smoke 按仓库要求同时发送 native log 和 stdout。早期服务失败不得自动格式化/修复根盘或切到隐藏的静态回退。

#### 2.6.1 结构化映像装载结果

spawn 成功只表示内核创建了进程，不等于目标 ELF 已准备完成。通过 Process 的授权查询/通知路径提供本 exec generation 的结构化装载状态，不要求父进程解析日志。

- 状态区分 loading、image_ready、load_failed；错误数据包含有界的目标/依赖标识、阶段和错误码。具体协议字段和通知方式随实现冻结。
- image_enter 成功时内核记录 image_ready，含义仅为映像和最终用户上下文已准备；不代表用户构造函数成功，更不代表服务已发布或可以接收业务请求。
- loader 的装载失败报告仅允许在相应装载阶段提交，不能倒退或覆写已终结结果；未报告即退出时仍能识别装载中止，不能永久停留在 loading。
- 状态查询受 Process inspect/wait 等明确权限约束，不通过诊断字段授予身份或其他权限。上层可以等待装载结果，但不改变 native spawn 的基本创建语义。
- runtime 初始化或构造函数在交接后的失败属于新映像运行失败，通过退出与诊断报告；该状态机制不提供 exec 回滚，也不替代普通进程退出等待或服务 readiness 协议。

### 2.7 调试、可观测性与发布产物

所有程序、ld-naos、共享库由同一次链接生成运行 ELF 与独立 debug 产物；启用 Build ID。生产 module 去除 DWARF/非必要静态符号，但保留动态符号、字符串、重定位、TLS、初始化表、Build ID，以及运行期需要的 unwind 信息。

- host 按 Build ID 保存 debug 文件及发布清单，可附加 gnu_debuglink；不把 debug 文件列入生产 GRUB modules。
- 构建校验 strip 前后 Build ID、依赖和必要结构一致。首次引导必须使用处理后的运行产物，不只测试未 strip ELF。
- loader 模块表记录名称、Build ID、load bias、PT_LOAD 运行范围及主程序身份；关闭源 handle 后调试元数据仍有效。
- 崩溃符号化使用 `ELF address = runtime address - load_bias`，不能把首个映射地址无条件当 bias。
- 首版提供机器可读模块记录与 host 符号化入口；标准 r_debug/link_map、装载 rendezvous 和 GDB 自动共享库发现为后续增强，不与“已分离符号”等同。
- 不同进程的同一库代码页可共享，但模块可变状态、进程身份和映射记录不能跨进程混用。

## 3. 后果与取舍

- 核心启动路径可以统一，依赖解析和语言运行时扩展集中在用户态。内核仍需维护 loader 的 ELF64 头和 PT_LOAD 校验、页范围和权限计算、ET_DYN load bias、BSS、初始栈和映像交接。
- 系统库的一致版本和只读页可被多个进程复用。每个进程仍有独立的 GOT、可写数据、堆和 TLS。启动集合驻留物理内存，实际收益以代码页共享、私有页、模块大小和启动耗时测量。
- 构建和发布需要生成同一集合的依赖闭包、启动清单和 debug 产物。更新必须先准备并验证完整新集合，再切换启动配置。
- 选用进程内 loader，便于以进程自己的资源和 TLS 完成交接。内核动态链接器会把依赖和语言策略带回内核。独立链接守护进程则会扩大跨进程映像操作和资源交接的范围。复用 mlibc 的完整 rtld 会增加第二套运行时装载状态。

## 4. 当前实现与验证

| 领域 | 当前实现 |
| --- | --- |
| Rust target | 保留普通动态可执行文件 `x86_64-unknown-naos.json` 与共享对象 `x86_64-unknown-naos-shared.json` 两份配置。`ld-naos` 与其他 `.so` 共用后者；没有 loader 专用重复 JSON。链接驱动使用 GCC，不链接 C++ runtime。 |
| 启动与交接 | 内核要求可执行映像为 `ET_DYN`，自动选择 Multiboot2 `ld-naos` 并将目标置于 ProcessStart。内核不解析 `PT_INTERP`；loader 要求目标 `PT_INTERP` 唯一且为 `/bin/ld-naos`。早期 vfsd 也通过 Multiboot2 目标映像和同一 loader 路径启动。 |
| Loader 与 VM | loader 为无 interpreter 的 ET_DYN shared object，从自重定位入口启动，初始化 loader GD TLS 和 PIC mimalloc。`elf_loader = 0.19.1` 负责 DSO 解析、依赖链接、符号解析、重定位及初始化/析构调度。NaOS 适配提供授权快照、地址预留、分段映射、动态 TLS 与运行时导出；整个过程 W^X，并应用 RELRO。 |
| 驻留 runtime | C/C++ mlibc 和 Rust Native 通过同一进程内 API 操作 loader 的单一模块表。支持立即绑定、本地作用域、有限 `DT_NEEDED` 依赖、构造析构、地址查询、PHDR 快照、TLS 析构引用、fork/exec 生命周期及失败回滚。主程序和插件均为 ET_DYN；不提供 ET_EXEC 或旧静态程序兼容。 |
| TLS | 每线程只有一个 TP。主程序使用静态 TLS；loader 与普通 Rust `.so` 使用 GD；运行时 DSO 的 TLS 由同一 provider 分配、按线程访问和析构。loader 内部模块占索引 1，普通 DSO 从索引 2 开始。 |
| 库来源 | Multiboot2 modules 作为只读 MemoryObject 发布到 `naos://service/boot/module/{token}`。bare SONAME 经 ServiceDirectory 精确查询，显式路径经进程 VFS 快照。缓存命中仍重新验证来源。 |

已完成的验证：

- `cargo test --locked --workspace` 通过。
- `cmake --build build-debug -j2` 全量构建通过；`rust_native_elf_contract_test` 检查 Rust 主程序为 `ET_DYN` 且 interpreter 为 `/bin/ld-naos`。
- `python3 tests/dlopen_smoke.py --build-dir build-debug --timeout 45` 通过，覆盖 C/C++ 与 Rust 调用、动态 TLS、析构、信号、fork/exec 和进程退出。
- `python3 tests/dlopen_smoke.py --build-dir build-debug --timeout 45 --check-sharing` 通过，验证跨进程只读代码/数据页共享及可写页隔离。
- `cmake --build build-debug --target dlopen_fault_loader -j2` 与 `python3 tests/dlopen_smoke.py --build-dir build-debug --timeout 45 --inject-failures` 通过，验证装载阶段故障、回滚与释放重试。

本期不提供 `ET_EXEC`、静态旧程序或旧 ABI 兼容。lazy binding、独立命名空间、`RTLD_GLOBAL`、符号版本、IFUNC、动态 Rust std 和 shared mlibc libc/libm 也不在本期范围内。BPF 探针和辅助线程的生命周期由 BPF ADR 负责；它们不能扩展 loader 的通用接口。

Linux 的 `LD_LIBRARY_PATH` 是进程级搜索路径覆盖项；系统默认目录则由动态链接器配置和缓存决定，环境变量本身不是系统默认目录配置。本期 NaOS resolver 用 ServiceDirectory 作为 bare SONAME 的系统库查找范围，`LD_LIBRARY_PATH` 搜索仍未实现；以后若加入，只能扩展候选路径，不能替代 VFS 权限或系统模块授权。
