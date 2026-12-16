# ADR：Rust Native Userland Compiler TLS ABI

- 状态：Accepted；主程序静态 TLS、loader/DSO 动态 TLS 与 C++/mlibc 联合 smoke 已实现；Rust `std` 的完整线程局部接口仍受其独立支持范围约束
- 日期：2026-08-18
- 决策者：NaOS kernel / Rust native runtime 维护者
- 关联：[Rust Native Userland ADR](RUST_NATIVE_USERLAND_ADR.md)、[总体架构](ARCHITECTURE.md)

## 1. 背景

NaOS 的 Rust 原生程序可独立于 mlibc 运行。内核先启动 `ld-naos`，由它装载主程序、
建立初始 TLS 并在 auxv 中传递程序头位置。内核调度路径保存每个
线程的 `tcb`，在 user entry 和 context switch 时把它写入 FS base；native `clone(entry, arg,
tcb)` 已在 child 执行第一条用户指令前安装传入的 TCB。

此前的 `naos-runtime::ThreadLocal<T>` 是 32 个固定 16-byte slot 的 runtime helper；它不能代替
compiler TLS。当前 Rust-only vertical slice 已通过真实 `#[thread_local]`、唯一 `PT_TLS`、`.tdata`
复制、child isolation 和 QEMU cold boot 验收；fixed-slot API 仍只作为迁移期 smoke helper 保留。

主程序使用真正的静态 compiler TLS；驻留 loader 和共享对象的动态 TLS 由同一 provider 管理。
nightly `#[thread_local]` 可用于受支持的 TLS 模型；`std::thread_local!` 的完整 API 仍取决于 NaOS
Rust `std` 的支持范围。

这不表示 C++/mlibc 不能支持 `thread_local`。mlibc 的 x86-64 `get_current_tcb()` 同样从
`%fs:0` 读取 `Tcb *`，且其 `Tcb` 已对 self pointer、DTV pointer、stack canary（`fs:0x28`）和
cancel bits 固定了偏移。若 Rust 与 mlibc 分别定义 TCB，任一方都会误读另一方的 FS-relative
状态；因此本 ADR 将 TLS/TCB layout 提升为 NaOS 公共 ABI，而不是 Rust 私有实现细节。

## 2. 决策

NaOS 使用 **System V AMD64 TLS Variant II**。主程序最多有一个静态 `PT_TLS` 模块。
加载器及共享库的动态 TLS 由 [动态链接器](USERSPACE_DYNAMIC_LINKER_ADR.md) 管理。

```text
low address
  [ static TLS image: .tdata copy + .tbss zero ]
                                                   <- TLS block ends at TP
  [ TCB: self pointer at FS:0, runtime metadata ]  <- TP = %fs.base
high address
```

- `FS.base` 等于 Thread Pointer（TP）与 TCB 起始地址；`%fs:0` 是 TCB 的 self pointer。
- `.tdata` 从 ELF `PT_TLS` template 复制，`filesz..memsz` 清零；应用 TLS symbol 的 offset 只由
  linker 与 `PT_TLS` contract 决定，runtime 不使用固定 slot 编号解释它。
- TLS image 和 TP 的对齐由 `PT_TLS.p_align` 与 16-byte TCB alignment 的最大值决定；p_align 必须
  是非零 power of two，且不超过发布时的 `NAOS_TLS_MAX_ALIGN`。runtime 保留 TLS image 的
  ELF-required congruence，不能只把 TCB 随意放在 mapping 尾部。
- `naos_tls_abi_v1` 是 Rust runtime、mlibc CRT 和任何未来 language runtime 共用的
  template/layout/TCB contract。每个进程只能有一个 TLS allocator/initializer；kernel 只保存、
  验证和装载 FS base，不解码 TLS bytes、语言 value、DTV 或 destructor。
- target 已设置 `has-thread-local=true` 与 `singlethread=false`。每次变更仍必须有实际 `PT_TLS`
  smoke；单改 target JSON 不构成 TLS support，smoke 失败必须在发布前修复或回退该开关。

### 2.1 `naos_tls_abi_v1` 公共 TCB 前缀

TP 以下是 static TLS image；TP 及以上是 TCB。以下前缀是 ABI，必须同时由 `naos-runtime` 和
mlibc 初始化、保持并用 C++/Rust `static_assert`/layout test 锁定：

| 相对 `%fs` 偏移 | 字段 | 规则 |
| --- | --- | --- |
| `0x00` | `self_pointer` | 必须等于 TP；Rust 与 mlibc 都通过它取得当前 TCB。 |
| `0x08` / `0x10` | `dtv_size` / `dtv_pointer` | 由唯一 TLS provider 管理静态主模块及动态模块的 DTV；不得为 Rust 与 mlibc 各建一份。 |
| `0x18` / `0x1c` | `tid` / `did_exit` | 供 native/compat thread lifecycle 共享；不作为 capability identity。 |
| `0x28` | `stack_canary` | 保留 mlibc/GCC x86-64 的固定 ABI offset。 |
| `0x30` | `cancel_bits` | 保留 mlibc thread/cancellation 使用的固定 ABI offset。 |

mlibc 的 `Tcb` 可以在此前缀后追加其 pthread、cleanup 和 `__cxa_thread_atexit` 状态；Rust-only
进程可以只分配公共前缀及 Rust 所需扩展。若一个静态 executable 同时链接 Rust 与 mlibc，必须
通过共同的 TLS provider 分配一份至少容纳 mlibc `Tcb` 的 block，并由 provider 统一初始化前缀。
禁止两个 runtime 各自调用 `set_tcb` 或分别分配 TLS。

## 3. 初始化与线程方案

### 3.1 初始线程

主线程从首次使用 mimalloc 到目标程序入口始终使用同一个 TP。

