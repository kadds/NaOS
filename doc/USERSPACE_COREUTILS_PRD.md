# PRD：NaOS 迁移 `uutils/coreutils` 为默认基础工具集（BusyBox 作为 Backup）

- 状态：Draft
- 日期：2026-12-18
- 负责人：NaOS userland / Rust toolchain 维护者
- 关联文档：[总体架构](ARCHITECTURE.md)、[Rust 原生用户态 ADR](RUST_NATIVE_USERLAND_ADR.md)、[用户态文件系统 ADR](USERSPACE_FILESYSTEM_ADR.md)
- 本文基线：NaOS x86-64 原生 Rust 用户态工具链（`naos/third_party/rust-naos`）与现有 BusyBox 1.37.0 打包流程。

---

## 0. 核心决策摘要

1. **默认工具集切换**：引入 `uutils/coreutils`（Rust multicall 单二进制 `/bin/coreutils`）作为 NaOS 默认 POSIX 核心工具集；原有 BusyBox（`/bin/busybox`）**不移除、不裁剪原有 applet**，继续承担非 coreutils 命令（`sh`、`grep`、`sed`、`find`、`xargs`、`time`、`vi`）以及运行期/构建期 backup 角色。
2. **坚持 NaOS 原生 Rust 路线**：`uutils/coreutils` 继续编译到 `x86_64-unknown-naos`（不链接 `mlibc`，不伪造 `unix` target family），直接复用 `rust-naos` 的原生 `std`、VFS/Stream IPC 协议与 `naos_mimalloc`。
3. **补齐 `std` 公共底座而非在工具层打补丁**：优先补齐 `rust-naos` 的 `std::sys::stdio::naos`（支持 TTY、管道与文件重定向）、启动期自动初始化（stdio + fs namespace）、`IsTerminal`、文件元数据写入（对接 `Directory` 预留槽位）与后续 `std::process::Command`，使上游 Rust CLI 能以最小改动运行。
4. **独立子模块与独立 Cargo Workspace**：`uutils/coreutils` 作为独立 submodule 放置于 `naos/third_party/coreutils`，不并入根目录 `Cargo.toml`；通过新增 `naos/src/usr/coreutils-build.cmake` 与 `util/naos_rust_build.py` 独立构建并产出 `/bin/coreutils`。
5. **双层 Backup 机制**：构建期提供 CMake 选项 `NAOS_COREUTILS_PROVIDER=COREUTILS|BUSYBOX`（默认 `COREUTILS`）一键切换 `/bin` 软链接指向；运行期 `/bin/busybox` 始终保留，允许用户随时通过 `busybox <applet>` 执行应急回退。

---

## 1. 背景、目标与非目标

### 1.1 背景

当前 NaOS 用户态基础命令（`ls`、`cat`、`cp`、`mv`、`rm` 等）由链接 `mlibc` 的 C 语言 BusyBox 1.37.0 提供（见 [busybox-build.cmake](../naos/src/usr/busybox-build.cmake) 与 [busybox.config](../naos/src/usr/busybox.config)）。随着 NaOS 原生 Rust 用户态生态（`rust-naos`、`naos-runtime`、`vfsd`、`initd`、`pcied`、`platformd`）趋于成熟，迁移 `uutils/coreutils` 具备三方面价值：

- **验证并打磨 NaOS 原生 Rust `std` 能力**：大量真实 CLI 工具可系统性暴露 `std::io`、`std::fs`、`std::env`、`std::time`、`std::process` 及动态链接器 `ld-naos` 的边界问题。
- **统一用户态内存安全与协议栈**：减少 C/mlibc 兼容层维护面，让高频日常工具直接走 NaOS 原生能力句柄与 VFS/Stream 协议。
- **平滑扩展命令丰富度**：`uutils/coreutils` 采用按命令拆分的 crate + feature 架构，可在可控体积下按需启用更多 GNU/POSIX 常用工具。

### 1.2 目标

