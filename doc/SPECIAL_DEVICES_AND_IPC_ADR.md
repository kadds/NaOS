# ADR-0004：NaOS 虚拟设备、POSIX IPC 与基础系统服务架构

- **状态**：Proposed
- **日期**：2026-12-20
- **决策者**：NaOS kernel 与 userland 维护者
- **适用范围**：NaOS kernel、Rust 用户态服务（`servicekit`/`vfsd`/`initd`/`pcied`）、mlibc POSIX compatibility layer
- **相关文档**:
  - [`doc/ARCHITECTURE.md`](ARCHITECTURE.md)
  - [`doc/OBJECT_CALL_ADR.md`](OBJECT_CALL_ADR.md)
  - [`doc/MEMORY_OBJECT_SHARING_ADR.md`](MEMORY_OBJECT_SHARING_ADR.md)
  - [`doc/VFS_BLOCK_DEVICE_ADR.md`](VFS_BLOCK_DEVICE_ADR.md)
  - [`doc/TTY_PTY_USERSPACE_ADR.md`](TTY_PTY_USERSPACE_ADR.md)

## 背景

NaOS 已具备面向 capability 的核心原语，包括 `Channel`、`Invocation/Responder`、`MemoryObject`、pipe、futex、epoll、信号机制以及 `ttyd`/`vfsd`/`pcied` 等用户态服务。BusyBox、GNU Coreutils 和 Rust 服务还需要一组一致的 POSIX 设备、IPC、文件系统与终端适配边界。

将这些 POSIX 语义直接塞入 kernel 会扩大内核策略面；让用户态 broker 搬运字节又会引入多余拷贝、调度和背压路径。需要明确哪些功能由 kernel 提供通用机制，哪些由用户态服务提供命名、权限与 POSIX 兼容策略。

## 决策

NaOS 采用以下分层：

1. `vdevd` 以强类型协议暴露系统虚拟设备；mlibc 负责 `/dev/*` 路径和 POSIX fd 语义。
2. `shmd`、`fifod`、`udsd` 只管理名称、权限和对象撮合；连接建立后把 kernel `MemoryObject`、pipe 或 `Channel` capability 交给端点，数据不经过 daemon 转发。
3. kernel 只实现与 readiness 紧密相关的通用事件源机制（`eventfd`、`timerfd`、`signalfd`），进程退出 readiness 复用 `Process` handle 作为 `pidfd`；不把路径命名空间或协议策略放入 kernel。
4. `flock` 状态机作为无 OS 依赖的公共 Rust crate，由持有 `File` endpoint 的文件系统服务承载，并随 endpoint 生命周期清理。
5. `tmpfsd` 作为用户态文件系统 worker，通过既有 VFS mount transaction 挂载到 `/tmp`。
6. `gettyd` 作为终端桥接服务，把 HVC/串口 byte stream 接到 `ttyd` PTY；驱动和 PTY 服务不互相耦合。

### 设计原则

1. **不做内核 `devfs` / 不把虚拟设备做成文件系统**：虚拟设备以 NaOS URI（`naos://system/dev/...`）与强类型 IDL 暴露，由独立用户态守护进程 `vdevd` 托管，`mlibc` 负责 POSIX `/dev/*` 路径兼容。
2. **控制面与数据面严格分离（零中转）**：
   - `fifod`、`udsd`、`shmd` 仅负责命名、权限校验与连接/对象撮合；
   - 数据面直接复用内核原语（`pipe`、`Channel`、`MemoryObject`）并直接接入内核 `epoll`，绝不在用户态 daemon 中转字节流。
3. **高吞吐优先的专用 IDL**：针对 `null`/`zero`/`full`/`urandom`/`rtc` 提供专用 IDL，使无状态设备可走用户态零 IPC 快路径，有状态高吞吐设备（`urandom`）走 `MemoryObject` 批量数据面。
4. **最小内核面**：内核仅扩展与 `epoll` 紧耦合的通用事件源对象（`eventfd`、`timerfd`、`signalfd`、复用 `Process` 的 `pidfd`），不向内核引入路径命名空间或协议策略。

## 不属于本 ADR 的范围

- **不实现**内核态或 VFS 态 `devfs` 文件系统。
- **不实现** POSIX Message Queue（`mq_open` / `mqueue`）。
- **不实现** System V IPC（`shmget`、`semget`、`msgget`）。
- **不实现**跨机器/分布式文件锁；本期锁机制聚焦单机 `flock`（`fcntl` 字节范围记录锁作为后续扩展预留）。

