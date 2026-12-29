# NaOS Rust Userspace 生态与标准库补全 PRD

## 1. 背景与目标

NaOS 已基于自研 Rust 分支（`naos/third_party/rust-naos`，基于 Rust 1.97.1）构建了原生能力模型之上的 `std` PAL 层，覆盖了 `alloc`、`args`、`env`、`fd`、`fs`、`io`、`net`、`pipe`、`process`、`random`、`stdio`、`sync`（futex）、`thread`、`thread_local` 与 `time` 等主干模块，并已支撑 `initd`、`vfsd`、`ext4d`、`netd`、`authd`、`uutils/coreutils` 等原生用户态程序运行。

但随着更多现代 Rust 开源软件与工具链逐步向 NaOS 迁移，当前 `std` 与编译工具链仍存在一批影响正确性、并发性能与第三方 crate 零修改编译的 **P0 / P1 缺口**。本 PRD 规划系统性地补全 Rust 标准库（`rust-naos`）、`std::os::naos` 扩展面、内置编译器 target、Unwinding / Backtrace 以及紧邻 `std` 的基础生态层。

### 与现有文档的边界划分（避免重复）

- **`mio::net`、`tokio::net` 与 `getrandom` custom backend** 已在 [`USERSPACE_SSHD_PRD.md`](USERSPACE_SSHD_PRD.md) 中规划与交付，本 PRD **不再重复覆盖**，但与其形成互补：本 PRD 补齐 `available_parallelism`、`canonicalize`、文件锁、UDS、unwinding、内置 target 等基础能力，使 `tokio` 多线程调度、`russh` 之外的各类 CLI/服务/测试框架均可受益。
- **动态链接器与 TLS 模型** 已由 [`USERSPACE_DYNAMIC_LINKER_ADR.md`](USERSPACE_DYNAMIC_LINKER_ADR.md) 与 [`RUST_NATIVE_TLS_ADR.md`](RUST_NATIVE_TLS_ADR.md) 定义，本 PRD 复用其既有契约。

### 核心目标

1. **消除 P0 隐蔽缺陷与关键 API 空白**：修复 `std::env::consts` 空值问题，补齐 `available_parallelism`、自定义线程栈、`fs::canonicalize`、文件锁（`File::lock*`）、`home_dir`、`current_exe`、`hostname` 及负时间戳支持。
2. **完善 `std::os::naos` 扩展与原生 UDS**：复用 `naos://system/uds` 与 `File.pread`/`pwrite` 等已有 IDL 能力，提供与 Unix 生态对齐的 `std::os::naos::{fs, io, net, process}` 扩展 trait，显著降低移植 crates.io 库的改造成本。
3. **打通一等公民工具链体验（P1）**：将 `x86_64-unknown-naos` 正式内置进 `rustc_target`，并逐步补齐 `panic = "unwind"` 与 `std::backtrace::Backtrace`，解锁 `cargo test` 及依赖 `catch_unwind` 的生态 crate。
4. **严格遵守 NaOS 原生能力边界**：所有 `std` 实现继续通过原生 NaOS 协议与 `naos-runtime` 胶水层完成，不退回依赖 POSIX/mlibc，不在 `bootstrap` 中新增服务专属能力。

---

## 2. 分期范围与优先级