1. ld-naos 在堆分配前读取目标 ELF 的程序头，按唯一的 `PT_TLS` 计算大小和对齐。
2. 按 Variant II 分配清零的静态 TLS 和 TCB，写入 self pointer 并安装 FS.base。
   loader 的 GD TLS 直接映射到最终地址，首次堆分配和后续模块查询使用同一块存储。
3. 目标映像重定位后复核 TLS 布局，复制 `.tdata`，保留清零的 `.tbss`。
   `image_enter` 校验 TP 与当前线程一致，保留 FS.base。
4. Rust runtime 校验并采用现有 TCB；mlibc 在同一地址初始化自己的 DTV、pthread 和析构扩展。
   两者都不得调用 `set_tcb` 替换目标 TP。

无 `PT_TLS` 的主程序仍获得 TCB，供线程管理和动态 TLS 查询使用。

mlibc CRT 使用 loader 准备的 discovery、copy/zero 和 alignment 结果；它只能在公共前缀
ready 后原位初始化 mlibc extension 和 C++ 运行时。C++ `thread_local` 的 destructor 注册、执行顺序
及 `__cxa_thread_atexit` 由 mlibc extension 管理，但不能改变 TP 或 static TLS image 的位置。

### 3.2 子线程

`spawn` 从初始线程保存的 immutable TLS template descriptor 创建独立 TLS/TCB：

1. 分配并按同一 layout 初始化 TLS image/TCB，再创建独立 child stack 与 join state。
2. 将 TP 作为第三个参数传给 native `clone`；kernel 在 child first user entry 前设置线程 TCB/FS。
3. child trampoline 只校验当前 TP/`%fs:0`；它不应把“调用 `set_tcb` 后再开始”作为正确性前提。
4. child 发布 result、以 futex 唤醒 joiner，然后走无 TLS reference 的 exit tail。TLS mapping 的
   unmap 与 `_s_exit_thread` 必须相邻且不可返回，或由明确的 reaper 回收；禁止 unmap 后继续执行
   普通 Rust cleanup。

main process 退出时由进程地址空间销毁回收 main-thread TLS。join state 不在即将解除映射的 TLS
block 中，故 joiner 不会保留指向 child TLS 的引用。

### 3.3 受支持和不受支持的 Rust 表面

| 支持 | 不支持 |
| --- | --- |
| `ET_DYN` 主程序的 nightly `#[thread_local]`、C++/mlibc `thread_local`、主程序 local-exec TLS、native `spawn` 线程隔离、loader/DSO 的 global-dynamic TLS 与多 module DTV；Rust `std` 的 `thread_local!`/`thread` smoke 范围 | 固定地址 `ET_EXEC`、旧静态可执行文件接入、未由 NaOS 支持范围覆盖的标准库接口 |
| mlibc 管理 C++ TLS destructor；Rust runtime 管理其 TLS key 析构；TLS block 由唯一 provider 创建与回收 | panic unwind、两个独立 TLS allocator/TCB layout |

`ThreadLocal<T>` fixed-slot API 只在迁移期保留给现有 smoke；它不是 stable compiler-TLS SDK contract，
后续应删除或降为不暴露 TLS layout 的内部测试工具。

## 4. 后果

### 正面

- Rust 编译器可生成真实 TLS relocation，应用不再被 16-byte/32-slot runtime helper 限制。
- kernel 保持 language-neutral：它只处理 address-space ownership 和 FS-base context switch。
- 主程序使用固定的 TP 相对偏移，访问静态 TLS 时无需查询动态模块表。

### 代价与限制

- early startup、allocation、template copy 与 exit tail 必须严格避免 TLS reference；这要求 assembly
  边界和 `objdump`/ELF 检查。
- 每个线程都复制完整 static TLS image；大 TLS 会提高 spawn 的内存和时间成本，因此 TLS size 有
  明确 hard limit。
- mlibc 必须改为遵守 `naos_tls_abi_v1`；这会把它现有 x86-64 TCB prefix 变成受版本管理的公共
  契约。Rust-only 与 mlibc-only 程序可各自拥有 extension；混合 executable 必须接入共同 provider。
- 这不是完整 Rust `std` port；`std::thread_local!` 及相关线程 API 只在 NaOS 已实现并验证的范围内可用。

## 5. 验收与回滚门槛

在 target JSON 已启用 compiler TLS 后必须持续通过：

1. Rust 主程序使用 `#![feature(thread_local)]` 与至少一个 `#[thread_local] static`；最终主程序为
   `ET_DYN` 并带 `/bin/ld-naos` interpreter。共享对象的动态 TLS relocation 由 loader 处理。
2. 主线程写入值 A、child 写入值 B；join 后主线程仍读到 A。重复 spawn/join 不能复用旧 TLS bytes。
3. 负向测试覆盖 multiple `PT_TLS`、坏 `p_align`、`filesz > memsz`、overflow、size-limit、map failure、
   `set_tcb` failure、clone failure、child early exit 与 join/drop race。
4. QEMU cold boot 连续运行 TLS smoke；serial log 无 kernel fault，thread exit 后无残留 wait state
   或 user mapping leak。
5. C++/mlibc TLS smoke 与 Rust TLS smoke 分别和联合运行；验证公共 TCB prefix offset、主/child
   isolation、DSO 动态 TLS、C++ destructor、join/detach 回收与 Rust 无 destructor 的退出顺序。
6. 通过 C++ kernel tests 和 Rust tests 验证行为；不得用 Python 源码扫描代替 ABI/TLS 测试。

任何一项失败都是发布阻断项：必须修复 implementation，或将 target 回退为
`has-thread-local=false` 与 `singlethread=true`，仅保留已经可验证的 fixed-slot helper；不得向应用
宣称 compiler TLS 可用。