---

## 总体架构与边界

```mermaid
flowchart TB
    subgraph App["用户态应用 / BusyBox / Coreutils / Rust 服务"]
        POSIX["POSIX API (open / shm_open / mkfifo / socket / flock / epoll)"]
        Native["NaOS Native API (ServiceDirectory / NaoIDL)"]
    end

    subgraph Mlibc["mlibc 适配层 (POSIX 兼容边界)"]
        DevRoute["/dev/* 路由 & 无状态快路径\n(/dev/null,zero,full,urandom,rtc,fd/*)"]
        IpcRoute["IPC 适配\n(shm_open / mkfifo / AF_UNIX / flock)"]
    end

    subgraph Daemons["用户态控制面守护进程 (Rust + servicekit)"]
        Vdevd["vdevd\nnaos://system/dev/*"]
        Shmd["shmd\nnaos://system/shm"]
        Fifod["fifod\nnaos://system/fifo"]
        Udsd["udsd\nnaos://system/uds"]
        VfsWorker["vfsd / exfatd / tmpfsd\n(VFS + 公共 flock 锁表)"]
        Gettyd["gettyd\n(VirtioConsole/Serial <-> ttyd PTY)"]
    end

    subgraph Kernel["NaOS 内核 (数据面与事件原语)"]
        Pipe["Kernel Pipe"]
        Chan["Kernel Channel\n(支持 capability/SCM_RIGHTS)"]
        MemObj["MemoryObject\n(NA_MEMORY_MAP_SHARED)"]
        Epoll["Kernel Epoll\n(eventfd / timerfd / signalfd / pidfd)"]
    end

    POSIX --> Mlibc
    Native --> Daemons
    DevRoute --> Vdevd
    IpcRoute --> Shmd
    IpcRoute --> Fifod
    IpcRoute --> Udsd
    IpcRoute --> VfsWorker

    Vdevd -. "MemoryObject 批量填充 / Capability" .-> MemObj
    Shmd -. "下发 MemoryObject Capability" .-> MemObj
    Fifod -. "配对后下发 Pipe Capability" .-> Pipe
    Udsd -. "连接建立后下发 Channel Pair" .-> Chan
    Pipe --> Epoll
    Chan --> Epoll
```

### 服务与 URI 规划

| 组件 | 运行态位置 | ServiceDirectory URI | 核心职责 |
|---|---|---|---|
| `vdevd` | 用户态守护进程 | `naos://system/dev`（及子项 `naos://system/dev/{null,zero,full,urandom,rtc}`） | 虚拟设备权限校验、专用 IDL、熵池聚合、RTC 封装 |
| `shmd` | 用户态守护进程 | `naos://system/shm` | 命名 `MemoryObject` 注册表（`shm_open` / `shm_unlink`） |
| `fifod` | 用户态守护进程 | `naos://system/fifo` | FIFO 命名与读写端配对，下发内核 `pipe` |
| `udsd` | 用户态守护进程 | `naos://system/uds` | `AF_UNIX` 地址绑定与连接撮合，下发内核 `Channel` 对 |
| `tmpfsd` | 用户态 FS worker | `naos://service/fs/tmpfs`（挂载至 `/tmp`） | 纯内存 POSIX 文件系统，支持权限、软硬链接与 unlink 保活 |
| `gettyd` | 用户态守护进程 | 消费 `naos://system/pci/console` 与 `naos://system/terminal` | 监听 HVC / 串口连接，自动向 `ttyd` 申请 PTY 并托管 `/bin/sh` |
| `flock` 锁表 | 公共 Rust crate | 复用 `File` 协议扩展 | 嵌入 `vfsd`、`exfatd`、`tmpfsd`，随 `File` endpoint 生命周期自动释放 |
| `epoll` 事件源 | 内核 | 系统调用 / `kobject` | `pidfd`、`eventfd`、`timerfd`、`signalfd` |

---

## 内核 `epoll` 事件源

NaOS 内核的 [`epoll::observed_events()`](../naos/src/kernel/ipc/epoll.cc) 统一读取目标 `kobject::capability_signals()` 并通过 watcher 机制唤醒等待者。因此四类事件源只需实现统一的信号位与通知接口，即可无缝接入现有 `epoll` 与 Tokio/Mio 反应器。

### 系统调用与 ABI 边界（热路径优先）

为避免 `eventfd`/`timerfd` 在高并发事件循环中产生重型 `Invocation` 分配开销，创建与读写直接走轻量系统调用（当前 `naos/include/naos/abi.h` 中 `NA_SYSCALL_COUNT = 54`）：