| 阶段 | 优先级 | 范围与核心交付项 | 验收标准 |
| :--- | :--- | :--- | :--- |
| **Phase 1** | **P0** | **核心 `std` 缺陷修复与高频 API 补齐**<br>- `sys/env_consts.rs` 补齐 `target_os = "naos"` 常量<br>- `sys/thread/naos.rs`：`available_parallelism()`、自定义 `stack_size`、`set_name()`<br>- `sys/fs/naos.rs`：`canonicalize()`、`File::lock/lock_shared/try_lock/unlock`（对接 `File.flock`）、`readv/writev`<br>- `sys/paths/naos.rs` & `hostname`：`home_dir()`、`current_exe()`、`hostname()`<br>- `sys/time/naos.rs`：`SystemTime` 支持 1970 年前（负 epoch）时间戳 | `rust-smoke-suite` 新增对应专项用例全部通过；`std::env::consts::OS == "naos"` 且 `DLL_SUFFIX == ".so"`；`available_parallelism()` 返回真实在线 CPU 数；`File::lock` / `try_lock` 跨句柄互斥生效；`fs::canonicalize` 正确解析相对路径、`.`/`..` 与符号链接并检测 `ELOOP`。 |
| **Phase 2** | **P1** | **`std::os::naos` 扩展面与原生 UDS 支持**<br>- `std::os::naos::net`：`UnixStream` / `UnixListener` / `SocketAddr`（对接 `naos://system/uds`）<br>- `std::os::naos::fs`：`FileExt`（`read_at`/`write_at` 对接 `File.pread`/`pwrite`）、`OpenOptionsExt`<br>- `std::os::naos::io`：`AsFd`/`BorrowedFd`/`OwnedFd` 及原生 handle 桥接<br>- `std::os::naos::process`：`ExitStatusExt`（`signal()`）、`CommandExt`（`arg0`/进程组）<br>- `sys/net/connection/naos.rs`：梳理并消除静默 no-op 选项（TTL/linger/broadcast） | `rust-smoke-suite` 验证 UDS 路径与抽象命名空间回环通信、`FileExt::read_at/write_at` 不影响文件偏移、`ExitStatusExt::signal()` 准确返回 `SIGKILL`/`SIGTERM`。 |
| **Phase 3** | **P1** | **内置 `rustc_target`、Unwinding 与 Backtrace**<br>- 在 `compiler/rustc_target` 注册内置 `x86_64-unknown-naos`（`std: true`）<br>- 支持 `panic = "unwind"` 与 `std::panic::catch_unwind`<br>- 接入 `std::backtrace::Backtrace`（复用 `gimli` / `naos-symbols`） | 无需自定义 JSON 即可使用 `--target x86_64-unknown-naos` 编译；`catch_unwind` 在多线程下正常捕获并恢复；`RUST_BACKTRACE=1` 可打印带函数名的调用栈。 |
| **Phase 4** | **P1/P2** | **Rust Userspace 生态基础层整理**<br>- 完善 `naos/third_party/libc` 的 `target_os = "naos"` 定义（与 `mlibc` ABI 对齐）<br>- 梳理并收口常见基础 crate 适配策略（`filetime`、`iana-time-zone`、`console`、`home` 等），尽可能收敛至 `std` 标准接口 | 在不引入重复 patch 的前提下，验证至少 2 个未修改源码的 crates.io CLI/库（依赖 `std::fs`/`std::thread`/`std::os::naos`）可在 NaOS 编译运行。 |

### 非目标（Out of Scope）

- 不重复实现 [`USERSPACE_SSHD_PRD.md`](USERSPACE_SSHD_PRD.md) 中已规划的 `mio::net`、`tokio::net` 与 `getrandom` custom backend。
- 不将 NaOS 伪装为 `target_family = "unix"`（保持原生能力模型语义清晰）。
- 不在本 PRD 中实现 NaOS 宿主自举编译 `rustc` / `cargo`。
- 不在 Phase 1–2 中实现 UDP Multicast（取决于 `netd` / `smoltcp` 后续协议扩展）。

---

## 3. 总体架构与分层映射

```mermaid
flowchart TB
    App["Rust Userspace Apps & Crates (coreutils, daemons, CLI, tests)"]
    Std["rust-naos library/std (sys/*/naos.rs & os/naos/*)"]
    Compiler["rust-naos compiler/rustc_target (builtin x86_64-unknown-naos) + Unwind/Backtrace"]
    Runtime["naos-runtime (__naos_runtime_* glue, startup, TLS, thread, alloc)"]
    Services["NaOS Native Services & Kernel Views"]

    App --> Std
    App -.-> Compiler
    Std --> Runtime
    Std --> Services
    Runtime --> Services

    subgraph Services["NaOS Native Services & Kernel Views"]
        SysInfo["naos://service/system/info (SystemInfo)"]
        Vfs["naos://service/fs/vfs (Directory / File: flock, pread, pwrite, readv, writev)"]
        Uds["naos://system/uds (UnixSocketManager / UnixSocketListener)"]
        Net["naos://system/net (NetStack / Tcp / Udp)"]
        Kernel["Kernel Syscalls (thread, futex, clock, process, memory)"]
    end
```

---

## 4. 关键技术设计

### 4.1 Phase 1（P0）：核心 `std` 缺陷修复与高频 API 补齐