1. 在 NaOS 默认构建产物中提供 `/bin/coreutils`（multicall 模式），接管现有 BusyBox 中属于 coreutils 范畴的 **19 个命令**，并在默认根文件系统中通过 `/bin/<cmd> -> coreutils` 成为默认实现。
2. 保留 `/bin/busybox` 完整可用：
   - 继续提供不属于 `coreutils` 的 7 个命令（`sh`、`grep`、`sed`、`find`、`xargs`、`time`、`vi`）；
   - 保留原有 coreutils applet 编译配置，支持构建期一键切换回 BusyBox，以及运行期通过 `busybox <cmd>` 回退。
3. 补齐 `rust-naos` 缺失的 CLI 基础标准库能力（首期核心为 `std::io::{stdin, stdout, stderr}` 与自动启动初始化），保证管道（`|`）和重定向（`<` / `>` / `2>`）语义正确。
4. 建立可重复的构建指纹、CI/本地预检与 opt-in QEMU 冒烟验证流程。

### 1.3 非目标

- **不替换 Shell 与非 coreutils 工具**：`sh`（BusyBox `ash`）、`grep`、`sed`、`find`、`xargs`、`time`、`vi` 不在本 PRD 替换范围内。
- **不替换 NaOS 原生系统观测/电源命令**：[naos/src/usr/bin](../naos/src/usr/bin) 下的 `free`、`ps`、`poweroff`、`reboot`、`perf`、`bpf` 依赖内核/服务专有协议，保持不变。
- **不为 `x86_64-unknown-naos` 引入 `mlibc` 链接路径**：不走“Rust 链接 `mlibc` + 补全完整 POSIX `libc` crate”的兼容路线。
- **不追求一期全量启用 100+ GNU coreutils**：涉及完整多用户权限/ACL/SELinux/procfs/信号作业控制的命令（如 `su`、`chroot` 完整权限、`pinky`、`who`、`users`、`df` 全量挂载表等）不在一期强制交付范围内。

---

## 2. 当前 NaOS 相关子项目与命令版图

### 2.1 相关子模块与目录

| 路径 | 类型 | 当前职责 | 本次变更影响 |
| --- | --- | --- | --- |
| `naos/third_party/rust-naos` | Submodule | 定制 Rust 1.97.1 fork（`std::sys::*::naos`、`std::os::naos`） | **核心改动**：补齐 `stdio`、`IsTerminal`、`fs` 元数据写入、`process::Command` |
| `naos/src/usr/rust/naos-runtime` | Workspace crate | Rust 进程 `_start`、bootstrap 解析、TLS、allocator | **核心改动**：支持 CLI 启动期自动初始化 `std` 的 stdio/fs 与 `exec_fd_snapshot` 继承 |
| `naos/third_party/coreutils` | **新增 Submodule** | NaOS 维护的 `uutils/coreutils` fork | **新增**：`uucore` 的 `target_os = "naos"` 适配与 NaOS feature 集 |
| `naos/src/usr/coreutils-build.cmake` | **新增 CMake** | 独立调用 Cargo 编译 `/bin/coreutils` | **新增**：复用 `util/naos_rust_build.py` 指纹机制与 `naos_mimalloc` |
| `naos/src/usr/busybox` & `busybox-build.cmake` | Submodule + CMake | BusyBox 1.37.0（链接 `mlibc`） | **保留**：作为非 coreutils 提供方及 backup，不裁减已有 applet |
| `naos/src/usr/CMakeLists.txt` | CMake | 用户态目标聚合与 `make-rfs-symbol` | **改动**：引入 `coreutils-build.cmake` 与 `NAOS_COREUTILS_PROVIDER` |
| `util/ln.sh` | Shell 脚本 | 生成 `${ROOT_FS_DIR}/bin/*` 软链接 | **改动**：拆分 Coreutils 列表与 BusyBox 独占列表，按 provider 生成软链 |
| `idl/system/directory.naidl` & `vfsd` | IDL + 服务 | VFS 目录协议（`@id(19)` 已预留 `DIRECTORY_SET_METADATA`） | **Phase 2 改动**：实现元数据修改以支持 `touch`/`chmod`/`cp -p` |