| 对象 | 建议系统调用 / 复用原语 | Binding 类型 | 说明 |
|---|---|---|---|
| **`pidfd`** | 复用 `NA_SYSCALL_PROCESS_HANDLE_OPEN` | 复用现有 `Process` | **零新增 syscall**；只需扩展 `Process` 对象的 epoll 信号与通知 |
| **`eventfd`** | `NA_SYSCALL_EVENTFD_CREATE(initval, flags, *out)`<br>`NA_SYSCALL_EVENTFD_READ(handle, *out_val)`<br>`NA_SYSCALL_EVENTFD_WRITE(handle, val)` | `NA_BINDING_EVENTFD` | 64 位原子计数器，读写均为 O(1) 无堆分配 |
| **`timerfd`** | `NA_SYSCALL_TIMERFD_CREATE(clock_id, flags, *out)`<br>`NA_SYSCALL_TIMERFD_SETTIME(handle, flags, *new, *old)`<br>`NA_SYSCALL_TIMERFD_GETTIME(handle, *cur)`<br>`NA_SYSCALL_TIMERFD_READ(handle, *out_expirations)` | `NA_BINDING_TIMERFD` | 绑定内核高精度 timer，支持绝对时间（`TFD_TIMER_ABSTIME`）与周期触发 |
| **`signalfd`** | `NA_SYSCALL_SIGNALFD_CREATE(handle_or_invalid, *mask, flags, *out)`<br>`NA_SYSCALL_SIGNALFD_READ(handle, *out_siginfo)` | `NA_BINDING_SIGNALFD` | 传入已有 handle 时按 Linux 语义就地更新 `mask` |

> **关闭与继承**：四类对象均为标准内核 capability handle，统一使用 `NA_SYSCALL_HANDLE_CLOSE` 关闭，并遵循 `NA_HANDLE_FLAG_CLOEXEC` 与 `NA_SYSCALL_HANDLE_DUPLICATE` 规则。

### `capability_signals()` 状态转换表

| 对象 | `NA_SIGNAL_READABLE` / `COMPLETED` 置位条件 | 清位条件 | `NA_SIGNAL_WRITABLE` 条件 | 关键边界规则 |
|---|---|---|---|---|
| **`pidfd`** | 目标进程进入 zombie/terminated 状态（置 `NA_SIGNAL_COMPLETED`） | 永不清位（一次性） | 不适用 | 注册 `epoll` 时若进程已退出，必须立即触发可读；`Process` handle 持有不影响子进程被 `waitpid` 回收前的退出码可见性 |
| **`eventfd`** | `count > 0` | `read` 后 `count == 0` | `count < UINT64_MAX - 1` | `write(UINT64_MAX)` 返回 `EINVAL`；溢出时 `NONBLOCK` 返回 `EAGAIN`，阻塞模式等待直到可容纳；`SEMAPHORE` 模式 `read` 每次仅减 1 返回 `1` |
| **`timerfd`** | `expirations > 0` | `read` 读取后清零，或 `settime` 取消/重设时清零 | 不适用 | 周期定时器多次到期累加 `expirations`；`close` 时必须安全注销内核 timer 回调防止 UAF |
| **`signalfd`** | `(current_pending_signals & mask) != 0` | `read` 消费完所有匹配信号后清零 | 不适用 | `SIGKILL`/`SIGSTOP` 不可捕获；进程收到匹配信号时由 `signal.cc` 唤醒关联 `signalfd` 的 epoll watcher |

---

## 虚拟设备守护进程 `vdevd`

### 覆盖设备与本地/远程边界

- **由 `vdevd` 托管**（`naos://system/dev/...`）：`null`、`zero`、`full`、`urandom`（兼容 `/dev/random`）、`rtc`（兼容 `/dev/rtc0`）。
- **由 `mlibc` 本地处理**（不经过 `vdevd`）：`/dev/stdin`、`/dev/stdout`、`/dev/stderr`、`/dev/fd/<N>`（进程私有语义，直接 `dup` 当前进程 fd 表）。

### 专用 IDL 与数据路径

> Scope 编号紧接现有最大 `@scope(58)`（`VirtioConsole`）顺延分配。

#### (1) 无状态伪设备协议 `PseudoDevice`（`null` / `zero` / `full`）

