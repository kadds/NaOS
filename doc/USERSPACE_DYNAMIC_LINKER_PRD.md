# PRD：独立用户态 ld-naos 与 Multiboot 共享库集合

- 状态：设计草案；分阶段实施，尚未实现或验收
- 日期：2026-11-26
- 范围：NaOS x86-64、Multiboot2、进程启动 ABI、VM、Rust/C 用户态、构建部署与调试
- 兼容策略：允许 breaking change，全量重编译；不保留旧 bootstrap/CRT 双轨兼容
- 相关文档：[总体架构](<ARCHITECTURE.md>)、[启动 ADR](<INITRAMFS_BOOT_ADR.md>)、[对象 ABI](<OBJECT_CALL_ADR.md>)、[用户态文件系统](<USERSPACE_FILESYSTEM_ADR.md>)、[TLS ABI](<RUST_NATIVE_TLS_ADR.md>)、[内存共享](<MEMORY_OBJECT_SHARING_ADR.md>)

## 1. 产品目标与决策

建立唯一的用户态映像装载入口：内核只映射自包含的 ld-naos；目标 ELF 的解析、装载、依赖发现、符号解析、重定位和 TLS 初始化全部在目标进程中的 ld-naos 完成。

1. ld-naos 使用 Rust `no_std + alloc`，静态链接私有 mimalloc；以 PIC、无外部依赖的静态 PIE/ET_DYN 交付，通过自身早期入口完成自重定位。
2. ld-naos 自身作为 Multiboot2 module 提供。内核校验并保存其 backing，不按路径重新打开，也不允许普通 spawn 指定替代 loader。
3. libc、Rust std、应用 mimalloc 及选定的重要共享库直接由 Multiboot2 modules 交付，形成一次启动固定的系统库集合。
4. 所有早期服务也经 ld-naos 启动；最终必须迁移到依赖启动共享库的动态版本，不要求先启动文件系统。
5. **只读代码页共享，可写数据、重定位产生的私有页、堆和 TLS 按进程隔离。此项是硬验收要求。**
6. 将一次性 bootstrap 领取流程替换为统一 ProcessStart；保留初始 capability 授权，不保留特殊领取 syscall/channel。
7. fork 复制现有映像并从返回点继续，不重新运行 loader；exec 创建新映像，重新进入 loader。
8. 所有运行 ELF 生成 Build ID 与独立 debug 产物。DWARF 不进入生产启动模块；loader 保留可符号化的模块加载记录。
9. Rust std 动态化优先于 servicekit 动态化。Rust 原生 dylib 与工具链作为同一发布集合，不承诺跨编译器 ABI 兼容。

### 1.1 与已有设计的关系

本 PRD 是后续演进，不把历史设计描述为当前已实现能力。它有意替代启动 PRD 中“不更换进程加载 ABI”和“不新增通用映像清单”的局部非目标：新增的是只读映像身份清单，不是路径树、归档或内核文件系统。其余磁盘系统根、服务授权、真实根挂载及正常启动不格式化媒体的约束保持不变。

本 PRD 扩展 TLS ADR 的单静态模块范围；公共 TCB 前缀不能被无意破坏。任何必要的 ABI 变更必须显式修订公共头、Rust fork、mlibc 与 layout tests，不要求维持旧二进制兼容。

## 2. 非目标与首版边界

- 不做跨进程链接守护服务，不把 loader 变成服务管理器。
- 不在内核实现 ELF 符号、库搜索路径、SONAME 依赖解析或构造函数调用。
- 不实现内核 VFS、module 到文件路径映射或 initramfs；不更改磁盘挂载职责。
- 首版立即绑定；不启用 lazy binding、LD_PRELOAD、LD_LIBRARY_PATH 或系统库磁盘回退。
- 首版不提供运行中 dlopen/dlclose、新增 TLS 模块、跨库异常展开、IFUNC、text relocation、vfork 或在线系统库替换。
- 系统库来自封闭启动集合；主程序仍可来自 boot module 或挂载后的文件系统。
- servicekit/Tokio 可继续静态链接。后续是否动态化由实际体积、共享页和启动性能决定。
- 不把 Rust crate、泛型或每一个工具函数强制拆成共享库。

