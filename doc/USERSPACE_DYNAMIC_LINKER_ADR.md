# ADR：独立用户态 ld-naos 与 Multiboot 共享库集合

- 状态：架构方向已确定，实施中。当前验证范围见 §4。
- 日期：2026-11-26，2026-12-01 转为 ADR
- 范围：NaOS x86-64、Multiboot2、进程启动 ABI、VM、Rust/C 用户态、构建部署与调试
- 相关文档：[总体架构](ARCHITECTURE.md)、[启动 ADR](INITRAMFS_BOOT_ADR.md)、[对象 ABI](OBJECT_CALL_ADR.md)、[用户态文件系统](USERSPACE_FILESYSTEM_ADR.md)、[TLS ABI](RUST_NATIVE_TLS_ADR.md)、[MemoryObject 共享](MEMORY_OBJECT_SHARING_ADR.md)、[MemoryObject seal](MEMORY_OBJECT_SEAL_PLAN.md)

## 1. 背景

内核目前仍负责早期静态服务、默认 spawn 和 exec 的目标 ELF 映射。动态依赖、符号、TLS 和 ELF 初始化函数需要由用户态语言运行时和 loader 协调。早期服务需要在磁盘系统根挂载前取得同一版本的系统库。现有启动链已经支持 Multiboot 模块和 ServiceDirectory，因此可以沿用内核的映像保存和 capability 分发机制。

内核继续管理地址空间、线程和初始资源。ELF 动态装载在目标进程内完成，可直接使用该进程的 VM 和运行时状态。固定启动集合让早期服务无需磁盘库搜索，并给 libc、Rust std 和应用 allocator 一个共同的发布边界。

## 2. 决策

以自包含的 `ld-naos` 作为最终统一的用户态装载入口。内核验证并映射由本次 Multiboot 启动登记的 loader，安装初始 capability 和 ProcessStart，随后由 loader 验证目标、加载依赖、重定位、建立 TLS 和入口栈。普通调用者不能选择替代 loader。早期服务、普通 spawn 和 exec 逐步迁到同一路径。旧 bootstrap 与 CRT 兼容分支随迁移退出，ABI 变更要求全量重编译。

首版使用立即绑定和固定的启动库集合。主程序可以来自启动模块或磁盘，系统库从启动集合解析。dlopen/dlclose、动态 TLS、lazy binding、环境变量库搜索、IFUNC、text relocation、跨库 unwind、vfork 和热替换留待单独设计。servicekit 和 Tokio 可以静态链接，Rust std 优先动态化。Rust 原生 dylib 与固定工具链作为同一次发布交付。

启动库索引记录映像身份和别名，访问沿用 ServiceDirectory 权限。真实根挂载、磁盘工作器和设备授权仍按现有启动 ADR 执行。扩展应用 TLS 时，公共 TCB ABI 的变更须同步公共头、Rust fork、mlibc 和布局测试。

### 2.1 总体架构

```text
GRUB / Multiboot2
  kernel + ld-naos + 早期服务映像 + 系统共享库 + 生成的身份清单
                   |
内核：受限 loader 映射、进程/线程、capability、IPC、VM/MemoryObject
  |-- 将启动映像集合发布到 ServiceDirectory
  |-- 建立 ProcessStart 与子进程本地初始 handles
  `-- 进入该进程中的 ld-naos
                   |
ld-naos：自重定位 -> early TLS/私有 mimalloc -> 解析目标与依赖
         -> 映射/重定位 -> 最终 TLS/入口栈 -> image_enter
                   |