```naidl
library naos.system;

// kind: 1 = Null, 2 = Zero, 3 = Full
protocol PseudoDevice @revision(1) @features(0) @uapi_name("PSEUDO_DEVICE") {
    method describe @id(1) @errors(EIO) -> {
        u32 kind @id(1);
        u32 flags @id(2);
    };
    // 兜底数据面：供原生客户端或未启用快路径的继承 handle 使用
    method read @id(2) @max_bytes(65536) @errors(EINVAL, EIO) {
        u64 size @id(1);
        handle<memory_object, memory_object_write + memory_object_map + transfer, duplicate> buffer @id(2);
    } -> {
        u64 count @id(1);
    };
    method write @id(3) @max_bytes(65536) @errors(ENOSPC, EINVAL, EIO) {
        u64 size @id(1);
        handle<memory_object, memory_object_read + memory_object_map + transfer, duplicate> buffer @id(2);
    } -> {
        u64 count @id(1);
    };
};
```

**零 IPC 快路径与安全边界**：
1. `mlibc` 执行 `open("/dev/null" | "/dev/zero" | "/dev/full")` 时，先向 `vdevd` 请求打开并获得 `PseudoDevice` capability（完成 `initd` namespace 权限校验）。
2. `mlibc` 在本地 fd 表项中记录 `pseudo_kind`（同时保留真实 capability handle 以便 `fork`/`spawn`/`dup` 跨进程传递）。
3. 后续 `read`/`write` 直接在用户态执行：**`null` 写直接返回 `len`、读返回 `0`；`zero` 读 `memset(buf, 0, len)`、写返回 `len`；`full` 读 `memset(buf, 0, len)`、写返回 `ENOSPC`**——零 syscall、零 IPC，达到纯内存带宽。
4. 若子进程通过 bootstrap 继承了该 handle（例如 shell 重定向 `cmd >/dev/null`），首次识别到 `NA_SCOPE_PSEUDO_DEVICE` 时调用一次 `describe()` 即可进入同样的零 IPC 快路径。

#### (2) 高吞吐随机流（对齐现有 `EntropySource`）

复用/对齐 [`idl/system/entropy_source.naidl`](../idl/system/entropy_source.naidl)：
- **熵池与种子策略**：
  - `vdevd` 启动时优先连接 `naos://system/pci/rng`（VirtIO RNG）拉取初始 256-bit 种子，并与内核 `NA_SYSCALL_GETRANDOM` 异或混合，驱动用户态 ChaCha20 CSPRNG。
  - 若硬件无 `rdseed`/`rdrand` 且无 VirtIO RNG，**禁止静默使用固定常量种子**；应明确记录警告日志并按启动配置决定是阻塞 `/dev/random` 还是返回 `EIO`。
  - 每输出 64 MiB 或每隔 5 分钟后台异步重播一次硬件熵。
- **吞吐优化**：
  - 大块读取（≥ 4 KiB）直接通过 `EntropySource.read(size, memory_object)` 批量填充（单次上限 64 KiB）；
  - 小块读取由 `mlibc` 维护一个带锁的 4 KiB 进程缓冲（`fork` 后必须清空缓冲，防止父子进程读到相同随机序列！）。

#### (3) 实时时钟协议 `RtcClock`（`rtc`）

```naidl
library naos.system;

struct RtcTime {
    u16 year @id(1);
    u8 month @id(2);   // 1..12
    u8 day @id(3);     // 1..31
    u8 hour @id(4);    // 0..23
    u8 minute @id(5);  // 0..59
    u8 second @id(6);  // 0..59
    u8 weekday @id(7); // 0..6
};

protocol RtcClock @revision(1) @features(0) @uapi_name("RTC_CLOCK") {
    method read_time @id(1) @errors(EIO) -> {
        RtcTime time @id(1);
    };
    method set_time @id(2) @rights(rtc_admin) @errors(EACCES, EINVAL, EIO) {
        RtcTime time @id(1);
    } ->;
    method get_alarm @id(3) @errors(ENOTSUP, EIO) -> {
        u8 enabled @id(1);
        RtcTime time @id(2);
    };
    method set_alarm @id(4) @rights(rtc_admin) @errors(EACCES, EINVAL, ENOTSUP, EIO) {
        u8 enabled @id(1);
        RtcTime time @id(2);
    } ->;
};
```

- `mlibc` 若遇到 `ioctl(fd, RTC_RD_TIME, &tm)`，在边缘层直接翻译为 `RtcClock.read_time()`，不暴露裸硬件 `ioctl`。