## 3. 当前实现基线与缺口

| 现状 | 本项目需要的变化 |
|---|---|
| [内核 ELF loader](<../naos/src/kernel/task/binary_handle/elf.cc>) 以目标程序为对象，固定链接地址，解释器基址为零 | 收缩为受限 ld-naos 映射器，支持 load bias；移除普通目标解析路径 |
| [进程 ABI](<../naos/include/naos/abi.h>) 已接受 MemoryObject 与可选 pager | 保留映像授权边界，重新定义 ProcessStart 与最终映像交接 |
| [bootstrap](<../naos/src/kernel/syscall/channel.cc>) 有一次性消费与不同启动分支 | 资源在第一条用户指令前安装，取消领取协议 |
| [VM ABI](<../naos/include/naos/abi.h>) 有 map/unmap/commit | 补地址预留、精确安装、protect、权限边界与一致失败语义 |
| [Rust target](<../naos/src/usr/rust/targets/x86_64-unknown-naos.json>) 禁用动态链接/PIE，并关闭 Build ID | 分开配置 loader、静态应用和动态应用的产物契约 |
| [mlibc 构建](<../naos/libc/CMakeLists.txt>) 仅导入静态库及 CRT | 构建 shared libc/libm 与新 CRT，适配独立 loader |
| [mimalloc 构建](<../naos/src/usr/rust/CMakeLists.txt>) 使用静态、非 PIC、local-exec TLS | 私有 loader 变体及应用 PIC/shared 变体分别审计 |
| [Rust std allocator](<../naos/third_party/rust-naos/library/std/src/sys/alloc/naos.rs>) 调用 native runtime hooks | 规定动态符号提供方，避免重复 allocator/runtime |
| [fork](<../naos/src/kernel/task.cc>) 已复制资源与调用线程 TCB | 加入 loader/runtime 协调及明确资源继承策略 |

本表不代表只调整编译选项即可交付；各阶段必须运行真实 ELF 和目标平台测试。

## 4. 总体架构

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

## 5. 内核与 loader 的 ABI

本节规定语义，不分配最终 syscall number、字段编号或 enum 空位。Phase 0 冻结完整布局、上限、错误码、所有权和状态机后，统一修改 ABI 与生成接口。

### 5.1 spawn/exec 输入与事务

- 提交目标 MemoryObject、可选 pager、argv/env、诊断名称、namespace 与显式继承资源。
- 内核选择本次启动登记的 ld-naos；目标路径只作诊断，不成为内核路径查找入口。
- 所有用户输入在提交前有界复制；子进程的 handle 必须重新安装，不能直接复制父进程的数字。
- capability 安装复用既有资源传递/权限衰减核心，不另写一套 transfer 状态机。
- 地址空间、参数和资源全部准备完成前，子进程不得执行；deferred start 保持等价保证。
- 准备失败回收未启动映像与临时资源；不能提前消费调用者输入。exec 提交后源引用的消费和关闭规则必须唯一。
- 旧 bootstrap 中兼有的 console rebind 等非领取功能不能误删：迁移到正常进程资源上下文接口，并纳入 fork/重定向测试，不保留为隐藏的 bootstrap 兼容分支。

### 5.2 ProcessStart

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

### 5.3 loader 初始入口

- x86-64：RIP 为 loader bias + e_entry，RSP 为对齐的临时栈，RDI 指向 ProcessStart，FS.base 初始为零。
- ld-naos 为 ELF64 little-endian x86-64 ET_DYN，无 PT_INTERP、无 DT_NEEDED、无 text relocation。
- 内核只验证并映射 loader 的 PT_LOAD、零填 BSS、校验入口及完整范围、对齐和溢出；不读取目标的动态信息。
- early entry 不使用未重定位的全局指针、TLS、allocator 或构造函数。首版自身仅接受约定的相对重定位；RELR 是否启用在构建契约中决定。
- 内核传递的 loader 映射信息与 ELF 推导结果须一致；自重定位后才能进入常规 Rust 路径。

### 5.4 最终 image_enter

