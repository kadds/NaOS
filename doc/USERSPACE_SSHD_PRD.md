# NaOS `sshd` 产品需求与架构设计（PRD）

## 1. 背景与目标

NaOS 目前已经具备以下核心用户态与标准库基础设施：

- **网络栈与同步标准库**：`netd`（`naos://system/net`，基于 `smoltcp`）提供 `NetStack` / `TcpListener` / `TcpStream` / `UdpSocket`；`rust-naos` 的 `std::net`（`library/std/src/sys/net/connection/naos.rs`）已原生对接 `netd`。
- **认证与用户会话**：`authd`（`naos://system/auth`）提供 `verify_credentials` 与 `open_session`，支持按目标用户 `uid/gid/groups/shell` 派生受控子进程。
- **终端与管道**：`ttyd`（`naos://system/terminal`）提供 PTY 创建与窗口尺寸控制；`fifod`（`naos://system/fifo`）提供匿名/命名管道能力。
- **内核熵源**：内核提供 `_s_getrandom` 系统调用，`rust-naos` 与 `naos-runtime` 已接入 `__naos_runtime_getrandom`。
- **异步运行时与服务托管**：`naos/third_party/mio` + `naos/third_party/tokio` 提供基于 NaOS capability epoll 的异步运行时，`initd` 通过 `naos/src/usr/rust/initd-config/services.toml` 声明式托管系统服务。

为了支持使用标准 OpenSSH 客户端安全登录 NaOS、运行交互式 Shell 及远程命令，本 PRD 规划在**补齐 `mio::net` / `tokio::net` 与 `getrandom` 生态基础能力**的前提下，基于 crates.io 原版 **`russh`**（零第三方源码修改）实现 NaOS 原生守护进程 **`sshd`**（`/bin/sys/sshd`）。

### 核心目标

1. **标准栈优先，生态复用**：补齐 `mio::net` 与 `tokio::net` 的 NaOS 后端，让 `russh` 以及后续所有基于 Tokio 网络的 Rust 开源 crate（如 `hyper`、`axum`、`russh-sftp`）无需修改源码即可在 NaOS 上编译运行。
2. **零第三方源码修改**：`russh` 与 `getrandom` 均直接使用 crates.io 原版（`russh` 启用纯 Rust 密码学后端，避开 `ring` / `aws-lc-rs` 的 C/汇编编译链；`getrandom` 通过官方 `custom` backend 回调转调 `_s_getrandom`）。
3. **严格复用 NaOS 能力边界**：认证与进程派生走 `authd`（无需修改 `authd` 源码），交互终端走 `ttyd`，非交互命令流走 `fifod`，服务启停与最小权限由 `services.toml` 声明。
4. **双阶段可验证**：平台无关协议与会话逻辑在 Linux 宿主机通过 `cargo test --locked --workspace` 完整预检，再在 NaOS QEMU 镜像上通过真实 OpenSSH 客户端做端到端验收。

---

## 2. 产品需求（PRD）

### 2.1 分期范围