### `mlibc` 路径与元数据一致性
- `/dev/{null,zero,full,urandom,random,rtc,rtc0}` 在 `open`/`openat`/`stat`/`lstat`/`fstat`/`access` 中必须保持一致：
  - `st_mode` 返回 `S_IFCHR | 0666`（`rtc` 默认 `0644`）；
  - `isatty()` 返回 `0`（`ENOTTY`）；
  - `lseek()` 对 `null`/`zero`/`full` 返回 `0`，对 `urandom`/`rtc` 返回 `ESPIPE`。

---

## 命名共享内存服务 `shmd`

- **URI**：`naos://system/shm`
- **协议 `SharedMemoryManager`**：

```naidl
library naos.system;

protocol SharedMemoryManager @revision(1) @features(0) @uapi_name("SHARED_MEMORY_MANAGER") {
    method open @id(1) @max_bytes(512) @errors(EEXIST, ENOENT, EINVAL, EACCES, ENOSPC, ENOMEM) {
        bytes<256> name @id(1);
        u32 open_flags @id(2); // O_RDONLY / O_RDWR / O_CREAT / O_EXCL / O_TRUNC
        u32 mode @id(3);
    } -> {
        handle<memory_object, memory_object_read + memory_object_map + transfer, duplicate> object @id(1);
        u64 size @id(2);
    };
    method unlink @id(2) @max_bytes(512) @errors(ENOENT, EINVAL, EACCES) {
        bytes<256> name @id(1);
    } ->;
};
```

- **关键细节**：
  1. **名称规范化与安全校验**：允许前导单个 `/`（如 `"/my_shm"` 与 `"my_shm"` 归一化为 `"my_shm"`）；禁止中间包含 `/`、`..`、`.`、空字符串或长度 > 255，违规返回 `EINVAL`。
  2. **权限衰减**：以 `O_RDONLY` 打开时，`shmd` 在 duplicate `MemoryObject` capability 前剥离 `memory_object_write` 权限，内核在 `NA_SYSCALL_MEMORY_MAP` 时强制拒绝 `PROT_WRITE`。
  3. **`ftruncate` 与大小同步**：POSIX 常见用法是 `shm_open`（初始 size = 0）后立刻调 `ftruncate(fd, N)` 再 `mmap`。`mlibc` 需直接对持有的 `MemoryObject` 句柄执行 resize/truncate，并确保其他已打开同一对象的进程 `fstat()` 能看到最新大小。
  4. **配额限制**：默认单服务上限 256 个命名对象、单对象上限 64 MiB、总容量上限 128 MiB（可配置），防止恶意创建耗尽物理内存。

---

## 命名管道服务 `fifod`

- **URI**：`naos://system/fifo`
- **状态机与配对规则**：

```mermaid
stateDiagram-v2
    [*] --> Idle: create(name)
    Idle --> ReaderWaiting: open(Read, blocking)
    Idle --> WriterWaiting: open(Write, blocking)
    Idle --> Connected: open(ReadWrite) / open(Read, O_NONBLOCK)
    ReaderWaiting --> Connected: open(Write) [分配内核 pipe 并唤醒所有读等待者]
    WriterWaiting --> Connected: open(Read) [分配内核 pipe 并唤醒所有写等待者]
    Connected --> Connected: 后续 open(Read/Write) 复用同一内核 pipe
    Connected --> Idle: 所有读端与写端均已关闭 (重建新实例时分配新 pipe)
```

- **POSIX 关键边界**：
  1. **非阻塞打开**：
     - `open(O_RDONLY | O_NONBLOCK)`：即使无写端也**立即成功**，返回内核 pipe 读端；
     - `open(O_WRONLY | O_NONBLOCK)`：若当前无读端，立即返回 `ENXIO`。
  2. **读写双向打开（`O_RDWR`）**：POSIX/Linux 扩展语义，永不阻塞，直接确保当前实例已分配内核 pipe 并返回。
  3. **多读多写共享**：处于 `Connected` 状态期间，后续打开同一路径的进程获得的是**同一对内核 pipe** 的 duplicated 读端或写端 capability，保证多生产者/多消费者原子写（≤ `PIPE_BUF`）语义。
  4. **阻塞取消**：等待配对期间若客户端收到信号取消 `Invocation`，`fifod` 必须安全地将其从等待队列移除，不能向已取消的请求下发 pipe handle 造成句柄泄漏。
  5. **VFS 衔接**：第一阶段 `fifod` 先维护独立命名空间（`mlibc` 侧路由 `mkfifo`/`open`）；第二阶段在 `vfsd`/`tmpfsd` 引入 `S_IFIFO` 目录项元数据，使 `ls -l`、`stat`、`rename`、`unlink` 与普通文件完全一致，打开该节点时由 `vfsd` 委托 `fifod` 完成配对。