提供窄的当前进程映像交接接口，安装最终 entry、SP、主线程栈范围、TP，以及采用 brk 时的初始堆边界。

- 仅在本 exec generation 的装载阶段使用，成功一次；装载阶段禁止创建额外用户线程。
- 内核验证用户地址、权限、范围及对齐，更新线程/地址空间 bookkeeping，成功不返回，失败返回 loader 供清理退出。
- entry 必须处于可执行映射，栈和 TP 必须满足已发布 ABI；堆不能覆盖 loader、目标或既有 VMA。
- 内核不解析 PHDR、不运行构造函数，也不把调用者 RIP 在 loader 内视为特权凭据。
- 这是最终上下文交接，不提供恢复已被 exec 替换的旧映像的能力。

### 5.5 loader 到语言 runtime

目标入口使用普通 argc/argv/envp/auxv；PHDR/PHENT/PHNUM、ENTRY、EXECFN 描述目标，BASE 描述 loader。RANDOM 使用真实随机源；安全启动策略来自内核认可的上下文，不能由 env 自报。

拟新增的 NaOS auxv 扩展引用同一个 ProcessStart，并引用版本化进程内 runtime 描述：TLS provider 状态、loader API、模块注册与初始化职责。它不是另一份 bootstrap 资源领取协议。

loader 与语言 runtime 之间使用版本化 **C ABI 函数表**，通过启动上下文引用，不依赖普通全局符号查找碰巧得到正确实现。表具有尺寸、版本及明确的对象所有权/释放规则；不得跨边界暴露 Rust 私有类型布局。ld-naos 的私有 mimalloc 不进入应用符号 scope。

mlibc 与 Rust CRT 必须采用已建立的资源/TLS，不二次消费 bootstrap、不重新分配 TCB。统一顺序为：映射与重定位 → 正式 TLS → libc/native runtime 最小初始化 → 按依赖顺序执行 ELF 初始化函数 → 应用代码。最小 runtime 初始化不得依赖用户构造函数，也不能提前调用用户回调。

ELF 初始化/析构调度由 loader 唯一负责；CRT 通过约定的 runtime 入口/函数表完成握手并委托，不重复遍历主程序 init/fini 数组。语言自身的清理、atexit 注册及 loader 析构调用在统一退出路径衔接；正常退出、_exit 和装载失败分别定义行为。Phase 0 冻结具体 trampoline、函数表及退出顺序，并覆盖依赖环、初始化恰好一次和失败路径。

目标 ELF 的 PT_INTERP 不触发第二个解释器：首版工具链统一生成声明 ld-naos 的动态程序；loader 验证允许的解释器标识，拒绝其他解释器请求。静态目标可以无 PT_INTERP。该字段不授权内核按路径打开文件。

## 6. BootImageStore 与封闭共享库集合

### 6.1 发布与能力边界

拟通过 `naos://kernel/boot/images` 发布内核持有的只读启动映像集合；这是待定义的资源接口，不是已有 URI。通过 NaoIDL 定义 lookup 和必要的 inspect 元数据，返回当前进程获准使用的只读 MemoryObject。

- 第一个用户进程运行前，该资源必须已在其获准的 ServiceDirectory 中可发现。
- loader 使用不依赖完整 libc/std、构造函数或应用 runtime 的 native IPC adapter 查询该资源；所需线程状态由自身 early path 提供，不能因 store 查询再次引入运行时启动循环。
- 不给 ProcessStart 增加专用 boot-store capability kind；不把受限目录扩大成全局管理目录。
- lookup 按受限逻辑 key 精确匹配，不处理路径、cwd、挂载、磁盘访问或 ELF 依赖。
- 服务可执行映像的原有启动授权不得因库集合的可读性而扩大；能读库不等于能以某服务身份启动。
- 缺失/重复 loader、非法模块范围、清单冲突须显式失败；无旧加载器静默回退。

### 6.2 构建清单与一致性

构建产物至少绑定逻辑 image key、module 标识、ELF Build ID、架构、ABI/工具链集合 ID、明确别名及文件摘要。摘要用于一致性检查；在没有可信启动链时，不声称它提供抗篡改认证。