目标程序：C/mlibc 或 Rust/std；loader 常驻以管理模块和 TLS
```

多进程共享同一 ld-naos/共享库的只读物理页；每个进程拥有自己的 loader 可变状态。加载来源与服务启动顺序是两回事，加载库不意味着启动服务。

早期模块的角色及受限 ServiceDirectory 由内核认可的启动配置决定，不由 loader 文件名、初始 RIP、用户可写 flags 或清单中的自报身份决定。库清单不授予设备/服务 authority。

### 2.2 内核与 loader 的 ABI

本节记录交接契约。当前 v1 的字段及上限以 [C ABI](../naos/include/naos/abi.h) 和 [Rust 解析器](../naos/src/usr/rust/naos-sys/src/process_start.rs) 为准。后续字段分配随对应机制一起交付。

#### 2.2.1 spawn/exec 输入与事务

- 提交目标 MemoryObject、可选 pager、argv/env、诊断名称、namespace 与显式继承资源。
- 内核选择本次启动登记的 ld-naos；目标路径只作诊断，不成为内核路径查找入口。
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

- x86-64：RIP 为 loader bias + e_entry，RSP 为对齐的临时栈，RDI 指向 ProcessStart，FS.base 初始为零。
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

拟新增的 NaOS auxv 扩展引用同一个 ProcessStart，并引用版本化进程内 runtime 描述：TLS provider 状态、loader API、模块注册与初始化职责。它不是另一份 bootstrap 资源领取协议。

loader 与语言 runtime 之间使用版本化 **C ABI 函数表**，通过启动上下文引用，不依赖普通全局符号查找碰巧得到正确实现。表具有尺寸、版本及明确的对象所有权/释放规则；不得跨边界暴露 Rust 私有类型布局。ld-naos 的私有 mimalloc 不进入应用符号 scope。

mlibc 与 Rust CRT 必须采用已建立的资源/TLS，不二次消费 bootstrap、不重新分配 TCB。统一顺序为：映射与重定位 → 正式 TLS → libc/native runtime 最小初始化 → 按依赖顺序执行 ELF 初始化函数 → 应用代码。最小 runtime 初始化不得依赖用户构造函数，也不能提前调用用户回调。

ELF 初始化/析构调度由 loader 唯一负责；CRT 通过约定的 runtime 入口/函数表完成握手并委托，不重复遍历主程序 init/fini 数组。语言自身的清理、atexit 注册及 loader 析构调用在统一退出路径衔接；正常退出、_exit 和装载失败分别定义行为。发布 runtime 契约前确定 trampoline、函数表及退出顺序，并覆盖依赖环、恰好一次初始化和失败路径。

目标 ELF 的 PT_INTERP 不触发第二个解释器：首版工具链统一生成声明 ld-naos 的动态程序；loader 验证允许的解释器标识，拒绝其他解释器请求。静态目标可以无 PT_INTERP。该字段不授权内核按路径打开文件。

### 2.3 BootImageStore 与封闭共享库集合

#### 2.3.1 发布与能力边界

拟通过 `naos://kernel/boot/images` 发布内核持有的只读启动映像集合；这是待定义的资源接口，不是已有 URI。通过 NaoIDL 定义 lookup 和必要的 inspect 元数据，返回当前进程获准使用的只读 MemoryObject。

- 第一个用户进程运行前，该资源必须已在其获准的 ServiceDirectory 中可发现。
- loader 使用不依赖完整 libc/std、构造函数或应用 runtime 的 native IPC adapter 查询该资源；所需线程状态由自身 early path 提供，不能因 store 查询再次引入运行时启动循环。
- 不给 ProcessStart 增加专用 boot-store capability kind；不把受限目录扩大成全局管理目录。
- lookup 按受限逻辑 key 精确匹配，不处理路径、cwd、挂载、磁盘访问或 ELF 依赖。
- 服务可执行映像的原有启动授权不得因库集合的可读性而扩大；能读库不等于能以某服务身份启动。
- 缺失/重复 loader、非法模块范围、清单冲突须显式失败；无旧加载器静默回退。

#### 2.3.2 构建清单与一致性

构建产物至少绑定逻辑 image key、module 标识、ELF Build ID、架构、ABI/工具链集合 ID、明确别名及文件摘要。摘要用于一致性检查；在没有可信启动链时，不声称它提供抗篡改认证。

host 工具解析实际产物的依赖闭包，生成 GRUB module 列表与索引；内核只验证有界清单结构与 module 对应关系，运行期 ELF 身份/依赖仍由 loader 校验。不得手工维护两份不断漂移的库列表。

- DT_NEEDED 名称、SONAME、Rust 带 hash 的库名必须有确定映射。
- 同一启动集合禁止歧义和不受控版本替换；Rust 编译器、std、runtime hooks 作为统一发布单元。
- 系统库 lookup 只使用本次启动集合，不按 env 或磁盘同名文件回退。
- 映像保持不可变；模块的物理页/对象引用在仍被映射或查询使用时不得回收。
- root-ready 后主程序可来自磁盘，系统共享依赖仍来自启动集合；更新系统库需要部署一致产物并重启，首版不热替换。
- 以“一次构建、一套集合、一次启动固定”发布。先准备并验证完整新集合，再通过明确的提交点切换所选启动配置；不能逐文件覆盖当前集合后声称更新完成。具体 staging 和切换机制待定，断电原子更新需要独立验证。
- 对明确声明集合 ID 的程序，在执行用户代码前验证兼容性；首版系统程序绑定本次发布集合，不匹配即报错，不静默切换到其他版本或磁盘库。