---

## Unix Domain Socket 服务 `udsd`

- **URI**：`naos://system/uds`
- **协议 `UnixSocketManager`（控制面）**：

```naidl
library naos.system;

// sock_type: 1 = STREAM, 2 = DGRAM, 3 = SEQPACKET
// addr_kind: 1 = Path, 2 = Abstract
protocol UnixSocketManager @revision(1) @features(0) @uapi_name("UNIX_SOCKET_MANAGER") {
    method bind @id(1) @max_bytes(512) @errors(EADDRINUSE, EINVAL, EACCES, ENOMEM) {
        u32 sock_type @id(1);
        u32 addr_kind @id(2);
        bytes<256> address @id(3);
    } -> {
        handle<unix_socket_listener, transfer, move> listener @id(1);
    };
    method connect @id(2) @max_bytes(512) @errors(ECONNREFUSED, ENOENT, EPROTOTYPE, EAGAIN, EINVAL) {
        u32 sock_type @id(1);
        u32 addr_kind @id(2);
        bytes<256> address @id(3);
        u32 flags @id(4); // O_NONBLOCK
    } -> {
        handle<channel, transfer, move> peer_channel @id(1);
    };
};

protocol UnixSocketListener @revision(1) @features(0) @uapi_name("UNIX_SOCKET_LISTENER") {
    method listen @id(1) @errors(EINVAL) {
        u32 backlog @id(1);
    } ->;
    method accept @id(2) @errors(EAGAIN, EINVAL, ECONNABORTED) {
        u32 flags @id(1); // O_NONBLOCK
    } -> {
        handle<channel, transfer, move> peer_channel @id(1);
    };
};
```

- **数据面与关键边界**：
  1. **`SOCK_STREAM` / `SOCK_SEQPACKET` 零中转**：`connect` 与 `accept` 配对时，`udsd` 调用 `NA_SYSCALL_CHANNEL_CREATE` 创建一对内核 `Channel`，分别返回给两端。
     - `SOCK_SEQPACKET` 直接天然对应内核 `Channel` 的消息边界；
     - `SOCK_STREAM` 在 `mlibc` 侧对 `Channel` 做流式读取缓冲（单次 `recv` 未读完的消息余部保留在本地缓冲，供下次 `recv` 继续消费）；
     - **`SCM_RIGHTS`**：直接复用内核 `Channel` 的随消息 capability 传递能力（发送方 `dup`/转移 fd 对应的底层 handle，接收方自动装配进进程 fd 表）。
  2. **`socketpair(AF_UNIX, ...)`**：完全不经过 `udsd`，`mlibc` 直接调用 `NA_SYSCALL_CHANNEL_CREATE`。
  3. **`SOCK_DGRAM`（二期）**：
     - 已 `connect()` 的 DGRAM 可直接下发直连 `Channel`；
     - 无连接 `sendto(addr)`/`recvfrom()` 由 `udsd` 提供有界消息路由（单条消息附带源地址与可选 capability）。
  4. **断连清理**：`UnixSocketListener` endpoint 断开（监听进程退出/崩溃）时，`udsd` 自动回收地址绑定（抽象命名空间立即释放），并对等待中的 `connect` 返回 `ECONNREFUSED`。

---

## 文件锁 `flock`（公共锁表 crate）

### 归属与协议扩展
- **模块形态**：独立无 OS 依赖的纯 Rust crate `naos-file-lock`，集成到持有 `File` endpoint 生命周期的服务端（`exfatd`、`tmpfsd`、`vfsd`）。
- **在 [`idl/system/file.naidl`](../idl/system/file.naidl) 新增方法**：

```naidl
// operation: 1 = LOCK_SH, 2 = LOCK_EX, 3 = LOCK_UN
// flags: bit 0 = LOCK_NB
method flock @id(15) @errors(EWOULDBLOCK, EINTR, EINVAL, EBADF) {
    u32 operation @id(1);
    u32 flags @id(2);
} ->;
```

### 状态机与并发规则

每个 `(mount_id, inode_id)` 维护一条 `LockEntry`：
- `holders`: `HashMap<FileSessionId, LockMode>`（当前持锁集合：全部为 `Shared`，或仅有一个 `Exclusive`）。
- `waiters`: `VecDeque<Waiter { session_id, mode, responder }>`（先进先出等待队列）。