host 工具解析实际产物的依赖闭包，生成 GRUB module 列表与索引；内核只验证有界清单结构与 module 对应关系，运行期 ELF 身份/依赖仍由 loader 校验。不得手工维护两份不断漂移的库列表。

- DT_NEEDED 名称、SONAME、Rust 带 hash 的库名必须有确定映射。
- 同一启动集合禁止歧义和不受控版本替换；Rust 编译器、std、runtime hooks 作为统一发布单元。
- 系统库 lookup 只使用本次启动集合，不按 env 或磁盘同名文件回退。
- 映像保持不可变；模块的物理页/对象引用在仍被映射或查询使用时不得回收。
- root-ready 后主程序可来自磁盘，系统共享依赖仍来自启动集合；更新系统库需要部署一致产物并重启，首版不热替换。
- 以“一次构建、一套集合、一次启动固定”发布。先准备并验证完整新集合，再通过明确的提交点切换所选启动配置；不能逐文件覆盖当前集合后声称更新完成。具体 staging/切换机制在 Phase 0 冻结，不据此声称当前文件系统已支持断电原子更新。
- 对明确声明集合 ID 的程序，在执行用户代码前验证兼容性；首版系统程序绑定本次发布集合，不匹配即报错，不静默切换到其他版本或磁盘库。

## 7. VM、共享与装载规则

1. 根据全部 PT_LOAD 和 p_align 预留完整映像范围，再在自身预留区内精确安装段；ET_EXEC 固定地址冲突必须失败。
2. 保留区、段间空洞、guard pages 和失败回滚有确定语义。不能把 hint 当精确地址，也不能意外覆盖已有 VMA。
3. 无 text relocation 的 RX/R 页直接引用同一不可变 MemoryObject 物理页；不同 load bias 不影响这类代码页共享。
4. 可写段与重定位数据使用 private/COW；不得在共享 backing 上修补 GOT、指针或 RELRO 内容。
5. BSS 私有零填；正确处理文件尾和段末的部分页，不能泄漏相邻 module 字节。共享装载格式不允许为了零填修改全局代码页。
6. 重定位期间不允许 W+X；完成后应用最终权限与 RELRO。protect 不能绕过 capability/view、MMIO 及映射权限约束。
7. fork 保留 private/COW 与显式 shared 区别；映射持有 backing 引用，关闭源 handle 不使映像失效。
8. MemoryObject 是用户态映射数据面；不通过 MemoryObject.read/write IPC 填充 ELF。文件目标可沿用授权的 pager 路径，不重引入内核路径查找。

对相同来源同一段，两个进程必须证明只读 frame 共享；各自改写数据、分配堆或修改 TLS 不影响另一进程。仅比较 ELF 文件大小不算共享验收。

## 8. TLS、allocator 与语言运行时

### 8.1 统一 TLS provider

继续采用 AMD64 Variant II 和明确的公共 TCB；每进程只有一个应用 TLS 管理者，维护启动模块编号、布局、DTV、线程初始化与退出。内核只安装 TP，不解释语言对象或 ELF TLS。

**关键阻塞项：loader 自身 TLS 不能简单照搬当前 local-exec 配置。** 主程序可能已使用固定 TP 相对偏移；loader 常驻，不能在移交时丢弃其 mimalloc TLS，也不能让两个模块占用同一 TLS 偏移。

Phase 0 必须用最小原型选定并证明：early TP 的建立不依赖堆；loader/mimalloc 采用可与最终模块布局共存的 TLS 访问模型或经过审计的私有状态方案；early 到最终 TP 交接不丢失 heap 指针、不错误解释 TLS、不在旧 TP 失效后执行依赖旧 TLS 的代码。不得把临时 TCB 字节复制当作未经验证的通用迁移方案。

静态主程序也走新 CRT；新线程在第一条用户指令前拿到完整 TLS。首版只支持启动时确定的模块集合，不因此承诺 dlopen TLS。

### 8.2 mimalloc