| 阶段 | 功能范围 | 验收标准 |
| :--- | :--- | :--- |
| **Phase 1（MVP）** | - 补齐 `mio::net` + `tokio::net`（NaOS TCP/UDP 异步支持）<br>- 补齐 `getrandom` custom backend 对接 `_s_getrandom`<br>- `sshd` 通过 `services.toml` 随系统自启，默认监听 `0.0.0.0:22`<br>- SSH-2 传输层（纯 Rust 现代算法套件）<br>- 持久化 Ed25519 Host Key（首次启动自动生成至 `/etc/ssh/ssh_host_ed25519_key`）<br>- **密码认证**（对接 `authd::verify_credentials`）<br>- **交互式 PTY Shell**（`pty-req` + `shell` + `window-change`）<br>- **非交互命令执行**（`exec`，stdout/stderr 分离并回传退出码）<br>- `util/run.py --ssh-port <PORT>` 宿主机端口转发支持 | 宿主机执行 `ssh -p 2222 root@127.0.0.1` 密码登录后可正常操作 `/bin/sh`，支持 `Ctrl+C`、窗口 resize、`exit`；`ssh -p 2222 root@127.0.0.1 "uname -a"` 正确输出并返回退出码；客户端异常断开后远端 shell 进程被干净回收；重启后 Host Key 指纹保持不变。 |
| **Phase 2（增强）** | - **公钥认证**（`ssh-ed25519`，读取 `~/.ssh/authorized_keys`）<br>- `/etc/ssh/sshd_config` 基础配置解析（监听端口、认证开关、最大并发连接数等）<br>- 登录失败退避限速<br>- 环境变量白名单传递（`TERM`、`LANG` 等） | 支持 `ssh -i id_ed25519` 免密登录；配置修改重启生效；连续错误密码触发限速。 |
| **Phase 3（可选扩展）** | - SFTP 子系统（基于 `russh-sftp` 对接 `vfsd`）<br>- TCP 端口转发（`direct-tcpip`）<br>- Keepalive 与空闲超时断开 | 支持 `scp` / `sftp` 文件传输。 |

### 2.2 非目标（Out of Scope）

- 不兼容已废弃的 SSH-1 协议及弱加密/弱哈希算法（如 `ssh-rsa` SHA-1、CBC 模式、DH group1）。
- 不在内核态实现任何 SSH 逻辑。
- 不引入 OpenSSL / libssh2 / ring / aws-lc-rs 等 C/汇编依赖。

### 2.3 非功能性需求

- **并发与多线程模型**：采用 Tokio 多线程运行时（`multi_thread` worker 池，充分利用 NaOS SMP 多核），避免纯 Rust SSH 握手（X25519 / Ed25519）与加解密阻塞其他活跃会话的终端回显；耗时密钥生成等操作可按需调度至 `spawn_blocking`。
- **连接保护策略**：重点限制**未认证连接数**（类似 OpenSSH `MaxStartups`，默认上限 16，配合 30s 认证超时），防止未授权连接耗尽 `netd` socket、`MemoryObject` 或句柄表；**已认证会话不设过小的硬上限**（主要受系统 PTY / 句柄 / 内存约束，Phase 2 支持按需通过配置调整）。
- **生命周期与防泄漏**：未认证连接 30s 超时断开；客户端断连或 channel 关闭时必须释放对应 `TcpStream`、关闭 PTY master、向子进程组发送 `SIGHUP`（宽限期 2s 后强杀），杜绝孤儿进程。
- **审计与日志**：关键事件（监听启动、Host Key 加载/生成、连接建立/断开、认证结果、会话退出码）输出至 `initd` 分配的标准输出/错误流（`stdout` / `stderr`，由 `services.toml` 的 `stdio` 策略统一托管），不直接写死 `klog`；严禁打印密码、私钥或会话密钥。

---

## 3. 总体架构与三层设计

```mermaid
flowchart LR
    Client["OpenSSH Client (Host)"] -->|"TCP (QEMU hostfwd :2222 -> :22)"| Netd["netd (naos://system/net)"]
    Netd <-->|"TcpListener / TcpStream + MemoryObject + rx/tx event"| MioTokio["mio::net -> tokio::net (NaOS)"]
    MioTokio <-->|"Standard AsyncRead/AsyncWrite"| Russh["russh::server (sshd)"]

    Russh -->|"verify_credentials / open_session"| Authd["authd (naos://system/auth)"]
    Russh -->|"create_pty / open_pty_slave / winsize"| Ttyd["ttyd (naos://system/terminal)"]
    Russh -->|"exec stdout/stderr/stdin pipes"| Fifod["fifod (naos://system/fifo)"]
    Russh -->|"Host Key / Config"| Vfsd["vfsd (naos://service/fs/vfs)"]
    Russh -->|"getrandom custom backend"| KernelRng["Kernel _s_getrandom"]

    Authd -->|"spawn_with_credentials"| Shell["User Shell / Command (/bin/sh)"]
    Ttyd <-->|"PTY Master <-> Slave"| Shell
```

---

## 4. 关键技术设计