### 2.2 `/bin` 命令归属划分

| 分类 | 命令清单 | 默认指向 | Backup / 备注 |
| --- | --- | --- | --- |
| **Coreutils 接管（当前 19 个）** | `ls`, `cat`, `echo`, `pwd`, `true`, `false`, `mkdir`, `rmdir`, `touch`, `rm`, `env`, `cp`, `mv`, `test`, `sleep`, `date`, `head`, `tail`, `wc` | `/bin/coreutils` | 构建期可切回 `/bin/busybox`；运行期可 `busybox <cmd>` |
| **Coreutils 增量扩展（按需启用）** | `[`, `sort`, `uniq`, `cut`, `tr`, `tee`, `ln`, `stat`, `basename`, `dirname`, `realpath`, `readlink`, `seq`, `yes`, `printf`, `base64`, `sha256sum`, `mktemp`, `sync`, `truncate`, `uname`, `chmod`, `dd`, `od` | `/bin/coreutils` | 仅在 `COREUTILS` 模式下创建对应软链；切回 `BUSYBOX` 时清理未由 BusyBox 提供的软链 |
| **BusyBox 独占（7 个）** | `sh`, `grep`, `sed`, `find`, `xargs`, `time`, `vi` | `/bin/busybox` | 始终指向 BusyBox，不受 `NAOS_COREUTILS_PROVIDER` 影响 |
| **NaOS 原生命令（6 个）** | `free`, `ps`, `poweroff`, `reboot`, `perf`, `bpf` | 独立 ELF | 不受影响 |

---

## 3. 架构设计

### 3.1 平台适配路线选型

| 维度 | 方案 A：原生 `target_os = "naos"`（采纳） | 方案 B：伪装 `unix` family + 链接 `mlibc`（拒绝） |
| --- | --- | --- |
| 运行时一致性 | 与 `vfsd`/`initd`/`pcied` 完全一致，走 `naos-runtime` + `mimalloc` + 原生 IPC | 与现有 Rust 运行时分裂，存在两套 allocator / TLS / fd-table 冲突风险 |
| `libc` crate 维护 | 保持极简（当前仅 33 行），不膨胀 | 需为 `naos/third_party/libc` 补齐数百个 POSIX 结构体与符号 |
| `uutils` 适配方式 | 在 `uucore` 增加 `target_os = "naos"` 分支（参考 `wasi`/`redox`） | 依赖 `#[cfg(unix)]` 与 `nix`/`rustix`，但大量 Linux/BSD 专有 ioctl/syscall 仍会编译失败 |
| 长期收益 | 直接沉淀到 `rust-naos` `std`，所有未来 Rust CLI 受益 | 仅服务兼容层，背离 NaOS 能力模型 |

### 3.2 进程与数据流架构

```mermaid
flowchart TD
    Shell["/bin/sh (BusyBox ash)"] -->|"execve(argv[0]='ls', inherited fds)"| Loader["/bin/ld-naos"]
    Loader -->|"AT_NAOS_PROCESS_START"| Runtime["naos-runtime (_start)"]
    Runtime -->|"1. 捕获 args/env\n2. 自动 init_stdio + init_fs"| Std["rust-naos std"]
    Std --> Main["/bin/coreutils (multicall main)"]
    Main -->|"按 argv[0] 分发"| Util["uu_ls / uu_cat / uu_cp ..."]
    Util -->|"std::io / std::fs / std::time"| Std
    Std -->|"Stream (scope=1) / File (scope=2)\nMemoryObject 直映数据面"| VFS["vfsd / ttyd / pipe"]
```

---

## 4. 模块级详细设计

### 4.1 `rust-naos` 标准库与 `naos-runtime` 补齐