### 2.4 VM、共享与装载规则

1. 根据全部 PT_LOAD 和 p_align 预留完整映像范围，再在自身预留区内精确安装段；ET_EXEC 固定地址冲突必须失败。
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

继续采用 AMD64 Variant II 和明确的公共 TCB；每进程只有一个应用 TLS 管理者，维护启动模块编号、布局、DTV、线程初始化与退出。内核只安装 TP，不解释语言对象或 ELF TLS。

loader 自身与应用的 TLS layout 必须分别成立。现有应用 ABI 使用 local-exec，mimalloc 也有每线程 `_mi_heap_default`。loader 若在交接后仍提供 API，必须明确这些代码能访问的 TP 及 allocator。候选是保持独立的 loader TP/TCB 与应用 TP/TCB，通过汇编 trampoline 在调用边界保存、切换和恢复 TP。内核只安装不透明 FS base。该候选须验证独立 ELF 的实际 offsets、NaOS allocator、嵌套调用和回调、新线程以及 fork/exit 的生命周期。

Host 原型在同一 ELF 中复制 PT_TLS 模板，切换两个 TP 并验证变量隔离。Pinned mimalloc 的非 PIC archive 曾因 `R_X86_64_32` 无法链接 ET_DYN。PIE 变体可运行 TLS 字段探针，覆盖真实 `_mi_heap_default` 的访问。该探针没有执行 allocator 或 NaOS ABI。现有 loader 自身 TLS 和私有 PIC mimalloc 已随 loader-first 在 NaOS 运行，应用 TLS 与交接后的双上下文仍待验证。

静态主程序也走新 CRT；新线程在第一条用户指令前拿到完整 TLS。首版只支持启动时确定的模块集合，不因此承诺 dlopen TLS。

#### 2.5.2 mimalloc

- loader 静态链接私有 mimalloc，隐藏内部符号；self-relocation/最初 TP 准备不用堆，此后不强制另造 bootstrap allocator。
- 应用可静态使用 mimalloc，也可从启动集合动态使用；C 和 Rust 的应用分配接口应指向确定的 provider。
- loader 与应用 allocator 允许分别存在，但禁止跨实例 free/realloc；跨边界对象用 opaque handle 与配套释放接口。
- Rust 配额 allocator 仍是策略层，不能在换 provider 时丢失配额记账。
- PIC、导出集、TLS、线程退出、fork、超大对齐及内存归还都要测试。现有无 libc 兼容 shim 不能把伪 stdio/errno 等全局符号泄漏到应用 scope。

#### 2.5.3 mlibc 与 Rust std

mlibc 生成 shared libc/libm 与新 CRT，但不再启动第二套 mlibc rtld。梳理所有私有 rtld 依赖，定义 TLS、模块查询、线程生命周期、初始化/析构及未来 dl API 的进程内契约。首版不支持的接口明确返回不支持，不输出伪成功。

Rust 使用仓库固定的工具链 fork 构建 std dylib；prefer-dynamic 不是完成标准，必须检查实际 ELF 依赖及导出。std 所需 `__naos_runtime_*`、allocator/compiler runtime 符号有唯一提供方；初期可由应用导出静态 runtime hooks，无须强制再拆 runtime.so。禁止重复应用 runtime、日志注册或互不协调的 TLS/allocator 实例。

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

## 4. 当前实现与验收