- loader 静态链接私有 mimalloc，隐藏内部符号；self-relocation/最初 TP 准备不用堆，此后不强制另造 bootstrap allocator。
- 应用可静态使用 mimalloc，也可从启动集合动态使用；C 和 Rust 的应用分配接口应指向确定的 provider。
- loader 与应用 allocator 允许分别存在，但禁止跨实例 free/realloc；跨边界对象用 opaque handle 与配套释放接口。
- Rust 配额 allocator 仍是策略层，不能在换 provider 时丢失配额记账。
- PIC、导出集、TLS、线程退出、fork、超大对齐及内存归还都要测试。现有无 libc 兼容 shim 不能把伪 stdio/errno 等全局符号泄漏到应用 scope。

### 8.3 mlibc 与 Rust std

mlibc 生成 shared libc/libm 与新 CRT，但不再启动第二套 mlibc rtld。梳理所有私有 rtld 依赖，定义 TLS、模块查询、线程生命周期、初始化/析构及未来 dl API 的进程内契约。首版不支持的接口明确返回不支持，不输出伪成功。

Rust 使用仓库固定的工具链 fork 构建 std dylib；prefer-dynamic 不是完成标准，必须检查实际 ELF 依赖及导出。std 所需 `__naos_runtime_*`、allocator/compiler runtime 符号有唯一提供方；初期可由应用导出静态 runtime hooks，无须强制再拆 runtime.so。禁止重复应用 runtime、日志注册或互不协调的 TLS/allocator 实例。

Rust 原生 dylib 的所有类型布局和编译器依赖受同一构建集合约束；跨语言使用 C ABI。servicekit 动态化为可选后续工作，不阻塞本 PRD。

## 9. fork、exec 与失败语义

- fork 继承当前映像、模块表、已完成初始化、当前线程 TLS 与私有 COW 状态；不重新执行 ld-naos、构造函数或 ProcessStart 初始化。
- 首版支持单线程 fork；动态程序必须覆盖 fork 后重定向、exec、_exit。多线程 fork 作为独立后续增强，子进程到 exec 前遵守异步信号安全限制。
- loader/allocator/mlibc/native IPC adapter 提供 prepare/parent/child 协调，锁顺序固定；修正 TID、线程登记及被排除资源的缓存，不能继承无人可解锁的锁。
- 可继承 handle 在子进程保持相同数值和不增加的权限；线程绑定、一次性 responder/invocation 等按明确策略排除。Directory/Terminal 的既有 rebind 语义须逐项审查。
- 正在使用的 IPC scratch、共享缓冲和 reply ownership 不能成为子进程可重复提交的调用；资源过滤与用户态缓存失效必须一致。
- ProcessStart 只是 fork 继承的历史启动记录；下一次 exec 使用当前资源状态，而不是恢复启动快照。
- exec 提交前的输入/映射/资源错误返回旧程序；提交后 ELF 损坏、缺库、缺符号等由 loader 报错并退出新映像。不提供透明回滚。
- 初始失败诊断至少包括目标、依赖 key、阶段、错误码；用户态 smoke 按仓库要求同时发送 native log 和 stdout。早期服务失败不得自动格式化/修复根盘或切到隐藏的静态回退。

### 9.1 结构化映像装载结果

spawn 成功只表示内核创建了进程，不等于目标 ELF 已准备完成。通过 Process 的授权查询/通知路径提供本 exec generation 的结构化装载状态，不要求父进程解析日志。

- 状态区分 loading、image_ready、load_failed；错误数据包含有界的目标/依赖标识、阶段和错误码。具体协议字段及通知方式在 Phase 0 冻结。
- image_enter 成功时内核记录 image_ready，含义仅为映像和最终用户上下文已准备；不代表用户构造函数成功，更不代表服务已发布或可以接收业务请求。
- loader 的装载失败报告仅允许在相应装载阶段提交，不能倒退或覆写已终结结果；未报告即退出时仍能识别装载中止，不能永久停留在 loading。
- 状态查询受 Process inspect/wait 等明确权限约束，不通过诊断字段授予身份或其他权限。上层可以等待装载结果，但不改变 native spawn 的基本创建语义。
- runtime 初始化或构造函数在交接后的失败属于新映像运行失败，通过退出与诊断报告；该状态机制不提供 exec 回滚，也不替代普通进程退出等待或服务 readiness 协议。