#### 4.1.1 `std::sys::stdio::naos`（P0 核心）
- **现状**：[sys/stdio/mod.rs](../naos/third_party/rust-naos/library/std/src/sys/stdio/mod.rs#L48-L51) 当前使用 `unsupported`，导致 `std::io::{stdin, stdout, stderr}`、`println!`、`eprintln!` 在 NaOS 上不可用。
- **协议与数据面约束**：
  - 严格遵守 NaOS `MemoryObject` 规则：通过映射 `MemoryObject` / `MemoryView` 拷贝字节，复用 `std::sys::pal::naos::protocol` 中已有的 bulk-buffer 路径，不使用 `MemoryObject.read/write` IPC 填充缓冲。
  - **关键点：fd 0/1/2 的句柄多态分派**。当进程由 `sh` 经管道（`|`）或文件重定向（`< file`、`> file`）启动时，fd 0/1/2 对应的底层句柄既可能是 `Stream`（`@scope(1)`，见 [stream.naidl](../idl/system/stream.naidl)），也可能是普通 `File`（`@scope(2)`，见 [file.naidl](../idl/system/file.naidl)）。
  - 因此 `std::sys::stdio::naos` 与 `std::sys::fd::naos` 必须在安装 fd 0/1/2 时记录句柄 scope（通过 `_na_handle_get_info` 查询，与 `mlibc` 行为一致）：
    - `scope == STREAM` -> 调用 `Stream.read` / `Stream.write`；
    - `scope == FILE` -> 调用 `File.read` / `File.write`。
  - **关闭与 EOF 语义**：
    - 管道写端关闭后，`stdin.read()` 返回 `Ok(0)`（EOF）；
    - 管道读端关闭后，`stdout.write()` 返回 `io::ErrorKind::BrokenPipe`（EPIPE），供 `head`/`yes` 等工具优雅退出而不 panic。
- **对外初始化接口**：在 `std::os::naos` 新增 `pub fn init_stdio(stdin: u64, stdout: u64, stderr: u64) -> io::Result<()>`（允许某些槽位在 `exec_fd_snapshot` 关闭场景下为 `HANDLE_INVALID`，对应读写返回 `EBADF`）。

#### 4.1.2 `naos-runtime` 启动期自动初始化与 `exec_fd_snapshot` 支持（P0 核心）
- **现状**：[naos-runtime/src/lib.rs](../naos/src/usr/rust/naos-runtime/src/lib.rs#L474-L587) 在 `validate_bootstrap` 中识别了 `BOOTSTRAP_FLAG_EXEC_FD_SNAPSHOT`，但 `bootstrap()` 尚未把 `inherited_fd_entries` 传递给 `std::sys::fd::naos`，且 `init_fs` 仍需应用手动调用。
- **设计**：
  - 为面向 CLI 的 Rust 进程提供自动初始化能力（可由 `naos-runtime` 通过 weak/opt-in hook 或显式 `naos-cli-runtime` 初始化函数在进入 `uutils` `main` 之前执行，不影响早启动系统服务 `vfsd`/`initd` 对 bootstrap 句柄的独占控制）：
    1. 若存在 `exec_fd_snapshot`，按快照填充 fd 0/1/2（及继承的附加 fd）；否则使用 `BootstrapFrame` 中的 `stdin_stream`/`stdout_stream`/`stderr_stream` 初始化 `std::os::naos::init_stdio`。
    2. 若 `root_directory` 与 `current_directory` 有效（非 early-service），自动转移或克隆绑定并调用 `std::os::naos::init_fs(root, cwd)`。
  - **收益**：`uutils/coreutils` 的 `src/bin/coreutils.rs` 仅需在 `#[cfg(target_os = "naos")]` 下引入一行 runtime 初始化（或完全零侵入），所有子命令 `uu_*` 无需任何 NaOS 专用 bootstrap 代码。

#### 4.1.3 `std::io::IsTerminal`（P1）
- 在 `rust-naos` 中为 `Stdin`/`Stdout`/`Stderr`/`File` 实现 `IsTerminal`：
  - 基于 fd 对应的 handle scope 及终端能力查询（若底层为 TTY stream / `TerminalSlave` 返回 `true`，普通 `File` 或匿名 pipe 返回 `false`）。
  - 支撑 `ls` 的默认单列/多列排版、颜色输出开关，以及 `cat`/`tail` 等工具的终端判定。

#### 4.1.4 `std::fs` 元数据修改与属性补齐（P1）
- **现状**：[sys/fs/naos.rs](../naos/third_party/rust-naos/library/std/src/sys/fs/naos.rs#L337-L542) 中 `set_permissions`、`set_times`、`FileTimes::set_accessed/set_modified` 目前为 no-op 或 `ENOTSUP`；[directory.naidl](../idl/system/directory.naidl#L130) 已在 `@id(19)` 预留 `DIRECTORY_SET_METADATA`。
- **设计**：
  - 在 `idl/system/directory.naidl` 定义 `set_metadata @id(19)`（支持按掩码更新 `mode`、`atime`、`mtime`，带 `NOFOLLOW` 标志位）。
  - 在 `vfsd` 与后端文件系统（`ramdiskd`/`exfatd`）实现对应持久化/内存更新；不支持的字段返回明确错误码（如 `EOPNOTSUPP`）。
  - 在 `rust-naos` `sys/fs/naos.rs` 接入 `set_permissions` 与 `set_times`，并在 `std::os::naos::fs::MetadataExt` 补充 `atime`/`mtime`/`ctime`（纳秒级）及 `blocks`/`blksize` 访问器。

#### 4.1.5 `std::process::Command`（P2）
- **现状**：[sys/process/naos.rs](../naos/third_party/rust-naos/library/std/src/sys/process/naos.rs#L1-L8) 仅实现 `getpid()`，其余为 `unsupported`。
- **设计**：
  - 复用 NaOS 进程创建/启动协议（`process.naidl` 与 `mlibc` 的 `posix_spawn`/`execve` 路径），支持：
    - `PATH` 查找与直接路径执行；
    - `argv`、`envp`、当前工作目录传递；
    - `Stdio::inherit()` / `Stdio::null()` / `Stdio::piped()`；
    - `Child::wait()` 与 `ExitStatus` 回收。
  - 首期目标为支撑 `env <cmd>`、`timeout` 等命令，不要求实现 POSIX `fork()`。

---

### 4.2 `uutils/coreutils` 平台适配设计

#### 4.2.1 仓库与版本策略
- 固定上游 `uutils/coreutils` 稳定 release tag（如 `0.0.29` / `0.0.30` 或最新与 Rust 1.97.1 兼容的版本），在独立 fork 仓库中维护 NaOS 补丁，作为 submodule 挂载于 `naos/third_party/coreutils`。
- 保持上游 `Cargo.lock` 锁定，所有 NaOS 构建必须使用 `--locked`。

#### 4.2.2 `uucore` 平台分支（`target_os = "naos"`）
`uutils/coreutils` 的平台差异主要集中在 `src/uucore/`，需为 `target_os = "naos"` 新增或扩展以下子模块：
- **`uucore::fs`**：基于 `std::fs` 与 `std::os::naos::fs::MetadataExt` 实现 `FileInformation`（`dev`/`ino`/`nlink`/`mode`/`size`）、路径规范化、硬链接/软链接判断。
- **`uucore::error` / `uucore::io`**：接入 `BrokenPipe` 处理，避免管道下游提前退出时打印多余错误。
- **`uucore::display` / `OsStr` 字节编码**：NaOS `OsStr` 为不透明字节序列（与 Unix 一致），提供 `OsStr::as_encoded_bytes()` 适配，避免引入 `std::os::unix::ffi::OsStrExt`。
- **`uucore::signals` / `umask` / `entries`（passwd/group）**：在 NaOS 尚未引入多用户系统与完整 POSIX 信号前，提供清晰的 `target_os = "naos"` stub/默认实现（如默认 uid/gid=0、umask=0o022、无额外 ACL/xattr）。

#### 4.2.3 Feature 分级启用清单

在 `naos/src/usr/coreutils-build.cmake` 中通过显式清单传入 `--no-default-features --features "<list>"`：

| 阶段 | Feature 列表 | 数量 | 关键依赖 |
| --- | --- | --- | --- |
| **Phase 1（最小闭环）** | `true`, `false`, `echo`, `cat`, `pwd`, `mkdir`, `rmdir`, `rm`, `head`, `tail`, `wc`, `sleep`, `test`, `[` | 14 | 仅需 `std::io`（stdio）、`std::fs` 基础、`std::time`、`std::env::args_os` |
| **Phase 2（对齐现有 BusyBox）** | 追加 `ls`, `cp`, `mv`, `touch`, `date`, `env` | +6（共 20） | 需 `IsTerminal`、`fs` 元数据/时间、`SystemTime`、`std::process::Command`（`env`） |
| **Phase 3（常用工具扩展）** | 追加 `sort`, `uniq`, `cut`, `tr`, `tee`, `ln`, `stat`, `basename`, `dirname`, `realpath`, `readlink`, `seq`, `yes`, `printf`, `base64`, `sha256sum`, `mktemp`, `sync`, `truncate`, `uname`, `chmod`, `dd` | +22 | 视各命令依赖逐项验证后合入 |

> 注：`coreutils` 的 multicall 入口支持 `coreutils <cmd> ...` 和软链 `argv[0]=<cmd>` 两种调用方式；为兼容 BusyBox 行为，必须确保软链路径如 `/bin/ls`（带目录前缀）能正确剥离 basename 并分发到 `uu_ls`。

---

### 4.3 构建系统、CMake 选项与 Backup 机制

#### 4.3.1 CMake 配置项（根目录 [CMakeLists.txt](../CMakeLists.txt)）
新增缓存变量：
```cmake
set(NAOS_COREUTILS_PROVIDER "COREUTILS" CACHE STRING
    "Default POSIX coreutils provider for /bin symlinks: COREUTILS or BUSYBOX")
set_property(CACHE NAOS_COREUTILS_PROVIDER PROPERTY STRINGS COREUTILS BUSYBOX)
```
- 非法值在 configure 阶段直接 `FATAL_ERROR`。
- `COREUTILS` 与 `BUSYBOX` 两种模式下**均构建 `/bin/busybox`**；仅在 `NAOS_COREUTILS_PROVIDER=COREUTILS`（或显式开启打包开关）时构建 `/bin/coreutils`（也可默认始终构建两者，便于切换与对比，默认策略建议：`COREUTILS` 模式下两者都编，`BUSYBOX` 模式下可跳过 `coreutils` 编译以加速纯 C/应急构建）。

#### 4.3.2 `naos/src/usr/coreutils-build.cmake`
参照 [naos/src/usr/rust/CMakeLists.txt](../naos/src/usr/rust/CMakeLists.txt) 的构建规范：
- 使用独立的 `--target-dir ${CMAKE_CURRENT_BINARY_DIR}/coreutils-cargo-target` 与独立的指纹文件 `.naos-coreutils-input.sha256`。
- 通过 `util/naos_rust_build.py` 监控以下输入根：
  - `naos/third_party/coreutils`
  - `naos/third_party/rust-naos/library`
  - `naos/src/usr/rust/naos-runtime`、`naos/src/usr/rust/naos-sys`
  - `naos/src/usr/rust/targets/x86_64-unknown-naos.json`、`naos/src/usr/rust/link.ld`
  - 传入的 `NAOS_COREUTILS_FEATURES` 配置记录文件（类似 `rust-build-config.txt`）
- 编译参数：
  - `RUSTC=${NAOS_RUSTC_EXECUTABLE}`、`RUSTC_BOOTSTRAP=1`
  - `RUSTFLAGS` 链接 `link.ld` 与 `naos_mimalloc`
  - `--manifest-path ${PROJECT_SOURCE_DIR}/naos/third_party/coreutils/Cargo.toml --locked --release --no-default-features --features "${NAOS_COREUTILS_FEATURES}"`
  - `--target ${NAOS_RUST_TARGET_JSON} -Z build-std=std,panic_abort,proc_macro -Z json-target-spec`
- 体积优化（针对 Release/默认镜像）：在 `coreutils` 编译配置中启用 `opt-level = "z"`（或 `"s"`）、`lto = true`、`codegen-units = 1`、`panic = "abort"`、`strip = "symbols"`，并分离调试符号到 `${DEBUG_OUTPUT_DIRECTORY}/rfsroot/bin/coreutils.dbg`。

#### 4.3.3 `util/ln.sh` 与根文件系统链接管理
修改 [naos/src/usr/CMakeLists.txt](../naos/src/usr/CMakeLists.txt#L16-L20) 中 `make-rfs-symbol` 目标，将 `${NAOS_COREUTILS_PROVIDER}` 与启用的 `coreutils` 命令列表传入 [util/ln.sh](../util/ln.sh)：
1. **清理旧软链**：避免从 `COREUTILS` 切回 `BUSYBOX` 后残留指向不存在或未启用命令的悬空软链。
2. **BusyBox 独占列表**：始终执行 `ln -sf busybox "${r}/${applet}"`（`sh grep sed find xargs time vi`）。
3. **Coreutils 重叠列表（19 个）**：
   - `COREUTILS` 模式：`ln -sf coreutils "${r}/${applet}"`；
   - `BUSYBOX` 模式：`ln -sf busybox "${r}/${applet}"`。
4. **Coreutils 扩展列表（Phase 3 新增）**：
   - `COREUTILS` 模式：`ln -sf coreutils "${r}/${applet}"`；
   - `BUSYBOX` 模式：删除对应软链。

---

## 5. 分阶段实施路线与里程碑

| 阶段 | 目标 | 核心交付物 | 退出条件 |
| --- | --- | --- | --- |
| **P0：Rust `std` CLI 底座** | 打通普通 Rust CLI 的 stdio 与自动启动初始化 | 1. `rust-naos`：`std::sys::stdio::naos`（支持 `Stream` & `File` scope）<br>2. `naos-runtime`：支持 `exec_fd_snapshot` 与自动 `init_stdio`/`init_fs`<br>3. `rust-smoke-suite` 新增 stdio 管道/重定向/BrokenPipe 用例 | `cargo test --locked --workspace` 通过；QEMU 启动并验证 `echo hi \| rust-smoke-suite` 与文件重定向正常 |
| **P1：Coreutils 最小闭环** | 跑通 `uutils/coreutils` 编译、multicall 分发与切换框架 | 1. 引入 `naos/third_party/coreutils` submodule 与 `uucore` NaOS 分支<br>2. 启用 Phase 1 的 14 个纯 `std` 命令<br>3. 落地 `coreutils-build.cmake`、`NAOS_COREUTILS_PROVIDER` 与 `util/ln.sh` 改造 | 构建出 `/bin/coreutils`；QEMU 中 14 个命令可用；`NAOS_COREUTILS_PROVIDER=BUSYBOX` 回退构建正常 |
| **P2：默认全量接管（19 命令）** | 完成 BusyBox 现有 coreutils applet 的全量默认替换 | 1. 补齐 `IsTerminal`、`DIRECTORY_SET_METADATA`（`vfsd`/fs/`std::fs`）、`std::process::Command`<br>2. 启用 `ls`/`cp`/`mv`/`touch`/`date`/`env`<br>3. `NAOS_COREUTILS_PROVIDER` 默认值设为 `COREUTILS` | 19 个命令全部默认指向 `/bin/coreutils`；通过 opt-in `/etc/init.sh` 回归测试；`busybox <cmd>` backup 正常 |
| **P3：工具扩充与体积优化** | 扩充高频常用命令并控制镜像体积 | 1. 逐批启用 Phase 3 常用命令<br>2. 评估 `/bin/coreutils` 体积并做 feature/profile 调优 | 二进制体积与启动时间满足目标；回归套件全绿 |

---

## 6. 测试与验收标准

严格遵循仓库测试规范（见 `AGENTS.md`）：

1. **阶段一：宿主机 Rust 预检**
   - 主仓库：`cargo test --locked --workspace`
   - `uutils/coreutils` fork 侧：在 Linux 宿主机运行受影响 `uucore` 模块单元测试，确保未破坏上游行为。
2. **阶段二：NaOS 工具链完整构建**
   - 验证默认配置（`NAOS_COREUTILS_PROVIDER=COREUTILS`）完整构建默认目标，确认 `/bin/coreutils` 与 `/bin/busybox` 均正确打入 `rfsroot` 与磁盘镜像。
   - 验证回退配置（`NAOS_COREUTILS_PROVIDER=BUSYBOX`）完整构建，确认 `/bin/ls` 等软链正确切回 `busybox` 且无悬空链接。
3. **阶段三：QEMU 冒烟与行为验收（opt-in `/etc/init.sh`，不侵入正常 `init`）**
   - 使用测试专用 `/etc/init.sh` 与测试 wrapper（后台启动 `util/run.py`，检查 `<build-dir>/kernel_out.log`），验证以下场景：
     - **分发与版本识别**：`ls --version` / `cat --version` 输出 `uutils`/coreutils 标识，确认默认命中 `/bin/coreutils`；`busybox ls --help` 命中 BusyBox backup。
     - **管道与重定向**：`echo -e "a\nb\nc" | wc -l`、`cat /etc/virtio-console.toml | head -n 2 > /tmp/out && tail -n 1 /tmp/out`、BrokenPipe 场景不崩溃。
     - **文件系统操作**：`mkdir -p`、`touch`（含 mtime 更新）、`cp`、`mv`、`rm -rf`、`ls -la`、`pwd`、`test -f / -d`。
     - **环境变量与子进程**：`env FOO=bar sh -c 'echo $FOO'`、`sleep 1`、`date`。
     - **退出码**：`true` 返回 `0`，`false` 返回 `1`，不存在文件 `cat /no_such_file` 返回非零且错误信息输出到 stderr。
     - **双通道日志约束**：若新增独立 Rust/C++ 冒烟二进制，须同时输出 `_s_log` 与 stdout；shell 级验收通过 `tests/init.sh` 模板驱动。

---

## 7. 风险与应对

| 风险 | 影响 | 缓解与回退策略 |
| --- | --- | --- |
| **`/bin/coreutils` 二进制体积过大**（Rust multicall 含 `clap` 等解析库） | 增大磁盘镜像与加载耗时 | 1. 启用 `opt-level="z"` + `lto=true` + `panic="abort"` + `strip="symbols"`；<br>2. 通过 feature 列表严格裁剪仅启用所需命令，避免引入未用大依赖。 |
| **`uutils` 增量编译时间长** | 拖慢日常内核开发构建 | 使用独立 `coreutils-cargo-target` 与 `naos_rust_build.py` 输入指纹，仅当 `coreutils` 或 `rust-naos` 改动时才触发重编；提供 `NAOS_COREUTILS_PROVIDER=BUSYBOX` 快速跳过编译。 |
| **`ash` 管道/重定向下的 `exec_fd_snapshot` 边界问题** | 某些重定向组合失败 | 在 P0 阶段用 `rust-smoke-suite` 单独覆盖 stdin/stdout/stderr 分别是 TTY、Pipe、File、Closed 四种组合，验证通过后再切默认。 |
| **上游 `uutils/coreutils` 升级合并冲突** | 长期维护成本 | 将 NaOS 平台适配严格收口在 `uucore` 的 `naos` 子模块中，尽量不修改具体 `uu_*` 业务逻辑文件。 |
| **默认切换后出现未知命令兼容性回归** | 影响开发与自动化脚本 | 随时可通过 `-DNAOS_COREUTILS_PROVIDER=BUSYBOX` 回退默认软链，或在运行期直接使用 `busybox <cmd>`。 |