#### 4.1.1 `std::env::consts` 补全（`library/std/src/sys/env_consts.rs`）
当前 `env_consts.rs` 缺失 `#[cfg(target_os = "naos")]`，导致落入 `#[else]` 分支全部返回空字符串。新增显式定义：
- `FAMILY = ""`（非 Unix/Windows 家族）
- `OS = "naos"`
- `DLL_PREFIX = "lib"`
- `DLL_SUFFIX = ".so"`
- `DLL_EXTENSION = "so"`
- `EXE_SUFFIX = ""`
- `EXE_EXTENSION = ""`

#### 4.1.2 `std::thread` 补全（`library/std/src/sys/thread/naos.rs` & `naos-runtime`）
1. **`available_parallelism()`**：
   - 通过 `ServiceDirectory` 解析 `naos://service/system/info`（已在 `services.toml` 的 `[session.namespace]` 中默认授权给普通会话），调用 `SystemInfo` 读取 `cpu_count`（`idl/system/system_info.naidl`）；
   - 结果按进程级 `OnceLock` 缓存，避免高频 IPC；若在受限沙箱中无权解析 `SystemInfo`，返回 `io::ErrorKind::PermissionDenied` 或回退策略（需在测试中明确语义，避免无故 panic）。
2. **自定义 `stack_size`**：
   - 在 `naos-runtime/src/thread.rs` 新增 `__naos_runtime_thread_spawn_with_stack(entry, arg, stack_size, output)`（保留原 `__naos_runtime_thread_spawn` 兼容符号）；
   - 对 `stack_size` 按页对齐并校验最小栈下限（例如 `DEFAULT_MIN_STACK_SIZE = 64 * 1024`）及护卫页（guard page）映射，替代当前 `if stack != 0 { return Err(UNSUPPORTED_PLATFORM); }` 的硬拒绝。
3. **`set_name()`**：
   - 若内核线程对象已支持线程名设置，通过 `naos-runtime` 导出 `__naos_runtime_thread_set_name` 对接；若内核尚未开放，则作为 Phase 1 可选子项在 `ManagedThread` / syscall 层补齐最小接口，确保 `naos-top` 与观测工具可见 Rust 线程名。

#### 4.1.3 `std::fs` 补全（`library/std/src/sys/fs/naos.rs` & `sys/pal/naos/protocol.rs`）
现有 `idl/system/file.naidl` 已冻结以下方法，只需在 `std` 侧完成线协议封装与接入：
1. **文件锁（`File::lock` / `lock_shared` / `try_lock` / `try_lock_shared` / `unlock`）**：
   - 对接 `File.flock`（method id `19`），映射 `LOCK_SH` / `LOCK_EX` / `LOCK_UN` / `LOCK_NB`；
   - `try_lock*` 收到 `EWOULDBLOCK` 时返回 `TryLockError::WouldBlock`，其他错误返回 `TryLockError::Error`。
2. **路径规范化（`fs::canonicalize`）**：
   - 基于当前 `root` / `cwd` 绑定与 `Directory.stat_node`（nofollow）+ `Directory.readlink` 实现逐组件规范化：
     - 相对路径先拼接 `getcwd()`；
     - 消解 `.`、`..` 与重复 `/`；
     - 遇到符号链接时展开目标（相对链接相对当前父目录解析，绝对链接相对 `root` 解析），设置最大展开深度（如 40 层），超限返回 `ELOOP`；
     - 最终目标必须存在，否则返回 `ENOENT`。
3. **分散/聚集 I/O（`read_vectored` / `write_vectored`）**：
   - 在 `protocol.rs` 接入 `File.readv`（id `15`）/ `File.writev`（id `16`），并更新 `is_read_vectored()` / `is_write_vectored()` 为 `true`（仅对 `SCOPE_FILE` 生效，其他句柄安全回退）。

#### 4.1.4 `std::env` 路径与 `hostname`
1. **`home_dir()`（`sys/paths/naos.rs`）**：
   - 优先读取 `HOME` 环境变量（非空时返回 `Some(PathBuf::from(val))`）；若未设置返回 `None`（不隐式发起 `authd` IPC，保持与 Rust 1.87+ 跨平台语义一致且无额外能力依赖）。