## 10. 调试、可观测性与发布产物

所有程序、ld-naos、共享库由同一次链接生成运行 ELF 与独立 debug 产物；启用 Build ID。生产 module 去除 DWARF/非必要静态符号，但保留动态符号、字符串、重定位、TLS、初始化表、Build ID，以及运行期需要的 unwind 信息。

- host 按 Build ID 保存 debug 文件及发布清单，可附加 gnu_debuglink；不把 debug 文件列入生产 GRUB modules。
- 构建校验 strip 前后 Build ID、依赖和必要结构一致。首次引导必须使用处理后的运行产物，不只测试未 strip ELF。
- loader 模块表记录名称、Build ID、load bias、PT_LOAD 运行范围及主程序身份；关闭源 handle 后调试元数据仍有效。
- 崩溃符号化使用 `ELF address = runtime address - load_bias`，不能把首个映射地址无条件当 bias。
- 首版提供机器可读模块记录与 host 符号化入口；标准 r_debug/link_map、装载 rendezvous 和 GDB 自动共享库发现为后续增强，不与“已分离符号”等同。
- 不同进程的同一库代码页可共享，但模块可变状态、进程身份和映射记录不能跨进程混用。

## 11. 分阶段实施与退出条件

所有阶段初始状态均为 **未开始**。后续交付在本节记录 commit、实际命令、结果与证据，不以文档编写或编译通过冒充 boot 验收。

### Phase 0：冻结接口、TLS 原型与构建契约

- 输出 ProcessStart/继承资源、image_enter、BootImageStore、C ABI runtime 函数表及结构化装载结果的字段布局、上限、错误码、所有权、状态机；冻结完整集合的 staging/发布切换机制。
- 实验确认 loader 静态 mimalloc 与主程序 local-exec TLS 共存；规定初始化/析构所有者。
- 评估可复用 ELF core（优先评估 Rust elf_loader/Relink），检查许可证、目标可移植性、安全校验及实际重定位覆盖；锁定版本，不把实验性 Linux rtld 当现成 NaOS 适配。
- 定义实际 C/Rust 样本所需的重定位、符号版本/weak/visibility 等支持矩阵，以及明确拒绝的特性。
- 确定 loader/app 的 PIC、TLS、符号导出、Build ID 和 strip 契约；同步修订相关 ABI 文档。
- **退出：**有最小 TLS/自重定位可执行原型及布局测试，接口无隐含兼容分支，全部开放问题有明确选择。

### Phase 1：VM 原语与受限 loader 映射器

- 实现受限 ET_DYN ld-naos 映射、完整区间预留、精确段安装、protect 与失败回滚。
- 引入 Build ID/debug 分离流水线及产物检查；使用运行 ELF 验证 loader 自重定位和私有 mimalloc。
- **退出：**至少两个不同 bias 启动成功；坏 ELF、溢出、地址冲突被拒绝；无 W+X；代码无 text relocation；早期日志与故障路径可用。

### Phase 2：唯一 ProcessStart 路径与静态目标迁移

- 重做 spawn/exec、初始资源安装、ProcessStart、新 CRT 与 image_enter；删除旧 bootstrap syscall/channel/consumed 分支。
- 所有早期服务、磁盘 init 和普通静态 C/Rust 程序统一经 ld-naos；本阶段实现目标单模块 TLS 与 loader 私有状态共存，Phase 4 再扩展到启动多模块。阶段内可暂时使用静态目标，最终不保留内核目标 ELF fallback。
- 实现 fd/namespace 继承、stdio 别名、源 handle 生命周期与明确的 exec 提交边界；加入按 generation 查询/通知的结构化装载结果，验证装载中止也能形成终结状态。
- **退出：**全默认构建通过，正常挂根/init/shell 启动；故障注入无半安装 child；重定向与 cwd 不被旧启动快照覆盖；loader 身份不扩大服务授权。

### Phase 3：BootImageStore 与最小动态闭环