**状态转换与防死锁规则**：
1. **重复加同级锁**（如已持 `SH` 再加 `SH`，或已持 `EX` 再加 `EX`）：幂等立即成功。
2. **降级（`EX -> SH`）**：原子改为 `SH`，并**立即唤醒队头所有连续的 `SH` waiter**（遇到 `EX` waiter 停止，避免饥饿）。
3. **升级（`SH -> EX`）**：
   - 若自己是唯一 `SH` 持锁者：原子升级为 `EX` 立即成功；
   - 若存在其他 `SH` 持锁者：**按 Linux/BSD `flock` 标准语义，先释放自身原有的 `SH` 锁**（防止两个 `SH` 同时升级互相死锁），`LOCK_NB` 直接返回 `EWOULDBLOCK`，阻塞模式入 `waiters` 队列等待。
4. **解锁与进程崩溃自动清理**：
   - 收到 `LOCK_UN` 或 `File` endpoint 触发 `peer_closed` 时，从 `holders` 移除该 `FileSessionId` 并同时清理其在 `waiters` 中可能挂起的请求，随后从 `waiters` 队头按序唤醒兼容的等待者（队头为 `EX` 仅唤醒 1 个；队头为 `SH` 连续唤醒所有相邻 `SH`）。
5. **`dup` / `fork` 语义**：因为锁绑定在 `FileSessionId`（Open File Description）而非进程 PID，`dup` 或 `fork` 复制同一个 `File` capability 时共享同一把锁，内核引用计数归零导致 endpoint 真正关闭时才自动解锁，天然吻合 POSIX/BSD `flock` 语义。

---

## 内存临时文件系统 `tmpfsd`

- **URI 与挂载**：`naos://service/fs/tmpfs`，作为标准用户态文件系统 worker，遵循 [`VFS_BLOCK_DEVICE_ADR.md`](VFS_BLOCK_DEVICE_ADR.md) 的 `MountControl` / `MountTicket` 事务接入 `vfsd`，由 `initd` 在 `vfsd` 就绪后拉起并挂载至 `/tmp`。
- **内部数据模型**：
  - `InodeTable`：按 `inode_id` 存储 `RegularFile`（页块/可扩展 `MemoryObject`）、`Directory`（`BTreeMap<String, InodeId>`）、`Symlink`（目标路径字符串）、`Fifo`/`Socket`（占位元数据）；
  - **引用计数双维度**：`nlink`（目录项硬链接数）+ `open_count`（活跃 `File` endpoint 数）。仅当 `nlink == 0 && open_count == 0` 时释放内存页，完整支持“打开后 `unlink` 继续读写”的经典 POSIX 模式；
  - 完整保存 `mode`、`uid`、`gid`、`atime`/`mtime`/`ctime`；
  - 内置 `naos-file-lock` 支持 `/tmp` 下的 `flock`。
- **容量与配额**：
  - 默认单实例上限：最大总字节数 `64 MiB`、最大 inode 数 `8192`（可通过启动参数调整）；
  - 写入或创建超限时返回 `ENOSPC`，文件截断/删除后立即归还配额计数。

---

## HVC / 串口会话桥接器 `gettyd`

- **定位**：仿照 `consoled` 作为图形终端前端的模式，做一个轻量的字节流终端桥接服务（由 `initd` 托管），将 `VirtioConsole`（`/dev/hvc*`）或未来 `seriald`（`/dev/ttyS*`）的底层字节流与 `ttyd` 的 PTY 闭环，避免驱动与 `ttyd` 互相耦合。
- **`VirtioConsole` 协议补充**（[`idl/system/virtio_console.naidl`](../idl/system/virtio_console.naidl)）：
  - 新增 `watch_port_events(last_seq: u64) -> { seq, port_id, flags, cols, rows }`（长轮询/异步挂起，端口 `PORT_FLAG_HOST_CONNECTED` 或窗口尺寸变化时立即返回），彻底消除轮询开销。
- **单端口生命周期状态机**：

```mermaid
stateDiagram-v2
    [*] --> Idle: 发现 role="tty" 端口
    Idle --> Active: HOST_CONNECTED=1\nopen_port + create_pty + spawn(/bin/sh)
    Active --> Active: 双向转发 Stream <-> TerminalMaster\n同步窗口尺寸变化 (TIOCSWINSZ)
    Active --> Teardown: HOST_CONNECTED=0 / Stream EOF / Shell 退出
    Teardown --> Idle: 关闭 TerminalMaster (触发 SIGHUP)\n回收子进程 & close_port
```

