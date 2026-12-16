# PRD · ld-naos 运行时动态装载

- 实施基线，面向 NaOS x86-64。本文描述当前实现及其验收边界。
- 本文补充[动态链接器 ADR](USERSPACE_DYNAMIC_LINKER_ADR.md) 留出的运行时装载范围。沿用其启动镜像集合、模块身份、VM 映射和运行时所有权约定。线程布局遵循 [TLS ABI](RUST_NATIVE_TLS_ADR.md#L50)。
- 消费方包括普通 C/C++ 程序、Rust Native 程序和[用户态符号库](PROCESS_OBSERVATION_PRD.md#L50)。BPF 对象、探针和线程生命周期由 [BPF PRD](USERSPACE_EBPF_PRD.md) 定义；它只通过普通 loader API 使用共享对象。

## 1. 交付目标

让已经运行的进程在自己的权限范围内加载共享对象、查找导出、调用并安全释放。进程中的 `ld-naos` 维护唯一的模块表。C/C++ 和 Rust 可以同时打开同一库，共用一份可变模块状态，最后一个使用者离开后才允许析构和回收。

| 场景 | 必须观察到的行为 |
| --- | --- |
| C/C++ 加载插件 | 使用系统头文件调用 dlopen、dlsym、dlerror 和 dlclose。库的构造函数先于第一次成功返回，重复打开不重复构造 |
| Rust Native 使用库 | 经版本化 C ABI 打开同一对象并取得导出。Rust 可获得结构化错误，无需链接 mlibc |
| 查询进程内模块 | dladdr 识别地址归属，dl_iterate_phdr 提供一致的程序头快照。符号剥离后仍能识别模块 |
| 动态可执行文件 | `ET_DYN` 主程序由内核选择的 `ld-naos` 启动，PT_INTERP 必须为 `/bin/ld-naos`；不支持 `ET_EXEC` 或旧静态程序兼容路径 |
| perf 与 bpf | 两个 CLI 可将 libnaos_symbols.so 作为启动依赖。普通 perf 采样无需目标调用 dlopen |

本期实现立即绑定、本地作用域、有限依赖闭包、初始化与析构、动态 TLS、并发查询和安全卸载。支持的 ELF 子集见 §5。暂缓 lazy binding、全局提升、独立命名空间、环境变量搜索、符号版本、IFUNC、跨库异常展开、热替换和通用多业务线程 fork。第三方 Rust 库如 libloading 需另做目标适配验证。ABI 随系统同树构建；不支持旧布局或版本协商。

## 2. 实现基线和职责

| 组件 | 现有基础 | 本期工作 |
| --- | --- | --- |
| [naos-elf-loader-core](../naos/src/usr/rust/naos-elf-loader-core/src/lib.rs) | `elf_loader` 提供 ELF 元数据扫描、`Loader`、`Linker`、`Relocator`、符号查询和 TLS resolver 接口 | DSO 一律通过 `elf_loader` 加载和链接流程，不保留手写 DSO 加载 fallback。NaOS resolver 只提供已授权并固定的依赖句柄；映射与 TLS adapter 分别落实 capability、RELRO 和线程 TLS 约束。进程入口映像的映射和栈交接仍由 NaOS 启动适配器负责 |
| [ld-naos](../naos/src/usr/rust/ld-naos/src/main.rs#L283) | 当前启动路径限制 PT_TLS、PT_GNU_RELRO 和初始化表 | 持有进程级模块表、依赖关系与引用，协调 TLS provider，发布运行期函数表。`LinkContext` 是此进程内 `elf_loader::Linker` 的事务状态，不是独立进程，也不拥有进程级模块表 |
| [mlibc](../naos/libc/mlibc/options/posix/generic/dlfcn.cpp#L8) | NaOS dlfcn 转调 `__dlapi_*` | mlibc 的 dlfcn 和 link.h 共用进程内驻留 loader，不再启动另一套 rtld |
| Rust Native | 现有 [runtime 与原生错误约定](RUST_NATIVE_USERLAND_ADR.md#L311) | 提供持有模块引用的安全封装，保留 NaOS status、协议错误和装载阶段 |
| 内核 | VM、MemoryObject、线程及进程代次 | 校验既有映射和资源权限，维护可执行映射身份与生命周期。无 dlopen 系统调用、符号查找服务或 BPF 专用 ABI |

依赖解析、文件访问和构造器在调用进程中同步完成。服务若从异步事件循环调用，须在进入循环前完成装载，或使用受限工作线程。loader 不占用应用的 Tokio selector，不启动常驻守护进程。

## 3. 谁启动 loader，谁调用 dlopen

### 3.1 普通调用与启动

内核为受支持的动态 `ET_DYN` 映像选择 Multiboot2 中的 `ld-naos`，将目标映像、参数和通用启动资源放入 ProcessStart，再从 loader 入口启动。内核不解析 `PT_INTERP`；loader 在接管目标前检查它唯一且指向 `/bin/ld-naos`。所有用户态可执行文件必须采用此格式，不支持 `ET_EXEC`、静态 ELF 或将已运行的旧静态进程接入 loader。

`ld-naos` 在同一进程内映射和初始化主程序，发布只读 runtime 描述并交给目标入口。loader 保留在进程地址空间中，供 CRT 的 dl 接口调用；运行期不重读已消费的 ProcessStart 句柄，不重跑主程序构造器或 [image_enter](../naos/src/kernel/task/image_enter.cc#L48)。主程序、启动依赖和 loader 的常驻引用不能被应用 `dlclose` 消耗。

### 3.2 当前进程的模块表

每个进程只有一份 loader 模块表。并发首次打开按进程内事务合并；重复打开已登记的同一实例只增加引用。loader 不接管静态旧程序，不为旧运行时建立临时上下文，也不提供旧 ABI fallback。用户程序与 loader 必须来自同一次 NaOS 构建集合。

### 3.3 线程与 TLS 生命周期

线程创建、启动、取消和退出通过 runtime lifecycle API 通知驻留 loader。线程在第一条用户指令前取得同一 TLS provider 管理的线程块；退出时先运行该线程已登记的 TLS 析构，再移除其动态 TLS。BPF 对象、探针与业务线程事务由各自 PRD 定义。

### 3.4 固定的进程内 ABI

由 [loader 与 CRT 的交接契约](USERSPACE_DYNAMIC_LINKER_ADR.md#L99) 发布一份只读描述，目标通过 NaOS auxv 取得。描述按当前映像生成，不通过全局符号搜索猜测 provider。ABI 只要求同树组件使用当前结构；不承诺旧 ABI 兼容或版本协商。

| 字段 | 接收方检查 |
| --- | --- |
| `struct_size, abi_major, abi_minor, required_features, supported_features` | 字段描述当前 ABI 与能力；运行时检查可读结构尺寸及调用所需能力，不尝试兼容旧布局或协商旧版本 |
| `exec_generation, runtime_set_id` | 与当前镜像及发布集合一致。fork 时由 child runtime 更新本地身份，exec 后禁止引用旧描述 |
| `loader_api, lifecycle_api` | 指向当前进程的 loader 与生命周期表；动态 TLS 操作由 loader API 提供，可选能力缺失时对应操作返回不支持 |
| `tls_provider, tls_layout_id, allocator_abi, main_image_id` | 当前布局中的描述字段，不构成第二套 TCB 或 provider，也不用于旧 ABI 协商；所有权仍由当前进程的 loader API 约定 |

loader 自身初始化后登记主映像、启动依赖和 TLS provider。CRT 从 auxv 取得只读描述并登记主线程；运行时装载只在当前进程、当前 exec generation 与该描述匹配时开放。函数表不授予跨进程权限。

## 4. API 契约

### 4.1 mlibc 表面

遵循仓库 [dlfcn.h](../naos/libc/mlibc/options/posix/include/dlfcn.h) 和 [link.h](../naos/libc/mlibc/options/elf/include/link.h) 的类型和特性宏。以下是 NaOS 首期支持的子集。参考 [dlopen 与 dlclose](https://man7.org/linux/man-pages/man3/dlopen.3.html)、[dlsym](https://man7.org/linux/man-pages/man3/dlsym.3.html)、[dlerror](https://man7.org/linux/man-pages/man3/dlerror.3.html)。

| 调用 | 成功 | 失败和边界 |
| --- | --- | --- |
| `dlopen(name, flags)` | 返回不透明模块句柄并增加一次打开引用。只接受 `RTLD_NOW \| RTLD_LOCAL`，本仓库 LOCAL 为 0 | 返回 NULL 并记录错误。缺少 NOW、未知位、LAZY、GLOBAL、NOLOAD、DEEPBIND、NODELETE 均明确拒绝 |
| `dlopen(NULL, flags)` | 返回主程序及启动导出范围的可关闭引用 | 进程无可用 runtime 时失败。关闭此引用不会卸载主程序 |
| `dlsym(handle, name)` | 按原始链接名查找。TLS 导出返回调用线程的实例地址 | 未找到、失效句柄或不支持的伪句柄返回 NULL 并记录错误。首期不支持 RTLD_DEFAULT、RTLD_NEXT 和 dlvsym |
| `dlerror()` | 取走当前线程最近一次未读的装载错误。无错误返回 NULL | 文本由运行时持有，调用方不得释放，需跨后续 dl 调用保留时自行复制 |
| `dlclose(handle)` | 返回 0，消费一次打开引用，实际回收条件见 §7 | 无效句柄、重复释放已耗尽的引用或操作冲突返回非零。未提交的关闭失败不消耗引用 |
| `dladdr(pc, out)` | 找到已登记模块返回非零并填写名称和映像基址。无匹配动态符号时两个符号字段为 NULL | 未知地址返回 0。只使用可见运行期元数据，不打开调试文件 |
| `dl_iterate_phdr(cb, data)` | 主程序优先，之后按装载顺序。传入实际结构尺寸，回调非零即停止并原值返回，遍历完返回 0 | 快照失败在调用任何回调前报告错误。支持回调内查询和关闭，详见 §7 |

调用者可先读一次 dlerror 清除旧错误，再调用 dlsym 并检查新的 dlerror。合法零地址与查询失败必须可区分。同线程后续失败覆盖旧错误，成功不会制造新错误。dladdr 的输出字符串复制到调用线程暂存区，有效至下一次该线程的 dladdr 或线程退出。返回的代码、数据和 TLS 地址均不隐含持有模块引用。[dladdr](https://man7.org/linux/man-pages/man3/dladdr.3.html) · [dl_iterate_phdr](https://man7.org/linux/man-pages/man3/dl_iterate_phdr.3.html)

### 4.2 进程内 C ABI

```text
NaosLoaderApiV1
  abi_major, abi_minor, struct_size, features, context
  open_name(name_bytes, flags)                  -> result, module
  open_image(sealed_view, offset, length, flags) -> result, module
  open_main(flags)                              -> result, module
  lookup(module, symbol_bytes)                  -> result, address
  close(module)                                 -> result
  address_info(pc, output)                      -> result
  iterate_phdr(callback, user_data)              -> result, callback_result
  take_error(buffer, capacity)                   -> result, required_bytes
```

这是进程内函数表，不经过跨进程 RPC。每个入口使用同一上下文。调用方按当前头文件编译，并检查结构可读范围、进程代次和请求所需能力；不实现旧版本协商。字节串显式传长度，拒绝嵌入 NUL、越界和过长名称。接口只传固定宽度值、指针及长度、带尺寸的结构或本地不透明 token。模块句柄校验所属上下文和槽位代次，不直接解引用调用者提供的地址。失效 token 永远不能命中新模块。

`result` 包含错误类别、阶段及可选原始 transport status 或协议错误。诊断附有界的请求名、依赖项或符号名，不包含未授权路径及内部指针。`take_error` 容量不足时返回所需长度并保留原错误。C 包装转换成 dlerror 文本，Rust 直接保留结构化结果。无 runtime 时适配层本身仍能报告错误。

| 典型错误类别 | 调用方可观察的结果 |
| --- | --- |
| `UNSUPPORTED_RUNTIME`、`UNSUPPORTED_FEATURE` | 区分当前进程未建立 loader runtime 与输入所需的特性不受支持 |
| `ACCESS_DENIED` | 拒绝未获批准的来源，不尝试其他搜索路径 |
| `INVALID_ELF`、`MISSING_DEPENDENCY`、`UNRESOLVED_SYMBOL` | 指出失败的解析或绑定阶段，未发布新句柄 |
| `LIMIT_EXCEEDED`、`OUT_OF_MEMORY` | 区分策略上限与实际分配失败，可在释放资源后重新请求 |
| `INVALID_HANDLE`、`REENTRANT_OPERATION`、`BUSY` | 区分旧引用、禁止的回调重入和并发状态变化，不能把未知结果当成安全重试 |

`open_image` 借用调用方的进程本地只读 view，调用方保证调用期间有效。loader 在返回前取得独立有效的映射或所需的受限引用。失败不消费源 handle，成功后调用方可关闭它。ABI 不跨边界传 Rust 类型、异常、panic 或 allocator 所有权。Rust 的 Symbol 借用模块，回调注册须另持引用。显式 close 可取得诊断，Drop 不得 panic。

### 4.3 对外句柄与内部引用

分别记录模块实例、对外打开计数和内部保留引用。同一可用实例在对外打开计数非零时重复打开，返回相同的 C 句柄，每次成功都必须配对关闭。此时无法区分调用方持有的两个相同指针，调用方负责各自的关闭次数。最后一次对外 close 提交时立即使这一代句柄失效。即使 TLS 析构或快照仍保留实例，重新打开也要签发新一代句柄，不能让旧句柄重新有效。

lookup 和 close 在表锁内按句柄代次裁决。lookup 先取得短期引用时允许查询完成，close 先提交时 lookup 返回 INVALID_HANDLE。短期引用只覆盖查询本身，使用返回地址期间仍需持有打开引用。对外计数和代次禁止回绕。相同虚拟地址可以重新映射，加载器无法让过期的 C 裸指针自动失效。

## 5. 从输入到可用模块

### 5.1 来源、授权和身份

1. 无路径分隔符的名称按本次启动集合的精确 key 或已登记 SONAME 查询。通过进程获准的 ServiceDirectory 取得系统库 view。缺失、重名、ABI 集合不符直接失败。禁止回退到当前目录、环境变量或磁盘同名系统库。
2. 显式路径沿用进程当前目录和文件授权。首期将获准文件读入有大小上限的 RAM MemoryObject，使用用户态映射填充，撤销可写映射后 seal。后续解析和执行固定使用该内核对象及其范围；不为确认身份再扫描整个 ELF 求摘要。文件路径仅作诊断。
3. 原生 `open_image` 接收不可变 view 和有效范围，检查对象类型、读和映射权限、范围及来源策略。内核对象 ID、对象代次和 view 范围组成进程内缓存键；其用途是识别同一对象，不承担来源授权。系统登记模块另校验发布集合和获准身份。seal 保证内容不变，不能替代执行授权。对内存来源不额外授予文件或目录权限。[MemoryObject.seal](../idl/system/memory_object.naidl) · [共享映射边界](MEMORY_OBJECT_SEAL_PLAN.md#L7)
4. 每次打开先验证本次来源权限，再查缓存。模块键由受信来源域、内核对象身份及 ABI 集合组成。系统别名归并到发布清单同一条目。路径、SONAME、Build ID 或 handle 数字均不能单独充当授权和去重依据。同一作用域已加载的相同 SONAME 对应不同对象身份时报冲突。

Linux 的 `LD_LIBRARY_PATH` 是进程提供的搜索路径覆盖项，不是系统默认库目录的配置来源；普通 `DT_NEEDED` 查找时，它位于 `DT_RPATH`（没有 `DT_RUNPATH` 时）之后、`DT_RUNPATH` 之前，再后面才查 `/etc/ld.so.cache` 和默认目录。secure-execution 模式会忽略它。系统缓存由 `ldconfig` 根据 `/etc/ld.so.conf` 和受信目录生成。[`ld.so(8)`](https://man7.org/linux/man-pages/man8/ld.so.8.html) · [`ldconfig(8)`](https://man7.org/linux/man-pages/man8/ldconfig.8.html)

NaOS 首期不把环境变量加入 bare SONAME 查找：系统库仍须来自启动时发布的精确集合，避免进程环境绕过 ServiceDirectory 发布和来源授权。显式路径仍走调用进程已授权的 VFS namespace。若以后加入 `LD_LIBRARY_PATH`，它应作为进程级覆盖项单独设计；每个候选文件仍须经过 VFS 授权，且不能替代受信系统模块集合或成为默认目录的配置格式。

插件在应用进程的既有权限下运行。显式路径要同时满足文件访问权限和该进程的模块来源策略。对象身份只用于缓存去重；实际获准范围来自 ServiceDirectory 发布记录或进程已有的文件授权。模块的可见性约束仅防止意外绑定，不构成内存隔离。

授权检查覆盖根模块及每一条依赖边，包含缓存命中。装载中发生可撤销授权失效时，在首次运行模块代码前重新裁决。若已开始初始化，则阻止新的对外发布，等待已进入的回调返回，按已完成的初始化记录逆序清理。普通文件句柄关闭不影响已建立的合法映射。禁止将撤销解释为立即卸载仍在运行的代码。

### 5.2 依赖和符号

- 解析整个 DT_NEEDED 闭包，依赖只从授权系统集合取得。按声明顺序去重。首期拒绝依赖环，构造器运行前报告依赖链。限制输入字节、模块数、边数、依赖深度、映射跨度、TLS 大小、符号和重定位条数。按总事务累计，溢出或超预算先于用户代码失败。
- 重定位时，本地及内部受保护定义绑定本模块。可抢占引用依次搜索启动导出范围、当前装载根和按广度优先排列的依赖。只暴露可用的动态导出，未定义强引用失败，允许的未定义弱引用按零值规则处理。对实际提供绑定的其他模块保留引用。首期在构造前也检查加入实际绑定边后的引用图，拒绝会形成不可回收环的装载。
- 显式模块 dlsym 先查模块自身，随后按 DT_NEEDED 声明顺序广度优先查依赖。主程序句柄只查启动导出范围。其他 LOCAL 插件不能靠装载顺序进入该范围。已绑定的模块不会因新库加入而重新绑定。
- 符号查找采用 `.dynsym` 和动态字符串表，支持 SysV `DT_HASH` 与 GNU `DT_GNU_HASH`，也接受同时包含两者的映像。GNU hash 的 bucket、bloom 和 chain 扫描受符号数量上限约束。调试文件、`.symtab`、C++ 反修饰和 DWARF 由 libnaos_symbols.so 负责，loader 不依赖它。

### 5.3 映射、重定位与初始化

1. 检查 ELF64、小端、x86-64 PIC ET_DYN、程序头、动态表、范围、对齐和整数溢出。普通插件禁止 PT_INTERP、可执行栈和文本重定位。预留完整地址范围，禁止覆盖已有 VMA。只读整页按条件共享 sealed backing。可变页、重定位页、段尾及 BSS 使用私有存储并正确补零。
2. 使用有界 RELA 表，普通重定位覆盖 `R_X86_64_RELATIVE`、`64`、`GLOB_DAT`、`JUMP_SLOT`，动态 TLS 见 §6。预检全部写入目标、符号归属和算术结果后再修改私有页。拒绝 COPY、IRELATIVE、RELR 及无法解释的必需项。PLT 立即完成绑定。
3. 在装载计划中先按页划分 RELRO 和不同权限的 VMA，再按[当前整段权限收紧规则](../naos/src/kernel/mm/vm.cc#L1481)完成保护。不能安全分页的布局应拒绝。全程 W^X，无需 JIT 授权。对执行页的实际 VM 变化遵循[映射代次规则](PROCESS_OBSERVATION_PRD.md#L22)，装载回滚也不倒退代次。
4. 先完成 TLS 登记及全部可失败的内部准备，再按依赖在先顺序运行 DT_INIT、正序 INIT_ARRAY。拒绝共享库的 PREINIT_ARRAY。析构按实际构造的逆序执行，每个库内先倒序 FINI_ARRAY，再 DT_FINI。与 mlibc 协调按 DSO 登记的 C++ 析构，禁止同一回调执行两遍。
5. 初始化完成后再对其他调用者发布模块并返回句柄。ELF 构造器没有通用的可恢复错误返回值。插件如需报告业务初始化错误，应使用独立的版本化入口并自行清理后 close。构造器崩溃、进程终止或越界写不具备事务回滚保证。

## 6. 动态 TLS 和线程 ABI

### 6.1 布局与可支持的模型

沿用 AMD64 Variant II、公共 TCB 偏移和唯一 TLS provider。每线程只有一个 TP；主程序静态 TLS、驻留 loader 的 GD TLS 和已打开 DSO 的动态 TLS 共用该线程的 TCB/DTV。主程序已分配的 TLS 块、TP、stack canary 和应用线程局部变量地址保持稳定。[公共 TCB](RUST_NATIVE_TLS_ADR.md#L50) · [ELF TLS 模型](https://www.akkadia.org/drepper/tls.pdf)

- 主程序保留静态 TLS。驻留 loader 和新打开的带 PT_TLS 模块使用经 `__tls_get_addr` 访问的动态模型，处理 x86-64 DTPMOD64、DTPOFF64 和模块内偏移。插件拒绝需要额外固定 TP 偏移的 local-exec、initial-exec、DF_STATIC_TLS 及未支持的 TLSDESC。按最终 ELF 检查，不能仅凭编译参数判定。
- 每个 TLS 模块取得有效模块 ID，记录模板、对齐、大小和存活状态。DTV 槽保存该线程的块地址及代次。回收前清除所有相关槽，确认不再有读取者和析构引用才可复用 ID。新实例重新复制 tdata 并清零 tbss。dlsym 查询 STT_TLS 时走同一个 provider。
- 初版选择**有界、提前分配**。支持动态 TLS 的运行时给每个线程预留固定上限的 DTV 槽，打开模块时为可以执行它的存活线程准备 TLS 块。按线程数乘对齐后块大小核算上限。内存不足时让 dlopen 返回错误，避免第一次 TLS 访问才发现无法分配。代价是装载开销随线程数增长，验收需记录峰值和耗时。
- 普通模块对进程内所有已登记线程可用。线程创建、启动、取消与退出均经过当前 loader lifecycle API；未登记线程不得访问依赖动态 TLS 的模块。当前 provider 不支持为旧静态目标另建上下文。

### 6.2 发布、回调和退出

线程登记和 TLS 模块发布共享一个代次。准备阶段取线程快照并持有登记引用，在锁外分配。提交前核对代次，补齐新线程、排除已退出线程，必要时放弃并有界重试，耗尽返回 BUSY。先安装各线程的新槽并登记模板，再开始运行构造器。初始化期间新建的线程也要准备这些槽，其他调用者仍须等模块初始化完成后才能取得句柄。新建线程在第一条用户指令前具有完整的已登记 TLS 集合。线程退出先停止加入新事务，保留析构所需的模板和引用，执行线程局部析构后才移除 DTV 和 TCB。

loader 私有 TLS 与应用 TLS 由同一 provider 管理，loader TLS 作为保留的 GD 模块。进入 loader、调用应用构造器/析构器/遍历回调及返回调用方期间不切换 TP。信号处理器看到的仍是当前线程唯一的 TCB；信号投递和取消路径不得创建第二套 TLS 状态。loader 与应用分配的对象分别由原分配方释放。

### 6.3 信号、取消与线程登记

当前 [内核切换线程时依据线程 TCB 恢复 FS base](../naos/src/kernel/arch/task.cc#L152)。运行时必须保证调度器保存的 TP 与当前执行上下文一致。仅在本 CPU 临时修改 FS 无法满足抢占和迁移要求。

| 执行区间 | 要求 |
| --- | --- |
| 等待文件、依赖或其他事务 | 在可取消边界等待。优先在应用上下文等待，不允许长期屏蔽应用信号。取消仅移除本次等待者 |
| 切换 TP 或提交模块表 | 使用有界临界区，推迟普通异步处理器与协作取消，保留原信号掩码及待处理状态。禁止在其中执行 IPC、等待或客户回调 |
| loader 私有代码 | 若处理中断期间允许调用应用处理器，进入前必须恢复应用 TP，正常返回后恢复中断现场。首期优先将私有区限制在可延迟投递的短操作内 |
| 用户构造、析构及遍历回调 | 恢复调用侧 TP 和信号掩码后进入。异步信号处理器中不支持 dl 系列调用。同步故障按原进程语义处理，禁止吞掉故障后继续提交 |

线程创建、退出和取消须经统一的 lifecycle_api 登记。未登记线程不得进入依赖动态 TLS 的模块。无法完整覆盖线程创建路径的 runtime 必须拒绝需要全进程动态 TLS 的装载。嵌套回调设置有界深度，超限须在切换前返回错误。调用方不得用 longjmp、异常或异步取消跨越 loader 栈帧。构造或析构阶段一旦开始，协作取消延迟到一致状态，进程级退出仍可终止整个地址空间。

## 7. 并发、引用与安全卸载

### 7.1 模块状态

```text
准备 → 映射与重定位 → 初始化 → 可用 → 析构 → 释放 → 已移除
        └─ 失败 → 回滚                    └─ 释放失败 → 待回收
```

模块表维护身份、状态、装载序号、映射、依赖边、实际绑定、TLS 描述和引用来源。每个实例只有一个初始化者和一个最终回收者。

- 同一身份的并发 open 共享一次装载。等待者在锁外等待事务完成，成功者分别取得引用，失败者取得同一次失败。跨事务竞争同一依赖时按稳定身份顺序预留，发现等待环即退出并报告冲突。禁止等待自己正在初始化或析构的对象。
- 表锁只保护状态、引用和快照提交。禁止持锁做文件 IPC、VM 操作、分配、等待或运行客户代码。构造器和析构器可查已就绪的模块。首期从这些回调递归发起改变模块表的 open/close 返回 `REENTRANT_OPERATION`。构造器不得等待依赖本次装载完成的其他线程。
- dl_iterate_phdr 在锁内取得同代次的已发布模块引用，锁外逐项回调。填充名称、load bias、程序头、累计增减次数、TLS ID 和调用线程可见的 TLS 地址。回调内新开模块只在下次遍历出现。回调内关闭的模块至少保留到本次快照释放。提前终止也释放全部引用。
- 装载前失败按逆序回滚本事务的依赖引用、TLS、映射和预留，已存在模块保持原状态。释放失败的预留由 loader 保留并重试，沿用[现有待释放记录](../naos/src/usr/rust/ld-naos/src/runtime/elf_mmap.rs#L139)。记录按预算限量，耗尽时拒绝新装载。不得复用未完成回收的范围。

### 7.2 close 的承诺

**dlclose 成功表示释放一次打开引用。** 在没有其他使用者的普通场景，最后一次 close 同步完成析构和回收。以下引用会延长模块寿命。

| 引用 | 何时释放 |
| --- | --- |
| 主程序、启动依赖和驻留 loader | 进程退出或成功 exec |
| 显式打开 | 每次成功 open 对应一次 close |
| 依赖与实际符号绑定 | 引用方完成析构并停止使用提供方后 |
| 遍历快照、回调、在途模块调用 | 快照释放、注销回调并排空、或调用返回后 |
| 已登记的线程局部析构函数 | 所属线程完成对应析构后。仅提前分配 TLS 存储本身不形成永久引用 |

C 调用方必须保证使用 dlsym 地址的所有执行、后台任务和回调持有有效模块引用，在最后一次 close 前完成同步。loader 无法从裸函数指针推断所有在途调用。Rust 包装用借用表达有效期。不能从仍在执行的模块栈帧中卸载该模块。

最后一个显式引用消失时，如仍有合法持有者则维持可用状态，重开复用现有实例。最后一项引用释放后，在表锁内关闭新的查询和进入并选定唯一回收者。析构期间保留依赖和必要的 TLS，完成后撤销 TLS 槽、释放映射并更新模块表。若并发重开遇到析构，等待其完成后创建新实例，禁止复活半析构对象。

关闭提交后若 VM 释放失败，旧句柄仍失效，模块留在待回收状态。记录结构化清理错误，禁止再次析构、返回旧代码地址或宣称已经卸载。后续维护点重试释放，进程退出销毁地址空间兜底。验收同时检查引用、析构次数、模块表和真实映射，不能仅检查返回值。

### 7.3 跨运行时析构与长期回调

当前 mlibc 的 [atexit](../naos/libc/mlibc/options/ansi/generic/stdlib.cpp#L192) 传入空 DSO 标识，[退出队列](../naos/libc/mlibc/options/lsb/generic/dso_exit.cpp#L30) 可能将回调保留至进程退出。[线程局部析构登记](../naos/libc/mlibc/options/internal/generic/threads.cpp#L48) 保存 dsoSymbol，执行时直接调用记录中的函数。要支持真实卸载，必须让登记、调用和模块引用变化有同一套归属规则。

| 入口 | 所有权与退出顺序 |
| --- | --- |
| `__cxa_atexit`、`__cxa_finalize` | 为每个 DSO 实例登记唯一标识，按注册逆序执行。由该 DSO 的终结路径一次性领取回调。即使 FINI_ARRAY、显式 finalize 与正常退出相遇，也只能调用一次 |
| 普通 `atexit` | 由适配层在登记时记录调用方和回调代码所属模块。能确定注册归属时随所属 DSO 终结执行。只能确定代码归属时保留其模块至进程退出。无法安全保留则登记失败，禁止返回伪成功 |
| `__cxa_thread_atexit_impl` | 在向线程队列发布记录前取得模块引用。退出时逆序领取，函数返回后再释放引用。析构中新登记的回调仍须处理。最后一个引用释放不得早于回调返回 |
| pthread key 析构、异步任务与第三方回调 | 注册方显式持有对应模块引用，撤销注册且在途访问归零后释放。没有可靠撤销机制的调用方须保持引用至进程退出 |

回调记录分为待执行、已领取、已完成。先在锁内领取，再在锁外执行，回调返回后重新取得队列状态，不能跨回调缓存可能因重入而失效的容器引用。登记时关联的模块实例处于初始化阶段也能被识别。模块自身的终结回调不构成阻止自身开始析构的永久引用。跨模块回调须保留实际代码提供者，登记导致不可回收环时应拒绝。

### 7.4 等待、重试和不可恢复故障

- 首个装载者持有事务，在已验证来源和作用域下接纳其他等待者。等待者取消不会消耗打开引用。发布时一次性为仍在等待的成功调用保留引用，防止首个调用方立即关闭导致等待者取得失效句柄。所有调用者均取消且尚未运行构造器时回滚。若已运行构造器则完成一致性处理后释放无人领取的引用。
- loader 的下一次 open、close 及正常退出会在锁外重试有限数量的待回收记录，按记录轮转。相同身份仍在待回收时重新打开返回 BUSY，不无限等待。诊断快照至少区分仍被引用、正在析构、释放失败，并列出引用类型、模块代次、最近失败阶段和未释放字节。该快照用于本进程测试，不增加跨进程查询权限。
- 结构化错误适用于可恢复操作。非法输入、权限不足、依赖缺失和受控资源耗尽必须通过返回值报告。分配关键路径使用可失败操作。禁止让普通输入错误触发断言、panic、abort 或进程退出。诊断缓冲区不足时提供固定错误类别，不递归装载或分配。
- 同进程代码的致命故障可能终止宿主。当前 [NaOS Rust std 的 abort](../naos/third_party/rust-naos/library/std/src/sys/pal/naos/mod.rs#L25) 调用 [runtime 的进程退出入口](../naos/src/usr/rust/naos-runtime/src/lib.rs#L105)，[内核区分进程退出与线程退出](../naos/src/kernel/syscall/task.cc#L255)。独立线程无法隔离此类故障。禁止把 panic 强行转换为线程退出后继续使用可能损坏的模块表。

## 8. 进程生命周期与观测

- **fork。** 首期遵守[单业务线程 fork 边界](USERSPACE_DYNAMIC_LINKER_ADR.md#L177)。准备时与模块变更和线程登记协调，避免复制无人继续的事务。子进程保留普通模块、有效句柄、已完成的构造状态及调用线程的 TLS，重建运行时锁和线程登记。不得在子进程重跑构造器。
- **exec。** 准备失败保留原模块表。成功切换时撤销旧运行时描述，旧映射、句柄及 TLS 随地址空间退出，不执行旧进程的用户析构器。所有旧地址空间线程退出后才能切换映像。新映像获得新 exec_generation。
- **退出。** 正常退出阻止新装载，协调用户线程退出、TLS 析构、atexit 和模块析构，按运行时约定恰好执行一次。仍在使用的模块不得提前解除映射。`_exit` 或异常终止由内核回收地址空间，不依赖用户回调。
- **观测。** dladdr 和 dl_iterate_phdr 只查询本进程已发布的模块。跨进程查询走[授权快照](PROCESS_OBSERVATION_PRD.md#L34)。可执行映射关联原始镜像身份、load bias 和有效文件偏移，禁止把私有重定位 backing 当作原始 ELF。模块表发布计数与 VM 的 mapping_generation 分开维护。即使装载未成功，对执行范围的实际更改仍可能使采样会话结束。

## 9. 交付顺序与验收

进入 M1 前冻结运行时描述、函数表的 C 布局和错误类别。用真实 C++ 与固定工具链 Rust 产物检查结构尺寸、对齐、字段偏移、特性位协商、调用约定和导出清单。产物清单同时记录 TLS 模型、依赖、重定位、哈希表和构造析构入口。禁止仅凭链接成功宣称支持某一类模块。

| 阶段 | 可独立验收的产物 | 通过条件 |
| --- | --- | --- |
| M1 运行期入口 | 函数表、驻留模块表、mlibc 和 Rust 适配、自包含无 TLS 的 .so | 同一程序通过两种语言打开、查找、调用和关闭。验证 C ABI 布局、旧句柄拒绝、线程局部错误、零地址符号、重复打开和最终真实解除映射 |
| M2 依赖与并发 | 授权路径和封存输入、局部作用域、RELRO、构造与析构、地址查询和快照 | 菱形依赖只初始化一次，缺依赖、环、弱符号、同名冲突和越权缓存命中行为可验证。并发打开和回调内关闭无死锁。dladdr 与遍历结果一致 |
| M3 动态 TLS | 统一 provider、早已存在的线程及后建线程、动态 TLS 重定位与析构 | 多线程分别读写 C++ thread_local 与 Rust 夹具，验证 tdata、tbss、超大对齐、TP 恢复、信号、线程退出、TLS 析构延迟卸载和卸载重开。检查最终 ELF 的真实访问模型 |
| M4 生命周期与集成 | 退出清理、fork/exec 边界及双 CLI 符号库 | 验证唯一驻留 loader 的模块、TLS 和析构状态清理；覆盖 fork、exec 成败和进程退出。perf 与 bpf 共享符号库的只读页，各自的可变数据隔离 |

### 9.1 必测失败路径

1. 未封存输入、超出 view、错误架构、损坏 ELF、算术溢出、未知 flags、缺少授权或集合不匹配均在执行构造器前失败。相同库已经加载时再用无权来源请求也必须失败。
2. 在依赖准备、区域预留、映射、重定位、TLS 分配和权限收紧各阶段注入失败。对照操作前后的 VMA、对象引用、DTV、模块表和可执行权限。释放重试成功后回到基线，无 RWX 和悬空引用。
3. 并发首次打开、最后引用释放与重开、构造器重入、线程退出与 TLS 发布、遍历提前返回和回调关闭。检查每实例只构造和析构一次。复用同一虚拟地址时旧 token 和旧 DTV 仍失效，测试禁止调用过期裸指针。
4. 单独验证主映像 loader 初始化失败、模块打开后调用方初始化失败、首个业务调用前关闭和进程退出。区分未提交的资源预留与已提交的 MOVE，检查旧权限不会复活。
5. 验证最后一次外部 close 后仍有 TLS 析构引用的场景。重开发放新句柄但不重复构造，旧句柄查询失败。线程退出触发最后一次析构。覆盖普通 atexit、C++ 全局析构、跨模块回调及析构时再次注册，检查执行顺序和退出后无残留入口。
6. 在 loader 调用、回调嵌套和 CPU 迁移时投递信号，处理器读到当前线程同一个 TCB 和动态 TLS，返回后掩码及线程状态保持一致。取消一个并发等待者，其他调用方仍能获得有效引用。取消所有等待者后不泄漏模块和句柄。
7. 受控内存不足、畸形输入和授权撤销时应用心跳继续。用独立的一次性测试进程验证致命故障边界，外部监督者能区分装载失败和宿主退出。正常服务不得承担破坏性测试。

### 9.2 验证环境

共享逻辑先运行 Linux `cargo test --locked --workspace`，覆盖解析、顺序、引用、并发与错误。结合[现有 self-relocation 与 TLS 探针](../tests/dynamic_linker/)验证实际 ELF，同时检查构建产物的程序头、动态表、导出和重定位。Linux 宿主的 dlopen 只能作行为对照。

NaOS 使用仓库固定 Rust 工具链。若修改 mlibc，先运行 `ninja -C naos/libc/mlibc/build`，再构建完整默认目标。测试通过显式 opt-in 的 `/etc/init.sh` 启动，QEMU 脱离前台运行，读取对应构建目录的 kernel_out.log。每条 guest smoke 诊断同时写入原生日志与 stdout。记录冷启动、重复打开和不同线程数下的装载耗时、峰值 TLS 内存、映射及回收计数。正常 init 不运行验收夹具。