### 4.1 基础设施层 1：补齐 `mio::net` 与 `tokio::net`（NaOS 后端）

当前 `naos/third_party/mio` 仅实现了基于 NaOS capability epoll 的 `mio::sys::naos::Selector`，尚未暴露 `mio::net`；因此 `tokio` 在 `target_os = "naos"` 下无法启用 `feature = "net"`。

**实现方案**：
1. **`mio::net`（`naos/third_party/mio/src/sys/naos/net/`）**：
   - 复用 `naos://system/net`（`NetStack` / `TcpListener` / `TcpStream` / `UdpSocket`）协议，提供非阻塞 `TcpListener`、`TcpStream`、`UdpSocket`；
   - 每个 `TcpStream` 维护持久化的读写 `MemoryObject`（例如各 16 KiB，映射在用户态直接拷贝字节，符合 NaOS 数据面规范）；
   - 实现 `mio::event::Source`：将 `netd` 返回的 `rx_event`（可读）与 `tx_event`（可写）capability handle 注册到现有的 `mio::sys::naos::Selector`（同一 epoll 实例，严禁另建 epoll）；
   - `TcpListener::accept`、`TcpStream::read/write`、`UdpSocket::recv_from/send_to` 统一在非阻塞模式下运行，无数据时返回 `io::ErrorKind::WouldBlock`。
2. **`tokio::net`（`naos/third_party/tokio`）**：
   - 在 `tokio` 的 `cfg_net!` 与 `net::tcp` / `net::udp` 模块中放开 `target_os = "naos"`，直接复用 `mio::net::{TcpListener, TcpStream, UdpSocket}`；
   - DNS 解析（`lookup_host`）直接走已实现的 `std::net::ToSocketAddrs`。
3. **收益**：
   - `russh` 无需任何修改即可开启默认 `tokio/net` 编译；
   - `sshd` 在 Linux 与 NaOS 上共享完全一致的 `tokio::net::TcpListener` 监听与连接接收代码。

### 4.2 基础设施层 2：`getrandom` 零源码修改对接 `_s_getrandom`

`russh` 及其纯 Rust 密码学依赖（`ed25519-dalek`、`x25519-dalek`、`rand_core` 等）通过 crates.io 的 `getrandom` 获取 CSPRNG。为遵守**不修改第三方源码**原则：

- 利用 `getrandom` 官方提供的 custom backend 机制，在 NaOS 公共运行时侧（如 `naos-runtime` 或独立薄胶水 crate）绑定到 `naos_sys::_s_getrandom(dest, len, 0)`：
  - 若依赖树包含 `getrandom 0.2`：启用 `features = ["custom"]`，注册 `getrandom::register_custom_getrandom!`；
  - 若依赖树包含 `getrandom 0.3`：在 `target_os = "naos"` 的构建配置中传递 `--cfg getrandom_backend="custom"`，并导出 `#[unsafe(no_mangle)] unsafe extern "Rust" fn __getrandom_v03_custom(...)`。
- 上述机制对 `getrandom` 与 `russh` 完全零侵入，且一次对接后全仓库所有 Rust 服务均可复用。

### 4.3 `sshd` 服务模块设计（`naos/src/usr/rust/sshd`）

```text
naos/src/usr/rust/sshd/
├── Cargo.toml
└── src/
    ├── main.rs          # NaOS 走 servicekit::run("sshd", ...)，Linux 走 host CLI / test
    ├── lib.rs           # 服务端启动与配置组装
    ├── config.rs        # 默认配置与参数（Phase 2 扩展 sshd_config 解析）
    ├── host_key.rs      # /etc/ssh/ssh_host_ed25519_key 加载、自动生成与 0600 权限控制
    ├── server.rs        # russh::server::Server & Handler（连接/认证/channel 状态机）
    ├── session.rs       # 单会话生命周期（PTY/Exec 转发、resize、退出码、SIGHUP 回收）
    ├── backend.rs       # 平台抽象 Trait（AuthBackend / SessionBackend）
    ├── naos_auth.rs     # [cfg(target_os = "naos")] 对接 authd (AuthService)
    └── naos_session.rs  # [cfg(target_os = "naos")] 对接 ttyd (PTY) 与 fifod (Exec 管道)
```