- **防重启风暴**：若宿主机保持连接而 `/bin/sh` 在 1 秒内连续异常退出超过 3 次，采用指数退避（200ms → 500ms → 1s → 2s）后再重建会话，并输出一条诊断日志。
- **统一扩展性**：内部抽象 `ByteConsoleBackend` trait（`open_stream()` + `watch_resize()`），未来引入传统 16550 UART 服务 `seriald` 时直接接入同一套 `gettyd` 逻辑。

---

## `initd-config/services.toml` 最小权限矩阵

遵循 NaOS 最小权限与 capability 隔离原则，新增服务仅声明必要的 URI 权限：

| 服务 | `phase` | `provides` (listen) | `connect` / `resolve` 最小依赖 |
|---|---|---|---|
| **`vdevd`** | `system` | `naos://system/dev`（及子 URI） | `resolve`: `naos://system/pci/rng`（可选）、`naos://kernel/null`（若复用） |
| **`shmd`** | `system` | `naos://system/shm` | 无外部服务依赖（仅内核 `NA_SYSCALL_MEMORY_CREATE`） |
| **`fifod`** | `system` | `naos://system/fifo` | 无外部服务依赖（仅内核 `NA_SYSCALL_PIPE_CREATE`） |
| **`udsd`** | `system` | `naos://system/uds` | 无外部服务依赖（仅内核 `NA_SYSCALL_CHANNEL_CREATE`） |
| **`tmpfsd`** | `system` | `naos://service/fs/tmpfs` | `connect`: `naos://service/fs/vfs/admin`（仅限挂载 `/tmp` 所需权限） |
| **`gettyd`** | `system` | 无 | `connect`: `naos://system/pci/console`（可选）、`naos://system/terminal`、`naos://service/fs/vfs`（用于打开 `/bin/sh`） |
| **普通用户会话 (`[session.namespace]`)** | — | — | `connect`: `naos://system/dev`、`naos://system/shm`、`naos://system/fifo`、`naos://system/uds` |

---

## 实施顺序与验证标准

以下阶段是实施建议，不改变前述架构决策，也不代表当前实现状态；每阶段完成后应由对应服务、兼容层和集成测试验证列出的行为。

所有跨平台 Rust 服务严格执行双阶段验证：
1. **Linux 预检**：`cargo test --locked --workspace`（覆盖锁表状态机、配对队列、并发断连清理、协议编解码与 UDS 适配测试）；
2. **NaOS 目标验收**：构建完整系统镜像，在 QEMU 中通过 `/etc/init.sh` 冒烟测试验证端到端行为，并检查 `kernel_out.log` 无 panic/leak。

| 阶段 | 交付内容 | 核心验收标准 |
|---|---|---|
| **Phase 1** | 内核 `epoll` 四件套（`pidfd`、`eventfd`、`timerfd`、`signalfd`） | `epoll_wait` 并发验证四类事件源的唤醒、非阻塞、边缘清空、多进程退出与无泄漏回收 |
| **Phase 2** | `vdevd` + 专用 IDL + `mlibc` `/dev/{null,zero,full,urandom,rtc}` & `/dev/fd/*` | BusyBox/Coreutils 重定向 `>/dev/null`、`dd if=/dev/zero` 吞吐验证、`head -c 64 /dev/urandom`（含 `fork` 后随机流不重复）、`/dev/full` 返回 `ENOSPC`、`stat /dev/null` 通过 |
| **Phase 3** | `shmd` + `fifod` + `udsd` | 多进程 `shm_open`/`ftruncate`/`mmap`/`unlink` 生命周期；`mkfifo` 阻塞与 `O_NONBLOCK`/`ENXIO` 配对；`AF_UNIX` `connect`/`accept`/`socketpair` 与 `SCM_RIGHTS` 传递 handle |
| **Phase 4** | `naos-file-lock`（`flock`）+ `File.flock` IDL + `tmpfsd`（`/tmp`） | `/tmp` 软硬链接、unlink 后继续读写与配额上限；`exfatd`/`tmpfsd` 共享/排他锁、`LOCK_NB`、升级/降级及持锁进程 `SIGKILL` 后自动解锁 |
| **Phase 5** | `VirtioConsole.watch_port_events` + `gettyd`（HVC ↔ `ttyd` 桥接） | QEMU 连接 hvc 端口自动分配 PTY 并弹出可用 `/bin/sh`；宿主机断开重连自动 `SIGHUP` 清理旧会话并拉起新会话 |