2. **`current_exe()`（`sys/paths/naos.rs`）**：
   - 在进程启动契约（`naos-runtime` 接收的 bootstrap/auxv 或 `argv[0]` 规范化路径）中记录可执行文件路径并暴露 `__naos_runtime_current_exe`；
   - 当进程以原生路径启动时，`std::env::current_exe()` 返回规范化后的绝对路径；对于纯匿名 `MemoryObject`（无文件路径）启动的早期引导模块，返回 `io::ErrorKind::NotFound` 或 `Unsupported`。
3. **`hostname()`（`sys/net/hostname/mod.rs`）**：
   - 新增 `sys/net/hostname/naos.rs`：优先读取 `/etc/hostname`（去除末尾换行符），缺失时回退为 `"naos"`（或对接 `SystemInfo` 后续暴露的主机名字段）。

#### 4.1.5 `std::time::SystemTime` 负时间戳支持（`sys/time/naos.rs`）
- 将内部表示从无符号 `Duration` 调整为带符号的 `(i64 /* secs */, u32 /* subsec_nanos */)`（规范化为 `0 <= nanos < 1_000_000_000`），与 Unix `Timespec` 语义一致；
- 修复 `from_epoch` 对 1970 年前文件时间戳（如旧归档解压、`touch -d`、`filetime` 测试）被截断为 `UNIX_EPOCH` 的问题。

---

### 4.2 Phase 2（P1）：`std::os::naos` 扩展面与原生 UDS 支持

1. **原生 Unix Domain Socket（`std::os::naos::net`）**：
   - 在 `sys/pal/naos/protocol/` 新增 `uds.rs`，封装 `naos://system/uds` 的 `UnixSocketManager`（`bind` / `connect`）与 `UnixSocketListener`（`accept`）；
   - 在 `library/std/src/os/naos/net.rs` 暴露 `UnixStream`、`UnixListener`、`SocketAddr`（支持文件系统路径与抽象命名空间 `addr_kind = 1 | 2`），实现标准 `Read` / `Write` / `set_nonblocking` / `shutdown`。
2. **`std::os::naos::fs` 补齐**：
   - 新增 `FileExt` trait：`read_at(&self, buf: &mut [u8], offset: u64)` 与 `write_at(&self, buf: &[u8], offset: u64)`，直接对接 `File.pread`（id `1`）与 `File.pwrite`（id `2`），不修改文件当前游标；
   - 新增 `OpenOptionsExt` trait：`mode(&mut self, mode: u32)` 与 `custom_flags(&mut self, flags: i32)`。
3. **`std::os::naos::io` 补齐**：
   - 对齐标准 `RawFd = i32`，提供 `AsRawFd` / `IntoRawFd` / `FromRawFd` 以及与 `std::os::fd` 语义一致的生命周期安全封装（`BorrowedFd` / `OwnedFd` 兼容或类型别名），同时保留 NaOS 原生 `StatusError` 与 capability handle 互操作接口。
4. **`std::os::naos::process` 补齐**：
   - 新增 `ExitStatusExt`：`signal(&self) -> Option<i32>`、`from_raw(raw: i32) -> Self`（直接复用 `sys/process/naos.rs` 已有的 wait status 编码 `self.0 & 0x7f`）；
   - 新增 `CommandExt`：`arg0(&mut self, arg: impl AsRef<OsStr>)` 等常用进程构造扩展。
5. **`std::net` 选项收口（`sys/net/connection/naos.rs`）**：
   - 核查当前静默返回 `Ok(())` 的 `set_linger`、`set_ttl`、`set_broadcast`：凡是 `netd` 已支持或易透传的选项（如 TTL、broadcast），通过 `TcpStream.set_option` / `UdpSocket.set_option` 透传并记录状态；明确未实现的选项返回 `Unsupported` 而非静默成功，避免误导上层网络库。

---

### 4.3 Phase 3（P1）：内置 `rustc_target`、Unwinding 与 Backtrace

1. **内置 Target（`compiler/rustc_target`）**：
   - 将 `naos/src/usr/rust/targets/x86_64-unknown-naos.json` 的定义迁移至 `compiler/rustc_target/src/spec/targets/x86_64_unknown_naos.rs` 并在 `spec/mod.rs` 注册；
   - 将 `metadata.std` 置为 `Some(true)`；同步保留 `x86_64-unknown-naos-shared`（或通过 `-C relocation-model=pic` + crate-type `cdylib` 统一），简化 CMake 与 Cargo 配置。