| 领域 | 当前实现 |
| --- | --- |
| Loader 与 VM | BIOS 和 ISO 包含独立 Multiboot `ld-naos`。静态 PIE 自重定位并初始化 loader 私有 TLS 和 PIC mimalloc。内核直接调用唯一的 ELF 映射器。VM 提供持 token 的地址预留、精确段映射、释放和整 VMA 收缩权限。ELF core 固定 `elf_loader = 0.19.1`，实际 NaOS 单映像路径使用自己的受限规划、SysV hash 和 Rela 处理。 |
| 启动与交接 | 显式 `NA_PROCESS_SPAWN_LOADER_FIRST` 向子进程传入只读 ProcessStart v1 和 sealed 目标 view。旧 bootstrap 消息仍用于此阶段向内核交付初始资源。内核先安装资源，再执行 loader 的第一条用户指令。`image_enter` 校验主线程、装载代数、可执行入口及可写栈，成功只交接一次。 |
| 目标支持 | 受限自包含 ET_DYN，支持只读共享解析、按 backing 选择 R/RX 源页以及 RW/BSS 私有映射。当前拒绝 PT_INTERP、PT_TLS、PT_GNU_RELRO、DT_NEEDED、库搜索路径、初始化/析构表和不支持的重定位。独立命令模式与内核 loader-first 入口使用同一装载核心。 |
| 尚未接通 | 默认 spawn、exec 和早期静态服务继续走内核 ELF 目标映射。结构化装载结果已有 ABI 类型，尚无 Process 的查询/通知闭环。BootImageStore、跨对象依赖、应用 TLS 与新 CRT、动态 std/mlibc、全系统发布及双进程代码帧共享验收均待完成。 |

### 已记录的验证

- Linux `cargo test --locked --workspace`、NaOS Debug 全量构建和 ABI/ELF 测试已通过。Host TLS 原型可用 [自重定位探针](../tests/dynamic_linker/run_self_relocate.sh) 和 [mimalloc TLS 探针](../tests/dynamic_linker/run_mimalloc_tls_context.sh) 复查。
- BIOS 与 ISO 引导探针通过 argv/env、无效用户地址和参数超限检查。无效用户地址曾暴露 `usercopy` 恢复地址被优化到拷贝之前的问题。修复后，故障指令和恢复分支都位于同一汇编块，无效用户地址返回 `NA_STATUS_FAULT`。
- 使用剥离符号的 loader 运行过单映像 ET_DYN，运行 ELF 和独立 debug 文件 Build ID 一致。Loader-first 探针验证了参数、相对重定位、ProcessStart auxv、源 handle 关闭和交接重放拒绝。迁到 IDL seal 后，未 seal 源继续被拒绝，sealed 样本返回 `42`，系统启动 shell。
- QEMU `mobj-share` 验证了 seal 的权利、完整 view、可写映射冲突及旧别名写入拒绝。上述结果验证了受限 loader-first 启动，双进程的最终帧共享测量、应用 TLS 和完整发布另有验收项。

### 剩余迁移条件

| 顺序 | 退出条件 |
| --- | --- |
| 启动 ABI 与 loader | 明确 ProcessStart/继承资源、装载结果、runtime 函数表和失败语义。覆盖不同 bias、PT_LOAD 范围冲突和回滚、坏 ELF 与 W^X。静态 C/Rust、早期服务和默认 spawn/exec 统一交接后，内核可只保留 loader 映射器。 |
| BootImageStore 与 DSO | 生成模块索引和依赖闭包。在无文件系统条件下运行含多个 DSO 的 PIE，验证缺库、重复 key、版本检查、依赖顺序、符号 scope、BSS、重定位和 RELRO。用两个进程验证只读帧共享和可写数据隔离。 |
| TLS 与运行时 | 完成多模块 TLS、新线程首条指令 TP、对齐和 tbss、退出回收、交接后 loader allocator 及单线程 fork/exec。验证 std dylib 与应用 mimalloc 的 provider，迁移 mlibc shared libc/libm 和新 CRT，验证混合 C ABI 和单次初始化/析构。 |
| 系统发布 | 在未挂根时装载系统库，随后完成挂根、init、终端和 shell。用实际 ELF 检查动态依赖，用 Build ID 和不同 bias 验证符号化，并记录驻留模块、共享帧和启动耗时。验证完整集合发布、版本错配拒绝、资源继承和负向启动。 |

共享 Rust/协议改动先走 Linux workspace preflight，再用固定 NaOS 工具链和 QEMU 执行目标 smoke。变更 mlibc 时先执行 `ninja -C naos/libc/mlibc/build`，随后全量构建再打包。验收脚本走可选 `/etc/init.sh`，由测试 wrapper 判读 build-local 串口。每条 smoke 诊断同时走 native log 和 stdout。
