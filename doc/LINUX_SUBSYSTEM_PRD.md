# NaOS 多进程子系统架构与 Linux 子系统适配 PRD

- 状态：Draft
- 日期：2026-12-30
- 范围：NaOS x86-64 Kernel（通用子系统/Syscall 拦截与 VM/Futex/信号基础原语）、用户态基础服务前置增强（`vfsd`/`ttyd`/`netd`/`udsd`/`naos-obs`）、Linux 子系统运行时与服务（`linux-loader`、`liblinux-rt`、`linuxd`、`linux-procd`、`linux-devd`、`linux-sysfsd`）
- 相关文档：[`ARCHITECTURE.md`](ARCHITECTURE.md)、[`OBJECT_CALL_ADR.md`](OBJECT_CALL_ADR.md)、[`USERSPACE_DYNAMIC_LINKER_ADR.md`](USERSPACE_DYNAMIC_LINKER_ADR.md)、[`VFS_BLOCK_DEVICE_ADR.md`](VFS_BLOCK_DEVICE_ADR.md)、[`MEMORY_OBJECT_SHARING_ADR.md`](MEMORY_OBJECT_SHARING_ADR.md)、[`SPECIAL_DEVICES_AND_IPC_ADR.md`](SPECIAL_DEVICES_AND_IPC_ADR.md)、[`PROCESS_OBSERVATION_ADR.md`](PROCESS_OBSERVATION_ADR.md)、[`TTY_PTY_USERSPACE_ADR.md`](TTY_PTY_USERSPACE_ADR.md)

---

## 1. 背景与设计原则

### 1.1 目标

使 NaOS 微内核支持**按进程维度运行不同执行子系统（Per-Process Subsystem / Personality）**，并以此为基础构建 **Linux x86-64 子系统**，使未经修改的原生 Linux ELF 程序（静态 musl、动态 glibc/musl、BusyBox、Bash、Python、Rust/Go 程序等）能够在 NaOS 上直接运行，并与原生 NaOS 进程和平共存。

### 1.2 核心架构原则

1. **内核保持子系统无关（Personality-Agnostic）**：
   - 绝不向 NaOS 内核塞入 Linux VFS、`/proc`、`/dev`、`ioctl` 分发大 switch 或 400+ 个 Linux syscall。
   - 内核只提供最小化、通用的基础机制：Syscall 用户态折返（Userspace Syscall Dispatch）、完整的 VM/Futex/信号寄存器帧原语、以及只读时间共享页。
2. **双层混合子系统模型（In-Process Runtime + Out-of-Process Daemon）**：
   - **进程内运行时（`liblinux-rt`）**：驻留在 Linux 进程地址空间的受信任区段，负责高频/进程私有语义（Syscall 翻译、进程 FD 表、`brk` 堆、用户态 VMA 镜像、信号帧转换、`epoll` 适配），直接调用 NaOS 原生能力和 NaoIDL IPC，避免每次 syscall 多一次跨进程转发。
   - **进程外守护服务（`linuxd` / `linux-procd` / `linux-devd` / `linux-sysfsd`）**：作为普通 NaOS 原生 Rust 服务运行，负责跨进程共享状态（Linux PID/PGID/SID/UID 树、跨 `fork`/`dup` 的 Open File Description、Linux Rootfs 挂载命名空间）以及 `/proc`、`/dev`、`/sys` 虚拟文件系统。
3. **遵循 NaOS 既有边界约束**：
   - 不在 `bootstrap` 契约中新增子系统专属能力，子系统服务通过 `ServiceDirectory` 发现与授权。
   - 内核就绪模型继续仅暴露 `epoll`，不新增 `wait_many`/`select` 内核 syscall。
   - 大块数据面继续通过 `MemoryObject` 映射传递。

---

## 2. 总体架构

```mermaid
flowchart TB
    subgraph Kernel["NaOS 微内核 (Personality-Agnostic)"]
        KTrap["Userspace Syscall Dispatch\n(RIP 区间拦截 / 寄存器帧折返)"]
        KMM["VM (MAP_FIXED/mremap/COW)\nFutex / 信号完整帧 / 时钟共享页"]
        KCap["Capability / Channel / Epoll / Scheduler"]
    end

    subgraph LinuxProc["Linux 进程地址空间 (Ring 3)"]
        Guest["原生 Linux ELF / ld-linux / glibc / musl\n(syscall 或 zpoline 补丁点)"]
        VDSO["合成 Linux vDSO\n(clock_gettime 等零陷入)"]
        RT["liblinux-rt (进程内运行时)\nSyscall 翻译 / FD表 / brk / 信号 / TLS隔离"]
        Guest -- "1. zpoline 动态补丁直接调用 (快路径)" --> RT
        Guest -- "2. 未补丁 syscall 陷入内核后折返 (兜底)" --> KTrap
        KTrap -- "Userspace Syscall Dispatch" --> RT
    end

    subgraph LinuxDaemons["Linux 子系统用户态服务 (NaOS 原生服务)"]
        LinuxD["linuxd\n(Linux PID/PGID/SID, OpenFileDesc, Mount视图)"]
        ProcD["linux-procd (/proc)\n桥接 naos-obs + linuxd + SystemMetrics"]
        DevD["linux-devd (/dev)\n桥接 vdevd / ttyd / inputd / shmd"]
        SysD["linux-sysfsd (/sys)\n桥接 platformd / pcied / netd"]
    end

    subgraph NaOSCore["NaOS 现有核心服务"]
        VFS["vfsd / ext4d / exfatd / tmpfsd"]
        Net["netd / udsd / fifod"]
        TTY["ttyd / consoled / vdevd"]
    end

    RT -- "NaOS 原生 Syscall / NaoIDL IPC" --> KCap
    RT --> LinuxD
    RT --> VFS
    RT --> Net
    LinuxD --> ProcD
    ProcD --> VFS
    DevD --> TTY
    DevD --> VFS
```