> 注：由于 `tokio::net` 已在基础层统一，**不再需要 `naos_net.rs`**。

### 4.4 认证与会话派生（对接 `authd`，无需修改 `authd`）

经核查 `naos/src/usr/rust/authd/src/store.rs`，`AuthStore::authorize_session` 在 `caller_euid == 0` 时已直接允许通过（同时仍执行 `USER_FLAG_LOCKED | USER_FLAG_NO_LOGIN` 账号状态校验）。

因此 Phase 1 密码认证流程为：
1. `Handler::auth_password(user, password)` 调用 `naos://system/auth` 的 `AuthService::verify_credentials` 校验凭据；
2. 校验完成后立即 zeroize 密码缓冲，仅在连接状态中记录已认证的用户名与 UID（内存中不留存明文密码）；
3. 收到 `shell_request` 或 `exec_request` 时，`sshd`（以系统服务 `euid == 0` 运行）以 `secret_kind = 0 (NONE)` 调用 `AuthService::open_session`，由 `authd` 统一签发目标用户的 UID/GID/Groups 并派生子进程。

### 4.5 交互式 PTY 与非交互 Exec 桥接

1. **交互式 PTY（`pty_request` + `shell_request` / `exec_request`）**：
   - `pty_request`：调用 `TerminalManager::create_pty` 创建 PTY（传入初始 `Winsize` 和交互式 `Termios`），保存 `master`、`slave_locator`、`job_control`；
   - `shell_request` / `exec_request`：调用 `TerminalManager::open_pty_slave` 获取 `slave`，作为 `stdin/stdout/stderr` 传给 `authd::open_session` 启动用户登录 shell（`argv = ["sh", "-i"]` 或 `["sh", "-c", cmd]`）；
   - 双向异步桥接：`russh` channel data -> `TerminalMaster::write`；`TerminalMaster` 可读 -> `Handle::data` 写回 SSH 通道；
   - `window_change_request`：更新 `TerminalMaster` 的 `Winsize`，触发 `SIGWINCH`；
   - 退出与清理：等待子进程退出并读空残留输出后发送 `exit_status_request` + `eof` + `close`；若客户端提前断连，关闭 `master` 并发送 `SIGHUP`（2s 后仍未退出则强杀）。
2. **非交互命令执行（无 PTY 的 `exec_request`）**：
   - 通过 `naos://system/fifo` 创建独立的 `stdin`、`stdout`、`stderr` 管道传给 `authd::open_session`；
   - `stdout` 走 SSH 普通数据流，`stderr` 走 SSH extended data（type = 1），退出后回传准确 `exit_status`。

### 4.6 密码学套件与 Host Key 管理

- **`russh` 特性配置**：禁用默认特征中的 `aws-lc-rs` / `ring`，仅启用纯 Rust 密码学后端（RustCrypto）。
- **默认算法集**：
  - KEX：`curve25519-sha256`
  - Host Key：`ssh-ed25519`
  - Cipher：`chacha20-poly1305@openssh.com`、`aes256-gcm@openssh.com`
  - Compression：`none`
- **Host Key 持久化**：
  - 默认路径：`/etc/ssh/ssh_host_ed25519_key`（OpenSSH PEM 格式，权限 `0600`）；
  - 启动时存在则加载并校验权限；不存在则使用 CSPRNG 自动生成并落盘；若文件系统只读或落盘失败，则回退为内存临时密钥并记录警告日志，不阻塞启动。

### 4.7 自启动与能力配置（`services.toml`）

在 `naos/src/usr/rust/initd-config/services.toml` 中新增 `sshd` 服务声明（随系统 boot 配置由 `initd` 托管自启）：