2. **`panic = "unwind"` 支持**：
   - 目标默认或可选开启 `panic-strategy = Unwind`；
   - 确保编译产物保留 `.eh_frame` 节，`ld-naos` 导出/提供 `dl_iterate_phdr`（或等效的动态模块段表查询接口）供 unwinder 遍历主程序及已加载 `.so` 的 unwind 表；
   - 集成 `library/unwind`（评估 `libunwind` 静态链接或纯 Rust unwinder 如 `unwinding`），接入 `library/std/src/sys/personality/`。
3. **`std::backtrace::Backtrace` 接入**：
   - 基于阶段 2 的栈展开能力（`_Unwind_Backtrace`），结合 NaOS 已有的 `gimli` / `naos-symbols`（ELF DWARF / symtab 解析）接入 `library/std/src/backtrace_rs`，使 `RUST_BACKTRACE=1` 与 `Backtrace::capture()` 在 NaOS 用户态可用。

---

### 4.4 Phase 4（生态基础层收口）

- **`naos/third_party/libc` 对齐**：保持 `target_os = "naos"` 下的基础 C 类型、errno、信号常量与 `mlibc` 头文件同步，确保依赖 `libc` 的第三方 crate 编译不出错。
- **最小化第三方 Fork**：随着 Phase 1–2 落地，复核 `naos/third_party/` 下的 `filetime`、`console`、`coreutils` 等仓，将原本因 `std` 缺口被迫绕过的逻辑迁移回标准库调用，减少长期维护成本。

---

## 5. 测试与验证计划

严格遵循仓库双阶段测试规范：

### Stage 1：Linux 宿主机单元测试
- 针对纯逻辑组件（路径规范化算法、`SystemTime` 负时间戳算术、`StatusError`/errno 映射、线协议编解码）编写平台无关单元测试，通过 `cargo test --locked --workspace` 与 `rust-naos` host unit tests 预检。

### Stage 2：NaOS 工具链重编与 QEMU 端到端冒烟
1. 按仓库标准流程重编 `rust-naos` stage1 `library/std`、`library/proc_macro` 与 `cargo`；
2. 扩展 `naos/src/usr/rust/rust-std-smoke`（`/bin/rust-smoke-suite`），按 Phase 逐项增加自动化断言（每条诊断同时输出至 `_s_log` 与 `stdout`）：
   - **P0 套件**：`env::consts` 校验、`available_parallelism() >= 1`、自定义 `stack_size(256 KiB)` 线程运行、`fs::canonicalize`（含相对路径、多层 symlink 与 `ELOOP`）、`File::lock` / `try_lock` 互斥、`read_vectored`/`write_vectored`、`home_dir()`、`current_exe()`、`hostname()`、`SystemTime` 1969 年时间戳读写。
   - **P1 扩展套件**：`os::naos::net::UnixListener`/`UnixStream` 回环通信、`FileExt::read_at`/`write_at`、`ExitStatusExt::signal()`。
   - **P1 工具链套件**：内置 `--target x86_64-unknown-naos` 构建验证、`catch_unwind` 捕获与跨线程隔离、`Backtrace::force_capture()` 帧输出验证。
3. 在后台 QEMU 中通过 `python3 util/vcon.py --build-dir build-debug exec --klog "/bin/rust-smoke-suite"` 验收并检查 `<build-dir>/kernel_out.log` 无内核异常或泄漏。

---

## 6. 实施里程碑

1. **M1（P0 快速见效）**：完成 `env_consts.rs`、`home_dir`、`hostname`、`SystemTime` 负时间戳、`available_parallelism` 与 `File.flock` 接入，并在 QEMU 跑通 `rust-smoke-suite`。
2. **M2（P0 收尾）**：完成 `fs::canonicalize`、`readv/writev`、自定义线程 `stack_size`、`current_exe`，清空所有高频 P0 缺口。
3. **M3（P1 扩展面）**：交付 `std::os::naos::{net, fs, io, process}` 扩展（含 UDS 与 `FileExt`）并收口 `std::net` 选项语义。
4. **M4（P1 编译器与调试能力）**：内置 `x86_64-unknown-naos` target，打通 `panic = "unwind"`、`catch_unwind` 与 `std::backtrace::Backtrace`。