---

## 3. 前置准备工作（必须先于 Linux 子系统落地）

在正式编写 `liblinux-rt` 和 `linuxd` 之前，结合当前代码库现状，**内核侧**与**用户态基础服务侧**有以下必须提前补齐的通用能力。这些改动本身对原生 NaOS 也是正向增强，且不耦合 Linux 特有逻辑。

### 3.1 内核侧前置工作（Kernel Prerequisites）

| 优先级 | 模块 / 文件 | 现状与缺口 | 前置改造内容 |
| :--- | :--- | :--- | :--- |
| **P0** | **Syscall 入口栈保存**<br>[`klib.S`](file:///home/fox/code/naos/naos/src/kernel/arch/klib.S#L127-L140) | 当前 `_sys_call` 假设用户态把 `rsp` 放进 `r10`、第 4 参数放进 `r12`，且直接 `movq %gs:0x8, %rsp; pushq %r10`。原生 Linux `syscall` 会把第 4 参数放 `r10`、用户 `rsp` 留在 `rsp`，直接进入会破坏栈并崩溃。 | 改造 `_sys_call`：在切换内核栈前将真实 `%rsp` 保存到 per-CPU GS scratch（`movq %rsp, %gs:user_rsp_scratch`），或者在入口最前端按当前线程 `syscall_dispatch_mode` 分流，彻底解除对 `r10` 承载 `rsp` 的硬耦合。 |
| **P0** | **Userspace Syscall Dispatch (USD)**<br>[`task.hpp`](file:///home/fox/code/naos/naos/includes/kernel/task.hpp)、[`abi.h`](file:///home/fox/code/naos/naos/include/naos/abi.h) | 内核仅支持固定的 `system_call_table[256]`，无法将非原生 `syscall`（及旧 `int 0x80`）转发给进程内运行时。 | 新增通用 syscall `NA_SYSCALL_SET_SYSCALL_DISPATCH`：在 `process_t`/`thread_t` 上配置白名单代码区间 `[allowed_start, allowed_end)`、用户态分发入口 `dispatch_rip` 与每线程 `trap_stack`。凡来自白名单外的 `syscall`，内核将完整通用寄存器（含 `rax, rdi, rsi, rdx, r10, r8, r9, rcx, r11, rsp`）压入 `trap_stack` 后 `sysretq` 折返至 Ring 3 `dispatch_rip`。 |
| **P0** | **Loader 移交与 `FS_BASE` 解耦**<br>[`image_enter.cc`](file:///home/fox/code/naos/naos/src/kernel/task/image_enter.cc#L50-L96) | `image_enter` 目前强制校验 `thread_pointer` 覆盖 `naos_tls_abi_v1_t` 且必须等于 `thread->tcb`，并绑定 `managed_main_image`。但 Linux 进程启动时 `FS_BASE` 初始为 0，由 `ld-linux`/libc 后续通过 `arch_prctl(ARCH_SET_FS)` 自行安装 Linux TCB（含 `%fs:0x28` 金丝雀）。 | 在 `na_image_enter_frame_t` 中增加 flag（如 `NA_IMAGE_ENTER_FLAG_OPAQUE_TLS`），允许初始 `thread_pointer == 0` 跳过 `naos_tls_abi_v1_t` 校验；确保 `NA_SYSCALL_SET_TCB` 对任意合法用户态规范地址均透明透传为 `FS_BASE` 且在上下文切换/信号返回时完整保存恢复。 |
| **P0** | **VM `MAP_FIXED` 原子覆盖与 `mremap`**<br>[`vm.cc`](file:///home/fox/code/naos/naos/src/kernel/mm/vm.cc#L1768-L1830) | 当前已支持 VMA 拆分（split）与 `MEMORY_RESERVE`/`MEMORY_PROTECT`，但仍需确认/补齐 `MAP_FIXED`（原子替换已有区间映射，glibc `ld.so` 和 Go 运行时重度依赖）及匿名 VMA 的 `mremap` 移动/扩容语义。 | 1. 为 `NA_SYSCALL_MEMORY_MAP` 补齐 `NA_MEMORY_MAP_FIXED` 与 `NA_MEMORY_MAP_FIXED_NOREPLACE` 原子覆盖语义。<br>2. 新增 `NA_SYSCALL_MEMORY_REMAP`（支持匿名映射原地/异地扩容与移动，保留物理页）。 |
| **P1** | **Futex 能力补全**<br>[`syscall/task.cc`](file:///home/fox/code/naos/naos/src/kernel/syscall/task.cc#L132-L281) | 当前 `NA_SYSCALL_FUTEX` 仅实现 `futex_wait(2)` 与 `futex_wake(1)`，且仅按 `(process, va)` 分桶（仅进程内私有），不支持 bitset、requeue、绝对超时及跨进程共享内存 futex。 | 扩展 `NA_SYSCALL_FUTEX`：<br>- 支持 `FUTEX_WAIT_BITSET` / `FUTEX_WAKE_BITSET`、`FUTEX_REQUEUE` / `FUTEX_CMP_REQUEUE`；<br>- 支持绝对截止时间（`CLOCK_MONOTONIC` / `CLOCK_REALTIME`）；<br>- 支持共享模式（按 `MemoryObject + offset` 作为等待键），满足 `PTHREAD_PROCESS_SHARED` 与多进程锁。 |
| **P1** | **信号完整上下文帧与 `sigaltstack`**<br>[`klib.S`](file:///home/fox/code/naos/naos/src/kernel/arch/klib.S#L211-L260)、[`signal.cc`](file:///home/fox/code/naos/naos/src/kernel/signal.cc) | 内核已有 `_sys_iret_ret`（frame `257`）基础，但需要保证用户态信号处理函数能拿到完整的 x86-64 通用寄存器 + SSE/AVX 状态，并支持备用信号栈（`sigaltstack`）和异常信号（`SIGSEGV`/`SIGFPE`/`SIGILL`/`SIGBUS` 携带 `fault_addr` 与 `trapno`）。 | 补全用户态信号上下文 ABI：包含完整 GPR + FPU/XSAVE 状态 + 故障地址 `cr2`，支持 `sigaltstack` 与 `SA_RESTART` 语义，方便 `liblinux-rt` 精确翻译为 Linux `rt_sigframe`。 |
| **P1** | **线程退出清理钩子（`clear_child_tid`）**<br>[`task.cc`](file:///home/fox/code/naos/naos/src/kernel/task.cc) | Linux 多线程（glibc/musl `pthread_join`）依赖内核在线程退出（含异常退出）时将 `clear_child_tid` 指向的 `u32` 清零并 `futex_wake(1)`。 | 在 `thread_t` 上增加可选的 `clear_tid_addr` 字段（通用机制，原生 NaOS 同样可复用），线程终止时执行清零 + futex 唤醒。 |
| **P1** | **只读时钟共享页（vDSO 基础）**<br>[`timer.cc`](file:///home/fox/code/naos/naos/src/kernel/timer.cc)、[`tsc.cc`](file:///home/fox/code/naos/naos/src/kernel/arch/tsc.cc) | NaOS 已具备 TSC 固定点乘数与 KVM pvclock 参数，但尚未以只读共享页暴露给用户态。 | 通过内核发布一个只读 `MemoryObject`（如 `naos://kernel/clock/vdso_data`，带 seqlock 版本号、TSC mul/shift、monotonic/realtime 基准），同时服务原生 NaOS 和 Linux 合成 vDSO。 |
| **P2** | **可选 0 页映射开关（`zpoline` 前置）**<br>[`vm.cc`](file:///home/fox/code/naos/naos/src/kernel/mm/vm.cc) | 默认禁止映射 `0x0` 页以捕获空指针解引用。Phase 4 启用 `zpoline` 动态二进制 Patch 时需要映射 `[0x0, 0x1000)` 作为只读可执行跳板页。 | 增加按进程 opt-in 标志（`NA_PROCESS_ALLOW_ZERO_PAGE`，需明确权限），仅允许映射只读可执行页且严格保持内核 SMAP/用户态边界校验。 |

### 3.2 用户态基础服务前置工作（Userland Prerequisites）

| 优先级 | 服务 / 协议 | 现状与缺口 | 前置改造内容 |
| :--- | :--- | :--- | :--- |
| **P0** | **多子系统 Exec 路由**<br>`ld-naos` / 进程启动路径 | 当前 `PROCESS_EXEC`/`PROCESS_SPAWN` 固定进入 `ld-naos` 装载原生 NaOS ELF。 | 将装载器选择泛化：在启动/exec 时检查 ELF `PT_INTERP` 与 ABI Note（如 `ELFOSABI_LINUX` / `.note.ABI-tag`），按策略分发至 `ld-naos` 或 `linux-loader`；Shebang `#!` 按当前进程的根目录视图解析。 |
| **P0** | **VFS 多视图 / Mount 命名空间**<br>`vfsd`、[`vfs.naidl`](file:///home/fox/code/naos/idl/system/vfs.naidl) | 当前 `vfsd` 仅维护单一全局挂载树。Linux 程序需要独立的 `/`（如 `/lib64/ld-linux-x86-64.so.2`、`/etc/ld.so.cache`、`/proc`、`/dev`、`/sys`），不能污染原生 NaOS 根目录。 | 在 `vfsd` 中支持**多 Mount Namespace / 隔离根视图**（或允许 `linuxd` 持有独立 `vfsd` 视图实例并挂载宿主目录 bind-mount）；补齐 `Directory`/`File` 协议的 `O_PATH`、`O_NOFOLLOW`、`AT_EMPTY_PATH`、`renameat2` 与 `statx` 所需字段（完整 `st_dev/st_ino/st_rdev/st_blocks/ns时间戳`）。 |
| **P0** | **魔术符号链接（Magic Symlink）支持**<br>`vfsd` / `Directory` 协议 | Linux `/proc/self/fd/N`、`/proc/self/exe`、`/proc/self/cwd` 打开时不是简单字符串重定向，而是直接返回目标已打开对象或绕过原路径删除（unlinked file）。 | 在 `Directory` 协议中允许虚拟文件系统 provider 返回“能力直通（capability redirect）”或自定义 open 结果，供 `linux-procd` 实现 `/proc/self/*`。 |
| **P1** | **跨进程共享 Open File Description**<br>`File` / `Stream` 协议或 `linuxd` | 当前 `mlibc` 将 fd 表与偏移量存在进程私有内存；Linux 要求 `fork()` 和 `dup()` 共享文件偏移、状态标志（`O_NONBLOCK`/`O_APPEND`）与 `flock`/`fcntl` 锁。 | 设计共享的 Open File Description 对象（由 `linuxd` 或 `File` 协议的共享会话对象维护游标、flags 与记录锁），进程内 fd 仅保存对该对象的引用及 `FD_CLOEXEC`。 |
| **P1** | **TTY / PTY 协议完备性核对**<br>`ttyd`、`terminal_*.naidl` | Linux 终端程序（`bash`/`vim`/`ssh`/`top`）重度依赖 `termios`、`TIOCGWINSZ`/`TIOCSWINSZ`、前台进程组 `TIOCGPGRP`/`TIOCSPGRP`、控制终端 `TIOCSCTTY` 与 `SIGWINCH`/`SIGHUP`。 | 核对并补齐 `TerminalMaster`/`TerminalSlave`/`TerminalJobControl` 协议字段，确保 `linux-devd` 能将 Linux `ioctl` 无损翻译为 `ttyd` RPC。 |
| **P1** | **网络与 Unix Socket 语义核对**<br>`netd`、`udsd` | Linux 网络程序依赖 `getsockopt`/`setsockopt`（含 `SO_ERROR`、`SO_REUSEADDR`、`TCP_NODELAY`）、`shutdown`、非阻塞 `connect`（`EINPROGRESS`）以及 `AF_UNIX` 的 `SCM_RIGHTS` FD 传递与 `SO_PEERCRED`。 | 核对 `netd`/`udsd` 协议并补齐上述选项与错误码映射；确保 `udsd` 的 `SCM_RIGHTS` 可与 `linuxd` 的 Open File Description 协作传递。 |
| **P1** | **进程观测接口增强**<br>`naos-obs`、`process_observation.naidl` | `/proc/<pid>/maps`、`/proc/<pid>/stat`、`/proc/<pid>/cmdline` 需要读取任意授权进程的 VMA 列表、线程状态与内存/CPU 统计。 | 确认 `ProcessObservation` / `AddressSpace` 协议可导出进程 VMA 列表快照（起始地址、权限、偏移、映射对象标识）及线程级调度统计，供 `linux-procd` 消费。 |
| **P2** | **服务编排与权限隔离**<br>`initd`、`services.toml` | 需要按需拉起 Linux 子系统服务且不影响普通原生启动路径。 | 在 `initd` 中将 `linuxd`/`linux-procd`/`linux-devd`/`linux-sysfsd` 配置为可选/按需服务组，通过最小权限策略授予其所需 `ServiceDirectory` URI。 |

---

## 4. 核心子系统技术设计

### 4.1 Syscall 兼容与动态 Patch 策略

采用 **Layer 1（内核 USD 兜底）+ Layer 2（`zpoline` 惰性动态 Patch）+ Layer 3（合成 vDSO）** 三级协作：

1. **Layer 1：内核 Userspace Syscall Dispatch（100% 正确性保证）**
   - 覆盖所有情况：静态 ELF、动态 `.so`、JIT（V8/JVM/LuaJIT）、Go/Rust 内联汇编、自修改代码、旧 `int 0x80`。
   - 陷入内核后直接切换至线程私有的 Syscall Trap Stack（避开 Linux 128B Red Zone），不查 NaOS syscall 表，直接 `sysretq` 跳入 `liblinux-rt` 的统一入口。
   - `liblinux-rt` 自身代码位于白名单区间内，因此其内部调用 NaOS 原生 syscall 不会被二次拦截。

2. **Layer 2：`zpoline` 惰性动态二进制 Patch（热路径零陷入）**
   - **2 字节等长替换**：将 `syscall`（`0f 05`，2 字节）原地替换为 `callq *%rax`（`ff d0`，2 字节），绝对不破坏紧随其后的分支跳转目标。
   - **0 页跳板**：在 `[0x0, 0x200)` 填充 `nop` 滑梯，`0x200` 放置 `jmp liblinux_rt_zpoline_entry`。调用时 `rax` 即为 Linux syscall 号，CPU 直接从 `0x0 + rax` 滑入 `liblinux-rt`，完全不进 Ring 0。
   - **COW 惰性替换**：首次执行某条 `0f 05` 时由 Layer 1 捕获，`liblinux-rt` 触发该代码页的私有 COW 副本（不污染底层文件 `MemoryObject` 页缓存），将 `0f 05` 改写为 `ff d0` 后恢复只读可执行；后续所有执行均走零陷入快路径。
   - **模式开关**：支持运行期/环境变量关闭 `zpoline`（退化为纯 Layer 1 USD），便于调试空指针解引用。

3. **Layer 3：合成 Linux vDSO**
   - `linux-loader` 映射合成的 `linux-vdso.so.1` 并通过 `AT_SYSINFO_EHDR` 注入 `auxv`。
   - 结合内核只读时钟共享页，纯用户态完成 `clock_gettime`、`gettimeofday`、`time`、`getcpu`。

### 4.2 进程内运行时 `liblinux-rt` 关键设计

- **TLS 绝对隔离**：Linux guest 独占 `FS_BASE`（`%fs`），`liblinux-rt` **绝不使用 `%fs`**。`liblinux-rt` 的线程局部状态通过固定大小对齐的 Syscall Trap Stack 栈顶（`rsp & ~(TRAP_STACK_SIZE - 1)`）直接寻址，零寄存器冲突、零额外 syscall。
- **信号重入保护**：`liblinux-rt` 维护每线程 `in_runtime` 标志。若信号在线程处于 `liblinux-rt` 内部时到达，先记入待处理掩码，待退出 `liblinux-rt` 边界时再向 guest 栈构造 Linux `rt_sigframe` 并投递，防止破坏运行时内部锁。
- **内存与 VMA 镜像**：`liblinux-rt` 维护用户态 VMA 镜像表，实现 `brk`、`mmap`/`munmap`/`mprotect`/`mremap` 语义，并支持向 `linux-procd` 提供 `/proc/self/maps` 数据。

### 4.3 文件系统、`/proc`、`/dev`、`/sys` 语义适配

所有虚拟文件系统均以标准 NaOS `Directory`/`File` NaoIDL 服务挂载在 Linux 专属 VFS 视图中：

- **Linux Rootfs 视图**：通过 `linuxd` 管理的独立挂载表，挂载 Linux 发行版 rootfs（提供 `/lib64/ld-linux-x86-64.so.2`、`/usr`、`/etc`），并按需将 NaOS 宿主目录 bind-mount 到 `/mnt/naos`。
- **`/proc`（`linux-procd`）**：
  - `/proc/self` 与 `/proc/thread-self` 按调用方身份动态解析。
  - `/proc/<pid>/{status, stat, cmdline, environ, maps, limits, fd/, fdinfo/, exe, cwd, root, task/}` 聚合 `linuxd` 与 `naos-obs`。
  - `/proc/{cpuinfo, meminfo, uptime, stat, loadavg, mounts, filesystems, version, sys/...}` 聚合 `SystemInfo`/`SystemStatus`/`Vfs.list_mounts`。
- **`/dev`（`linux-devd`）**：
  - 伪设备：`/dev/{null, zero, full, random, urandom}` 桥接 `vdevd` 与 `NA_SYSCALL_GETRANDOM`。
  - 终端与 PTY：`/dev/tty`、`/dev/console`、`/dev/ptmx`、`/dev/pts/N` 桥接 `ttyd`，在 `liblinux-rt` + `linux-devd` 中完成 `TCGETS`/`TCSETS`/`TIOCGWINSZ`/`TIOCGPGRP`/`TIOCSPGRP` 等 `ioctl` 转换。
  - 共享内存与标准流链接：`/dev/shm`（`tmpfsd`/`shmd`）、`/dev/{stdin, stdout, stderr, fd}` → `/proc/self/fd/*`。
  - 后续扩展：`/dev/fb0`（`framebuffer`）、`/dev/input/event*`（`inputd`）、`/dev/net/tun`（`netd`）。
- **`/sys`（`linux-sysfsd`）**：
  - 提供 glibc/Rust/Go/OpenSSL 依赖的最小只读集合：`/sys/devices/system/cpu/{online, possible, present}`、`/sys/class/net/*`、`/sys/fs/cgroup` 占位。

---

## 5. 分期实施路线与验收标准

| 阶段 | 范围与核心交付项 | 验收标准 |
| :--- | :--- | :--- |
| **Phase 0（前置基建）** | 完成 **§3.1 内核 P0/P1**（`klib.S` `rsp` 解耦、`NA_SYSCALL_SET_SYSCALL_DISPATCH`、`image_enter` 不透明 TLS、`MAP_FIXED`/`mremap`、扩展 `futex`、信号完整帧、时钟共享页）与 **§3.2 用户态 P0**（多子系统 exec 路由、`vfsd` 多根视图与 magic symlink）。 | 原生 NaOS 全量启动与现有 smoke 测试零回归；新增内核 USD 单元测试验证区间外 `syscall` 精确折返至用户态 handler 且不破坏寄存器与 Red Zone。 |
| **Phase 1（MVP 静态 ELF）** | 实现 `linux-loader` + `liblinux-rt`（纯 Layer 1 USD）+ 合成 vDSO；实现约 35 个核心 Linux syscall（`read`/`write`/`openat`/`close`/`fstat`/`brk`/`mmap`/`munmap`/`mprotect`/`arch_prctl`/`set_tid_address`/`exit_group`/`clock_gettime`/`getrandom`/基础 `ioctl`）。 | 在 NaOS 上直接运行未修改的 Linux x86-64 静态 musl `hello` 与静态 Linux `busybox`（`ls`/`cat`/`echo`/`sh`）。 |
| **Phase 2（动态链接与多进程/线程）** | 支持 `ld-linux-x86-64.so.2` 动态装载、`fork`/`clone`/`execve`/`wait4`、`futex`、`rt_sigaction`/`rt_sigreturn`、`pipe2`/`dup3`/`fcntl`/`epoll`；上线 `linuxd`（Linux PID 树、共享 Open File Description、Linux Rootfs 挂载视图）。 | 跑通动态链接 glibc `bash`、GNU `coreutils`、多线程 `pthread` 测试程序与 `python3`。 |
| **Phase 3（`/proc`、`/dev`、`/sys` 与网络）** | 上线 `linux-procd`、`linux-devd`（含 `ttyd` `termios` 桥接）、`linux-sysfsd`；补齐 `socket`/`connect`/`bind`/`accept4`/`sendmsg`/`recvmsg`（含 `SCM_RIGHTS`）对接 `netd`/`udsd`。 | 在 Linux 子系统内运行 `ps`/`top`/`free`（读 `/proc`）、交互式 `vim`/`less`（依赖 PTY `termios`）以及 `curl`/本地 Unix Socket 服务。 |
| **Phase 4（性能优化）** | 启用内核 `NA_PROCESS_ALLOW_ZERO_PAGE` 与 `liblinux-rt` 的 `zpoline` 惰性动态二进制 Patch；完善热路径缓存。 | `getpid`/`clock_gettime`/`read` 等高频 syscall 延迟显著下降（消除 Ring 0 折返开销），且支持通过开关回退到纯 USD 调试模式。 |

---

## 6. 风险与非目标

### 非目标（Out of Scope）
- 不兼容 32 位 x86（IA-32）Linux 程序（仅面向 x86-64 ELF64）。
- 不在第一阶段追求容器级安全沙箱（如 seccomp-bpf、Linux cgroups v2 资源配额、user namespace 提权隔离）；进程内 `liblinux-rt` 属于协作式兼容层，强隔离场景未来可演进为类似 Starnix 的进程外 Restricted Mode。
- 不兼容 Linux 内核模块（`.ko`）、`io_uring`、完整 `eBPF` 或 KVM 嵌套虚拟化。

### 主要风险
1. **x86-64 ABI 细节长尾**：如 `rseq`（glibc 2.35+ 启用，初期需返回 `ENOSYS` 让 glibc 优雅降级）、`clone3`（初期返回 `ENOSYS` 降级到 `clone`）、`statx`/`openat2` 等新 syscall 的版本降级策略需在 `liblinux-rt` 中统一明确。
2. **`zpoline` 与空指针调试冲突**：映射 0 页后 guest 空指针解引用不再触发 `SIGSEGV`，因此必须保留纯 Layer 1 USD 模式作为默认开发/调试开关。
3. **跨进程信号与阻塞 I/O 中断（`EINTR`/`SA_RESTART`）**：`liblinux-rt` 阻塞在 NaOS `epoll_wait` 或 IPC 调用时收到信号，需保证返回 `NA_STATUS_INTERRUPTED` 并按 Linux `SA_RESTART` 标志决定自动重试或返回 `-EINTR`。

---

## 7. Phase 0 前置改造详设（内核 ABI / 汇编 / 用户态契约草案）

本节将第 3 节中的 P0/P1 前置项细化为可直接排期实施的 ABI、寄存器帧、汇编入口与状态机规格。

### 7.1 `cpu_t` 与 `klib.S` Syscall 入口改造

#### 7.1.1 `arch::cpu::cpu_t` 布局扩展（[`arch/cpu.hpp`](file:///home/fox/code/naos/naos/includes/kernel/arch/cpu.hpp)）

现有 GS 偏移约定：`%gs:0x0` = `id`，`%gs:0x8` = `kernel_rsp`，`%gs:0x10` = `user_data`（即当前 `thread_t *`）。在 `cpu_t` 尾部追加两个汇编快速访问字段（并用 `static_assert(offsetof(...))` 固定偏移）：

```cpp
// 追加到 arch::cpu::cpu_t：
u64 user_rsp_scratch = 0;        // 进入 _sys_call 时暂存真实用户态 %rsp
u64 usd_active_flags = 0;        // 调度切换线程时同步缓存：bit0 = USD 已启用，bit1 = 保留原生 r10=rsp 兼容模式
```

> **向后兼容策略**：
> - 原生 NaOS 进程（`usd_active_flags == 0`）仍可兼容旧用户态 `r10 = user_rsp, r12 = arg4` 约定，或者逐步迁移 mlibc/Rust `naos-sys` 放弃 `r10` 传栈后统一使用 `user_rsp_scratch`。
> - 启用了 USD（`bit0 == 1`）的进程，入口**永远**以 `%gs:CPU_USER_RSP_SCRATCH` 作为真实用户态 `rsp`，且完整保留 `r10` 与 `r12`。

#### 7.1.2 `_sys_call` 分流逻辑草案（[`klib.S`](file:///home/fox/code/naos/naos/src/kernel/arch/klib.S#L131-L240)）

```asm
.globl _sys_call
_sys_call:
    cli
    cld
    swapgs
    # 1. 先保存真实用户态 RSP，绝不假设 r10 存了 RSP
    movq %rsp, %gs:CPU_USER_RSP_SCRATCH
    movq %gs:0x8, %rsp                  # 切换到当前线程内核栈

    # 2. 快速检查是否启用 Userspace Syscall Dispatch (USD)
    testq $1, %gs:CPU_USD_ACTIVE_FLAGS
    jnz _sys_call_usd_check

_sys_call_native:
    # 原生 NaOS 路径（保持现有压栈布局与 r10/r12 兼容）
    subq $0x8, %rsp                     # ss
    pushq %r10                          # 原生约定 user rsp（未来可统一改为 CPU_USER_RSP_SCRATCH）
    ...                                 # 现有 _sys_call 主体不变

_sys_call_usd_check:
    # 此时 %rcx = 用户态 syscall 下一条指令 RIP，%r11 = 用户态 RFLAGS
    # 压入完整通用寄存器保存帧（含真实 user_rsp = %gs:CPU_USER_RSP_SCRATCH）
    subq $0x8, %rsp                     # ss
    pushq %gs:CPU_USER_RSP_SCRATCH      # 真实 user rsp
    subq $0x28, %rsp                    # 对齐 regs_t 布局
    pushq %rax
    subq $0x8, %rsp                     # func
    movq %es, %rax; pushq %rax
    movq %ds, %rax; pushq %rax
    pushq %rbp; pushq %rdi; pushq %rsi; pushq %rdx; pushq %rcx
    pushq %rbx; pushq %r8;  pushq %r9;  pushq %r10; pushq %r11
    pushq %r12; pushq %r13; pushq %r14; pushq %r15
    movq $256, 0x90(%rsp)

    # 调 C++ 判定函数：bool naos_usd_try_redirect(regs_t *regs)
    # - 若 RIP ∈ [allowed_start, allowed_end) 且 selector == ALLOW：返回 false，继续走原生 syscall
    # - 否则：在用户态 trap_stack 上写入 na_usd_frame_t，修改 regs->rcx = entry_rip，
    #         regs->rsp = trap_frame_ptr，regs->rdi = trap_frame_ptr，返回 true
    movq %rsp, %rdi
    callq naos_usd_try_redirect
    testb %al, %al
    jnz _sys_ret_usd                    # 直接恢复并 sysretq 到 liblinux-rt::entry_rip

    # 白名单内的 liblinux-rt 发起的原生 NaOS syscall：
    # 沿用正常 SSE 保存、记账、system_call_table 分发与 _sys_ret
    jmp _sys_call_native_body
```

**关键安全约束**：
- `naos_usd_try_redirect` 写入用户态 `trap_stack` 时必须走 `usercopy::copy_to`（开启 `sti` 或在页错误安全区处理）；若 `trap_stack` 溢出/不可写，则向当前线程投递 `SIGSEGV`（禁止内核 panic）。
- `sysretq` 前必须校验 `entry_rip` 与 `trap_frame_ptr` 均为规范低半区用户地址（`(addr >> 47) == 0`），防止 Intel `sysret` 非规范地址 `#GP` 漏洞。
- 对 `int 0x80`（旧 32/64 位混合或手写汇编）：若进程启用 USD，在 IDT `0x80` 异常入口同样调用 `naos_usd_try_redirect`（标记 `origin = NA_USD_ORIGIN_INT80`），直接通过 `iretq` 折返。

---

### 7.2 `NA_SYSCALL_SET_SYSCALL_DISPATCH` ABI 草案（[`naos/include/naos/abi.h`](file:///home/fox/code/naos/naos/include/naos/abi.h)）

新增 syscall 号（紧接 `NA_SYSCALL_SET_THREAD_NAME = 64`）：

```c
#define NA_SYSCALL_SET_SYSCALL_DISPATCH 65

enum {
    NA_USD_MODE_DISABLE = 0,
    NA_USD_MODE_ENABLE  = 1,
};

enum {
    NA_USD_FLAG_TRAP_INT80     = (1u << 0), // 同时拦截 int 0x80
    NA_USD_FLAG_PER_THREAD_STK = (1u << 1), // 使用当前线程独立 trap_stack
};

enum {
    NA_USD_ORIGIN_SYSCALL = 0,
    NA_USD_ORIGIN_INT80   = 1,
};

typedef struct na_syscall_dispatch_config_v1 {
    uint32_t struct_size;
    uint32_t mode;              // NA_USD_MODE_DISABLE / ENABLE
    uint32_t flags;
    uint32_t reserved0;
    uint64_t entry_rip;         // liblinux-rt 分发入口地址（Ring 3）
    uint64_t allowed_start;     // 白名单代码段起始（含），通常是 liblinux-rt .text
    uint64_t allowed_end;       // 白名单代码段结束（不含）
    uint64_t trap_stack_base;   // 当前线程专用 trap stack 基址（页对齐）
    uint64_t trap_stack_size;   // 建议 >= 64 KiB，且为 2 的幂便于 rsp 掩码取线程上下文
    uint64_t selector_addr;     // 可选：指向用户态 uint8_t（0=ALLOW, 1=BLOCK），为 0 表示仅按区间判定
} na_syscall_dispatch_config_v1_t;

// 内核压入 trap_stack 顶部交给 liblinux-rt 的寄存器快照（16 字节对齐）
typedef struct na_usd_frame_v1 {
    uint32_t struct_size;
    uint32_t origin;            // NA_USD_ORIGIN_SYSCALL / INT80
    uint64_t rax;               // Linux syscall nr；返回时由 runtime 写回返回值
    uint64_t rdi;               // arg0
    uint64_t rsi;               // arg1
    uint64_t rdx;               // arg2
    uint64_t r10;               // arg3（Linux 第 4 参数）
    uint64_t r8;                // arg4
    uint64_t r9;                // arg5
    uint64_t rbx;
    uint64_t rbp;
    uint64_t r12;
    uint64_t r13;
    uint64_t r14;
    uint64_t r15;
    uint64_t rip;               // syscall 指令之后的返回地址（原 rcx）
    uint64_t rflags;            // 原 r11
    uint64_t rsp;               // 原始用户态栈指针（避开 128B red zone）
} na_usd_frame_v1_t;
```

**继承与重置语义**：
- **`fork()`**：子进程完整继承父进程的 `entry_rip`、`[allowed_start, allowed_end)` 与当前线程 `trap_stack` 配置（COW 副本生效）。
- **`clone()`（创建新线程）**：新线程初始继承进程级 `[allowed_start, allowed_end)` 与 `entry_rip`，但由 `liblinux-rt` 在新线程启动 trampoline（位于白名单内）分配独立 `trap_stack` 后调用 `NA_SYSCALL_SET_SYSCALL_DISPATCH(NA_USD_FLAG_PER_THREAD_STK)` 绑定，再切入 Linux guest 线程函数。
- **`exec()`**：`NA_SYSCALL_PROCESS_EXEC` 成功提交时**自动重置** `mode = NA_USD_MODE_DISABLE`，保证 Linux 进程 `exec` 原生 NaOS 程序时无残留拦截。

---

### 7.3 `image_enter`、`VM`、`Futex`、信号与时钟页细节

#### 7.3.1 `NA_SYSCALL_IMAGE_ENTER` 不透明 TLS 标志（[`image_enter.cc`](file:///home/fox/code/naos/naos/src/kernel/task/image_enter.cc#L34-L97)）
- 新增 `NA_IMAGE_ENTER_FLAG_OPAQUE_TLS = (1u << 0)`。
- 携带该标志时：
  - 允许 `frame.thread_pointer == 0`（内核将 `FS_BASE` 置 0，不校验 `naos_tls_abi_v1_t`）；
  - 或允许任意 16 字节对齐的规范用户地址（仅校验 `is_user_space_pointer`，不假设 `naos_tls_abi_v1_t` 布局）。
- 原生 `ld-naos` 继续传 `flags = 0`，保持原有严格校验不变。

#### 7.3.2 VM `MAP_FIXED` 与 `NA_SYSCALL_MEMORY_REMAP`（[`data_plane.cc`](file:///home/fox/code/naos/naos/src/kernel/syscall/data_plane.cc#L28-L120)、[`vm.cc`](file:///home/fox/code/naos/naos/src/kernel/mm/vm.cc)）
- **`NA_SYSCALL_MEMORY_MAP` 扩展 flags**：
  - `NA_MEMORY_MAP_FIXED = (1u << 8)`：在 `vma.get_lock()` 写锁下原子拆分/卸载 `[hint, hint + length)` 内的重叠 VMA 后建立新映射（TLB shootdown 一次完成）。
  - `NA_MEMORY_MAP_FIXED_NOREPLACE = (1u << 9)`：若 `[hint, hint + length)` 有重叠则直接返回 `NA_STATUS_RESOURCE_EXHAUSTED`（映射为 Linux `EEXIST`）。
  - **W^X 策略注意**：当前 `data_plane.cc:41` 禁止 `WRITE | EXEC` 同开。
    - `zpoline` 动态 Patch 严格遵守 W^X（`R|W` → 写 2 字节 → `R|X`），无需破坏 W^X。
    - 针对 Linux JIT 程序（V8/JVM/libffi）显式请求 `PROT_READ|PROT_WRITE|PROT_EXEC` 的场景，可在 `process_t` 上预留按策略授权的 `allow_rwx` 标志（默认关闭，仅对明确授权的 Linux 进程开启）。
- **新增 `NA_SYSCALL_MEMORY_REMAP = 66`**：
  - 参数帧：`{ struct_size, old_address, old_size, new_size, flags (MAYMOVE | FIXED), new_address_hint, out_address }`。
  - 初期仅需支持匿名私有 VMA（覆盖 glibc `malloc` 与 Go/Python 扩容场景）：在 VMA 锁下迁移页表项（PTE move + TLB flush），避免物理页内容拷贝。

#### 7.3.3 `NA_SYSCALL_FUTEX` 扩展（[`syscall/task.cc`](file:///home/fox/code/naos/naos/src/kernel/syscall/task.cc#L132-L281)）
- 将现有 `futex_op` 扩展为完整掩码协议：
  - `NA_FUTEX_WAIT (2)` / `NA_FUTEX_WAKE (1)`（保留原值兼容）
  - `NA_FUTEX_WAIT_BITSET (3)` / `NA_FUTEX_WAKE_BITSET (4)`（在 waiter 节点增加 `u32 bitset`，唤醒时检查 `(waiter.bitset & wake_bitset) != 0`）
  - `NA_FUTEX_CMP_REQUEUE (5)`（校验 `*uaddr == val3`，唤醒至多 `val` 个，将其余至多 `val2` 个 waiter 原子迁移到 `uaddr2` 桶）
  - 标志位：`NA_FUTEX_SHARED = (1u << 8)`（通过 `vma` 解析底层 `(memory_object *, offset)` 作为跨进程共享键）、`NA_FUTEX_ABS_TIMEOUT = (1u << 9)`、`NA_FUTEX_CLOCK_REALTIME = (1u << 10)`。
- 线程退出清理：在 `thread_t` 增加 `u64 clear_child_tid_va`，由新 syscall 或 `clone` 参数设置；`task::exit_thread` 在释放地址空间前写入 `0` 并调用 `futex_wake(clear_child_tid_va, 1)`。

#### 7.3.4 信号帧补齐（[`signal_frame.hpp`](file:///home/fox/code/naos/naos/includes/kernel/signal_frame.hpp#L78-L110)）
NaOS 现有 `signal_frame::ucontext_t` 已与 Linux x86-64 `gregs[23]` 完全对齐（1016 B `frame_t`），Phase 0 只需补齐 3 处缺口：
1. `signal_frame::capture` 第 107 行目前硬编码 `g[reg_cr2] = 0`，需传入实际页故障 `cr2` 地址并同步填充 `siginfo_t` 的 `si_addr`。
2. 增加 `NA_SYSCALL_SIGALTSTACK = 67`（维护每线程 `alt_stack_base/size/flags`，投递带 `SA_ONSTACK` 的信号时切至备用栈）。
3. 确认 `NA_SYSCALL_SIGACTION` 支持 `SA_RESTART` / `SA_ONSTACK` / `SA_SIGINFO` 标志透传。

#### 7.3.5 只读时钟共享页（`naos://kernel/clock/vdso_data`）
内核在启动完成时钟源选择后创建一个 1 页只读 `MemoryObject`（注册到 `ServiceDirectory`），布局如下：

```c
typedef struct na_clock_vdso_data_v1 {
    uint32_t version;           // 1
    uint32_t seq;               // 偶数稳定，奇数写入中（seqlock）
    uint32_t clock_source;      // 0=fallback_syscall, 1=tsc, 2=kvm_pvclock
    uint32_t tsc_shift;
    uint64_t tsc_mul;           // cycles -> ns 定点乘数
    uint64_t base_cycles;       // 基准 TSC 值
    uint64_t mono_base_ns;      // 基准单调时间（ns）
    int64_t  realtime_offset_ns;// realtime = mono + realtime_offset_ns
    uint64_t coarse_mono_ns;    // 粗粒度单调时间（供 CLOCK_MONOTONIC_COARSE）
} na_clock_vdso_data_v1_t;
```

当 `clock_source == 0`（如 PIT 退化模式）时，合成 vDSO 自动退化回 `NA_SYSCALL_CLOCK_GET`；TSC/pvclock 模式下纯用户态 `rdtsc` + seqlock 即可完成纳秒级计时。

---

### 7.4 用户态 Phase 0 契约细化（`vfsd` 与 Exec 路由）

1. **多子系统 Exec 识别顺序（避免误判）**：
   - 检查魔数 `#!` → 在当前进程根视图内展开解释器路径后重新识别；
   - 检查 ELF64 `e_machine == EM_X86_64`：
     1. 存在 `PT_INTERP`：若为 `/lib/ld-naos.so` → **Native**；若匹配 `ld-linux*` / `ld-musl*` → **Linux**；
     2. 无 `PT_INTERP`（静态 ELF）：检查 `PT_NOTE`（存在 `NT_NAOS_*` → **Native**；存在 `NT_GNU_ABI_TAG` 且 `os == GNU_OS_LINUX` 或 `EI_OSABI == ELFOSABI_LINUX` → **Linux**）；
     3. 若均无特征（如极简手写静态 musl ELF）：按**调用方当前子系统继承**（Linux 进程内启动默认走 Linux，NaOS 进程内启动默认走 Native，可通过显式包装命令 `/bin/linux-run` 强制指定）。
2. **`vfsd` 多根视图（Mount Namespace）最小实现**：
   - 不必一次性做复杂内核级 clone namespace；Phase 0 在 `vfsd` 内支持**命名视图（`Vfs.open_namespace(name)` 或多实例化 `vfsd` 挂载树）**：
     - `default` 视图：现有 NaOS 根树；
     - `linux` 视图：以 Linux rootfs 为 `/`，在其下挂载 `linux-procd`（`/proc`）、`linux-devd`（`/dev`）、`linux-sysfsd`（`/sys`）、`tmpfsd`（`/tmp`、`/dev/shm`），并将 NaOS 宿主指定目录 bind-mount 到 `/mnt/naos`。
   - **Magic Symlink 契约**：在 `Directory.open` / `resolve` 响应中允许返回 `OPEN_REDIRECT_CAPABILITY`（直接携带目标 `File`/`Directory` 能力句柄），避免 `/proc/self/fd/N` 走二次字符串路径查找。