- `phase = "system"`
- `image = { path = "/bin/sys/sshd" }`
- `requires = ["naos://system/net", "naos://system/auth", "naos://system/terminal", "naos://service/fs/vfs"]`
- `restart = { policy = "always" }`
- `namespace.connect`（最小权限原则）：
  - `naos://system/net`（`NetStack`）
  - `naos://system/auth`（`AuthService`）
  - `naos://system/user-dir`（`UserDirectory`）
  - `naos://system/terminal`（`TerminalManager`）
  - `naos://system/fifo`（`FifoManager`）
  - `naos://service/fs/vfs`（`Directory`）

### 4.8 QEMU 宿主机接入（`util/run.py`）

- 为 `util/run.py` 新增可选参数 `--ssh-port <PORT>`：
  - 在 `naos-net0` 的 user netdev 参数后追加 `hostfwd=tcp:127.0.0.1:<PORT>-:22`；
  - 宿主机可直接使用 `ssh -p <PORT> root@127.0.0.1` 连接。

---

## 5. 安全设计要点

1. **连接与认证防护**：未认证连接 30s 超时断开，且限制最大未认证并发连接数（默认 16，类似 OpenSSH `MaxStartups`）以防 DoS 耗尽 `netd` socket 与 `MemoryObject`；单连接最多 3 次认证失败即关闭；单连接 channel 上限设为可配置保护值（如 32），已认证正常连接不设过小硬上限。
2. **敏感数据零残留**：密码校验后立即清零缓冲区；所有日志脱敏，不输出密码与私钥内容。
3. **最小权限隔离**：`sshd` 不请求块设备、PCI、framebuffer 等无关能力；所有用户进程凭据由 `authd` 统一派生。
4. **Host Key 文件权限**：强制 `0600` 创建，读取时拒绝 group/other 可读的私钥文件。

---

## 6. 测试与验证计划

### Stage 1：Linux 宿主机单元测试（`cargo test --locked --workspace`）
- 使用标准 `tokio::net::TcpListener` / `TcpStream` + mock `AuthBackend` / `SessionBackend` 驱动 `russh::client` <-> `sshd::server`：
  1. 密码认证通过 / 失败 / 超出重试次数断连；
  2. 交互式 PTY：`pty-req` -> `shell` -> 双向 I/O -> `window-change` -> 正常退出码；
  3. 非交互式 `exec`：stdout / stderr 分离流与非零退出码；
  4. 客户端异常断连时验证后端 session 清理回调触发且无任务泄漏；
  5. Host Key 首次生成与重新加载指纹一致性。

### Stage 2：NaOS QEMU 端到端验证
1. **`mio::net` / `tokio::net` 专项冒烟**：在 NaOS 侧验证 `tokio::net::TcpListener` / `TcpStream` / `UdpSocket` 的并发读写、半关闭与 `EAGAIN` 唤醒。
2. **`sshd` 真机端到端验收**：带 `--ssh-port <free_port>` 启动后台 QEMU，使用宿主机 OpenSSH 客户端执行：
   - `ssh -p <port> root@127.0.0.1 "echo ok && uname -a"`（验证非交互 exec 与退出码）；
   - `ssh -tt -p <port> root@127.0.0.1`（验证 PTY 交互、`Ctrl+C`、`stty size`）；
   - 错误密码登录被拒绝；
   - 强杀宿主机 `ssh` 客户端后，通过 `util/vcon.py` 检查 NaOS 内无残留 shell 进程；
   - 重启 QEMU 后验证 Host Key 指纹保持一致。

---

## 7. 实施里程碑

1. **M1（基础层）**：完成 `mio::net` + `tokio::net` 的 NaOS 实现与 `getrandom` custom backend 绑定，并在 NaOS 上跑通 `tokio::net` TCP/UDP 冒烟测试。
2. **M2（核心服务）**：引入原版 `russh`（纯 Rust crypto），实现 `sshd` 核心逻辑与 mock 后端，通过 Linux 宿主机 `cargo test --locked --workspace`。
3. **M3（系统集成）**：完成 `naos_auth` / `naos_session` 对接、`services.toml` 自启配置、`util/run.py --ssh-port` 转发支持，以及 NaOS QEMU 全量端到端验证。