- 定义并生成 store 协议，内核在首个用户进程前发布；构建生成映像索引及依赖闭包、GRUB modules。
- 用不含应用 TLS 的小型 PIE + 多个 DSO 验证依赖、符号 scope、weak/visibility、实际需要的符号版本、重定位、构造/析构、BSS、RELRO；多模块 TLS 样例在 Phase 4 验收。
- **退出：**无文件系统也能完成动态启动；缺库/重复 key/版本错配明确失败；两个进程共用相同代码 frame，私有数据隔离；未支持特性 fail closed。

### Phase 4：启动多模块 TLS、线程与 fork 基线

- 实现最终 TLS provider、loader TLS 共存、新线程、退出回收及 loader/运行时协调接口。
- 覆盖 C/Rust 编译器 TLS、对齐、tbss、线程隔离，loader 在移交后仍能使用自身 allocator。
- 实现单线程动态 fork 与 fork+exec，审查 capability/IPC 继承；不宣称任意多线程 fork 已完成。
- **退出：**跨模块 TLS、多线程使用、线程退出、fork 返回与父子 COW/共享语义均通过真实程序测试，无重复 TCB 或 allocator 混用。

### Phase 5：动态 Rust std 与应用 mimalloc

- 调整固定 Rust fork/sysroot/target 构建，交付配套 std dylib；明确 native runtime hooks 和 allocator 符号。
- 交付 PIC/shared 应用 mimalloc；验证保留配额记账、对齐、realloc、跨线程释放及线程退出。
- 将本阶段测试所需 std/mimalloc 依赖闭包加入启动集合，至少两个 Rust 服务使用同一集合；servicekit/Tokio 暂可静态，无需先拆其 ABI。
- **退出：**alloc、stdio、线程、TLS、服务 IPC、fork 支持边界通过；readelf 确认实际动态依赖；服务不再各自携带静态 std 实现，且无重复 runtime 状态。

### Phase 6：动态 mlibc 与 C/C++ 程序

- 构建 shared libc/libm、新 CRT，移除第二套 rtld 状态机，适配统一 TLS/线程、析构与 fork hooks。
- 将本阶段测试所需 libc/libm 闭包加入启动集合，先用独立 C 动态命令验证，再迁移 init、ttyd、consoled 与 BusyBox 等消费者；allocator 替换分开验证。
- **退出：**stdio/fd、aligned allocation、初始化/析构、线程和 shell fork+exec 通过；mlibc/Rust 混合 C ABI 调用不跨 allocator 错误释放；不支持的 dl API 明确失败。

### Phase 7：全系统启动库集合与发布验收

- 将 libc、Rust std、应用 mimalloc 和确定的公共 runtime 依赖闭包加入 multiboot modules；迁移早期服务到动态版本。
- 更新磁盘/ISO 引导配置、镜像准备、文档及构建增量依赖；验证完整集合准备后再切换启动配置、集合不匹配拒绝执行；ld-naos 继续自包含静态 PIE。
- 清理阶段性静态回退/旧 bootstrap 产物，保留有明确用途的静态构建变体，不保留双轨内核 loader。
- **退出：**在无 VFS 可用的早期阶段动态装载成功，真实根挂载、init、终端与 shell 正常；系统依赖全部命中启动集合；strip 产物故障可用独立 debug 正确符号化；代码共享与数据/TLS 隔离有证据。

### Phase 8：可选增强，单独排期

- dlopen/dlclose、动态 TLS、lazy binding、跨库 unwind、GDB 自动发现、多线程 fork 深化。
- 测量后决定 servicekit/Tokio 的 Rust dylib 化，以及非系统第三方库的文件系统搜索策略。
- 不阻塞 Phase 7 的系统级交付；任何新增能力有独立 ABI/生命周期测试，不以预留 enum 空位替代设计。

阶段依赖为 P0 → P1 → P2 → P3 → P4；P5/P6 可在 P4 后并行；P7 等待 P5/P6；P8 独立评审。

## 12. 验收矩阵与执行要求

| 领域 | 最低证据 |
|---|---|
| ELF admission | 真实构造的合法/恶意 ELF：截断、溢出、重叠、越界、坏入口、错误架构、unsupported relocation |
| VM | 预留冲突/回滚、部分页、BSS、W^X、RELRO、只读 frame 共享与私有数据隔离 |
| 权限/资源 | 受限 ServiceDirectory、库 lookup 无权限扩张、错误 handle、资源安装失败、stdio 别名、CLOEXEC、cwd |
| TLS/线程 | C/Rust 混合模块、tdata/tbss/对齐、新线程首条指令 TP、退出释放、loader 移交后可用 |
| fork/exec | 单线程父子返回值、loader 不重跑、构造不重跑、COW/shared、fd 重定向、继承过滤、失败边界 |
| 引导 | 无文件系统加载 std/libc 依赖、缺模块/错误集合明确失败、正常挂根和 init/shell、无格式化回退 |
| 发布/调试 | 完整依赖闭包、Build ID 匹配、生产 strip ELF 启动、不同 bias 的主程序/DSO 地址正确符号化 |
| 开销 | 记录启动 module 总字节、库代码共享 frame/私有页、启动耗时；不给未测量的节省百分比承诺 |

共享 Rust/协议/状态机先执行 Linux preflight：`cargo test --locked --workspace`；再使用固定 NaOS Rust fork 构建和目标 QEMU smoke。C/C++ 行为使用实际编译与 C/C++ 测试，不使用 Python 扫源码判定。

mlibc 更改必须显式执行 `ninja -C naos/libc/mlibc/build` 并完成全默认目标构建，再打包 boot 测试；具体动态构建目录调整随实施记录。QEMU 只经仓库 launcher、脱离前台启动，每个 build-dir 独立日志/锁/镜像；检查 build-local kernel_out.log。正常 init 不包含测试，opt-in smoke 放入测试脚本，经可选 /etc/init.sh 运行；每条 smoke 结果同时走 native log 与 stdout。

测试特定 wrapper 检查日志和给出 verdict，不把串口 marker 判定加入通用 launcher。每阶段记录准确构建/测试命令、产物 Build ID、失败案例与结果；文档阶段不声称执行了这些测试。

## 13. 风险、待冻结项与完成定义

| 风险/待冻结项 | 处理要求 |
|---|---|
| loader static TLS 与目标 local-exec 冲突 | P0 原型阻塞后续；禁止用“之后重建 TCB”略过 |
| 独立 loader 与 mlibc 私有接口耦合 | 列清调用面、所有权、初始化顺序，P6 前完成契约 |
| Rust dylib 与 runtime 重复/版本漂移 | 单工具链集合、实际依赖检查、唯一应用 provider |
| 引入 store 导致内核路径/ELF 策略回流 | 精确 key lookup、元数据索引，ELF 解析留用户态 |
| fork 缓存/锁/IPC ownership 不一致 | 明确单线程支持边界、fork hooks、失效/重建策略 |
| modules 常驻物理内存开销 | 测量集合体积和页引用，不声称动态链接自动省内存 |
| 调试产物错配 | 同次链接、Build ID 索引、不同 bias 实测 |

最终完成以 Phase 7 退出条件和本节验收矩阵为准：唯一内核→ld-naos 启动路径、早期与普通服务动态运行、libc/std 等从启动库集合解析、真实代码页共享、进程可变状态隔离、资源权限不扩大、fork/exec 基线可用、分离 debug 可还原故障。实现 Phase 1 或只输出 `.so` 不代表本 PRD 完成。

### 实施记录

- 2026-11-26：建立设计草案及阶段/验收要求；未修改实现，未执行构建或 QEMU 验收。
- 2026-11-26：确认 runtime 使用版本化 C ABI 函数表、统一初始化/析构职责、整集合发布与错配拒绝、结构化装载结果；补入阶段任务。TLS/自重定位原型仍未实施。

### 外部候选参考

- [elf_loader / Relink 文档](<https://docs.rs/elf_loader/0.17.0/elf_loader/>)：可移植 ELF 装载与运行时链接核心候选，采用前需完成 Phase 0 审查。
- [dlopen-rs](<https://github.com/weizhiao/rust-dynlinker>)：Rust 动态链接及实验性 Linux rtld 参考，不视为完整 NaOS loader。
