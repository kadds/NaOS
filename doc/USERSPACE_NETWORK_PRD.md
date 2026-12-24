# PRD：NaOS 用户态网络栈（基于 `smoltcp` 与 VirtIO-net）

- 状态：Review Ready（核心决策已锁定，可进入 M1 实施）
- 日期：2026-12-23
- 适用范围：NaOS x86-64 用户态网络服务 `netd`、NaoIDL 网络协议、`mlibc` / `rust-naos` 网络适配及基础网络工具
- 关联文档：
  - [总体架构](ARCHITECTURE.md)
  - [NaOS 用户态 VirtIO 驱动与 P0 交付](USERSPACE_VIRTIO_ADR.md)
  - [原生对象与能力边界](OBJECT_CALL_ADR.md)

---

## 1. 背景与目标

NaOS 已在用户态完成现代 VirtIO 网卡驱动 `virtionetd`（[virtio_net.rs](../naos/src/usr/rust/pcied/src/virtio_net.rs)），并通过 `pcied` 在 ServiceDirectory 上发布 `naos://system/pci/net`（`VirtioDeviceAccess` -> `NetworkDevice`，详见 [network_device.naidl](../idl/system/network_device.naidl)），实现了基于 `MemoryObject` 的二层以太网帧收发；同时 QEMU 标准 Q35 启动路径（[run.py](../util/run.py)）已默认挂载 `virtio-net-pci` 与 user-mode（SLIRP）网络后端。

但目前系统尚无 L2/L3/L4 协议栈、Socket 服务与域名解析能力，用户态程序无法进行 TCP/UDP 通信或访问网络服务。

本 PRD 定义 NaOS 用户态网络栈 **`netd`** 的产品与技术需求，核心目标为：

1. **优先打通 VirtIO-net 后端**：复用现有 `virtionetd` / `NetworkDevice` 接口，在不修改内核驱动边界的前提下构建完整可用的用户态网络栈。
2. **引入成熟开源协议栈 `smoltcp`**：覆盖 L2（Ethernet / ARP）、L3（IPv4 / ICMPv4）、L4（UDP / TCP）及基础网络配置协议（DHCPv4 / DNS 客户端），避免从零手写复杂 TCP 状态机。
3. **提供完整的端到端网络可用性**：不仅支持裸 IP 收发，同时内置 **DHCPv4 自动配置**、**DNS 域名解析**与 **`lo` 本地环回**，使应用能够直接通过域名访问网络。
4. **对齐 NaOS 能力模型与双生态**：向上同时支撑原生 NaoIDL/Rust 服务、`mlibc` POSIX Socket（BusyBox / C++ 程序）以及 `rust-naos` 的 `std::net`（及后续 Tokio 网络）。

---

## 2. 范围与非目标

### 2.1 本期覆盖范围（In Scope）

| 层级 / 模块 | 覆盖内容 | 优先级 |
| :--- | :--- | :--- |
| 网卡后端 | VirtIO-net（`naos://system/pci/net`）适配 + `lo`（`127.0.0.1/8`，预留 `::1/128`）纯内存环回接口 | P0 |
| L2 链路层 | Ethernet II 帧封装/解析、ARP 请求/应答与邻居缓存、Link Up/Down 状态跟踪 | P0 |
| L3 网络层 | IPv4、默认路由与直连路由、ICMPv4（Echo Request/Reply，支撑 `ping`）；**协议层一次到位支持 IPv4/IPv6 双栈地址结构** | P0 |
| 自动配置 | **DHCPv4 客户端**（自动获取 IPv4 地址、子网掩码、默认网关、DNS 服务器列表、租约续期）+ 静态 IPv4 配置回退 | P0 |
| L4 传输层 | **UDP**（无连接与 connected UDP）、**TCP**（客户端 `connect`、服务端 `listen`/`accept`、半关闭、背压、超时与重传）；接入 `EntropySource` 生成安全 ISN/临时端口/TxID | P0 |
| 名称解析 | **DNS 客户端**（UDP 53 端口 A 记录查询、多上游服务器、超时重试、有界 TTL 缓存）+ `/etc/hosts` 与 `/etc/resolv.conf` 支持 | P0 |
| 原生接口与 `epoll` | 一次到位的 `idl/system/` 双栈网络协议（`NetStack`、`TcpListener`、`TcpStream`、`UdpSocket`、`NetAdmin`）+ **原生内核 `epoll` 单句柄就绪通知**（`EPOLLIN`/`EPOLLOUT`/`EPOLLHUP`/`EPOLLET`） | P0 |
| 原生诊断工具 | 原生 Rust **`/bin/ping`**（支持 IP/域名、计数/超时/RTT 统计）与 **`/bin/netctl`**（接口/IP/路由/DNS/活跃 Socket 列表查看与配置） | P0 |
| 语言与库适配 | `mlibc` POSIX Socket（`AF_INET`、`SOCK_STREAM`、`SOCK_DGRAM`、`getaddrinfo`、`epoll`/`poll`/`select`、按 domain 分发 `AF_UNIX`->`udsd` / `AF_INET*`->`netd`） | P1 |
| Rust `std::net` | `rust-naos` 标准库 `TcpStream` / `TcpListener` / `UdpSocket` / `ToSocketAddrs` 及 Tokio/Mio 网络 readiness 对接 | P1 |
| POSIX 网络工具 | 验证 BusyBox `nc` / `wget` 等基于标准 POSIX Socket 的工具；QEMU `hostfwd` 宿主机入站测试 | P1 |
| IPv6 协议栈启用 | 在不变更 NaoIDL 的前提下开启 `smoltcp` `proto-ipv6`（NDP、SLAAC、ICMPv6 `ping -6`、DNS `AAAA`、`AF_INET6` / `IPV6_V6ONLY`） | P2 |

### 2.2 明确非目标（Non-Goals / 后续期次）

以下能力不纳入本 PRD 首版，避免范围膨胀：

- **非 VirtIO 物理网卡驱动**（如 e1000 / RTL8139 / Wi-Fi）：后续新增驱动只需实现同一 `NetworkDevice` 协议即可接入 `netd`。
- **IPv6 实现期次分离**：**NaoIDL 协议从首版起即按双栈（IPv4/IPv6）一次设计到位**，但 M1/M2 先启用 IPv4 实现，完整 IPv6（NDP/SLAAC/ICMPv6/AAAA）在 P2 阶段零 ABI 破坏开启。
- **TLS / HTTPS 加密层**：属于用户态库（如 `rustls` / OpenSSL + `/etc/ssl/certs`）职责，不进入 `netd`。
- **SNTP / NTP 时间同步**：后续可作为基于 `UdpSocket` 的独立用户态工具实现。
- **高级网络功能**：防火墙/包过滤、NAT、网桥/VLAN、多网卡策略路由、原始套接口（`AF_PACKET` / 完整 `SOCK_RAW`）、TCP 高级拥塞算法（BBR/CUBIC）。
- **VirtIO-net 高级硬件卸载**：多队列（MQ）、Checksum Offload、TSO/GSO/GRO（现有 `virtionetd` 已按 P0 约束关闭这些特性）。
- **内核态协议栈**：严格坚持微内核用户态服务架构，不在内核新增 TCP/IP 实现或专用 socket 系统调用。

---

## 3. 总体架构与信任边界

```text
┌─────────────────────────────────────────────────────────────────────────┐
│ 应用层:  BusyBox / C/C++ 工具               原生 Rust 应用 / 测试工具      │
│             (via mlibc POSIX)               (via std::net / naos-idl)   │
└──────────────────────┬────────────────────────────────────┬─────────────┘
                       │                                    │
                       └────────────── NaoIDL ──────────────┘
                    naos://system/net        (NetStack / Tcp* / Udp*)
                    naos://system/net/admin  (NetAdmin，受限管理权限)
                                        │
┌───────────────────────────────────────▼─────────────────────────────────┐
│                    netd (独立 Rust 用户态守护进程)                        │
│  ┌───────────────────────┬──────────────────────┬────────────────────┐  │
│  │ Socket / Session 管理  │  接口与配置管理       │  DNS 解析与缓存     │  │
│  │ (能力表·背压·epoll就绪) │  (lo / eth0 / DHCP)  │  (hosts + TTL缓存) │  │
│  └───────────────────────┴──────────────────────┴────────────────────┘  │
│  ┌───────────────────────────────────────────────────────────────────┐  │
│  │                smoltcp (L2 Eth/ARP · L3 IPv4/ICMP · L4 TCP/UDP)   │  │
│  └───────────────────────────────────┬───────────────────────────────┘  │
│                                      │ 异步 <-> 同步 Device 适配层       │
└──────────────────────────────────────┼──────────────────────────────────┘
                                       │ naos://system/pci/net
                                       │ (VirtioDeviceAccess -> NetworkDevice)
┌──────────────────────────────────────▼──────────────────────────────────┐
│                 virtionetd (已有隔离驱动进程, pcied 管理)                  │
└─────────────────────────────────────────────────────────────────────────┘
```

### 3.1 信任与权限边界

1. **驱动隔离**：`netd` 不直接接触 PCI BAR、IRQ 或 DMA domain，只通过 ServiceDirectory 申请 `naos://system/pci/net`（`VirtioDeviceAccess`），获得受限的 `NetworkDevice` capability。
2. **能力分层**：
   - `naos://system/net`（`NetStack`）：面向普通用户态进程开放，允许创建 TCP/UDP socket、发起 ICMP ping、查询 DNS。
   - `naos://system/net/admin`（`NetAdmin`）：面向管理工具（如 `netctl`）开放，控制静态 IP/路由配置、接口启停、DHCP 触发与全局指标读取。
   - 每个已打开的 Socket（`TcpListener` / `TcpStream` / `UdpSocket`）为独立 capability 对象，关闭句柄即触发资源回收与连接清理（如发送 FIN/RST、释放端口绑定）。
3. **无网卡可启动**：`virtionetd` 属于可选设备。当系统无网卡、网卡初始化失败或 `virtionetd` 异常退出时，`netd` 仍须保持运行并维持 `lo` 接口可用；一旦 `naos://system/pci/net` 重新发布，`netd` 可自动探测并重新绑定 `eth0`。

---

## 4. 核心功能详细需求

### 4.1 L2 网卡后端适配（优先 VirtIO-net）

1. **接口发现与生命周期**：
   - 启动时固定初始化 `lo`（MTU 16384 或 65535，固定地址 `127.0.0.1/8`）。
   - 尝试通过 `naos://system/pci/net` 打开 `NetworkDevice`，调用 `get_info` 获取 MAC 地址、MTU 与 `link_up` 状态，注册为 `eth0`。
   - 若 `NetworkDevice` 调用返回 `EIO` 或端点失效，`netd` 将 `eth0` 标记为 `DOWN`，清理失效句柄，按退避策略尝试重连，不崩溃退出。
2. **异步 `NetworkDevice` 与同步 `smoltcp::phy::Device` 桥接**：
   - `netd` 主事件循环运行在单 Tokio 任务中，独占 `smoltcp::iface::Interface` 和 `SocketSet`，避免锁竞争。
   - 为 `eth0` 维护有界内存队列（例如 RX 队列上限 64 帧、TX 队列上限 64 帧）：
     - **RX 路径**：后台异步任务持续调用 `NetworkDevice.receive`（复用预分配的 `MemoryObject`，避免每包新建/销毁对象），收到的帧推入 RX 通道唤醒主循环；队列满时丢弃新帧并递增 `rx_drops`。
     - **TX 路径**：`smoltcp` `TxToken::consume` 将帧写入有界 TX 队列；后台异步任务从队列取出帧并通过复用的 `MemoryObject` 调用 `NetworkDevice.transmit`。
   - **定时驱动**：主循环每次 `iface.poll(...)` 后查询 `iface.poll_at(...)`，在 Tokio `select!` 中同时等待：RX 帧到达、客户端 Socket RPC、TX 队列可写、`poll_at` 超时、以及关闭信号。
3. **数据面演进预留**：
   - **Phase 1（首版）**：严格复用现有 [network_device.naidl](file:///home/fox/code/naos/idl/system/network_device.naidl)，仅通过在 `netd` 侧**复用固定 `MemoryObject` 缓冲区**减少分配开销，不改动 `virtionetd` ABI。
   - **Phase 2（性能增强，按需）**：若实测单包 RPC 成为吞吐瓶颈，再基于 NaOS 既有 `libipc` 共享内存 Ring 扩展批量收发通道，对上层 `netd` 与应用保持透明。

### 4.2 网络配置与 DHCPv4

1. **默认自动配置（DHCPv4）**：
   - `eth0` 处于 `UP` 且未指定静态配置时，自动启动 `smoltcp` 的 `dhcpv4::Socket`。
   - 收到 `Dhcpv4Event::Configured` 后自动应用：IPv4 地址与前缀长度、默认网关路由、上游 DNS 服务器列表（最多保留 3 个）。
   - 收到 `Dhcpv4Event::Deconfigured` 时撤销租约地址与默认路由，并重置关联的外部连接状态。
   - **QEMU SLIRP 兼容**：在默认 QEMU `-netdev user` 环境下，必须能稳定通过 DHCPv4 获取 `10.0.2.15/24`、网关 `10.0.2.2`、DNS `10.0.2.3`。
2. **静态配置与管理**：
   - 支持通过 `NetAdmin` 配置静态 IPv4/掩码/网关/DNS（配置静态地址时自动暂停该接口的 DHCPv4 客户端），以及切换回 DHCP 模式。

### 4.3 L3/L4 协议行为

1. **ICMPv4**：
   - `smoltcp` 自动响应发往本机 IP 的 ICMP Echo Request。
   - `netd` 提供受限的 `ping`（Echo Request/Reply）接口，供 `/bin/ping` 使用，返回 RTT、TTL 与序列号（无需向普通进程暴露完整 raw IP 权限）。
2. **UDP (`UdpSocket`)**：
   - 支持 `bind`（含端口 `0` 自动分配临时端口 `49152..65535`、`0.0.0.0` 通配绑定）、`connect`（绑定默认对端地址）、`send_to` / `recv_from`、`send` / `recv`、`local_addr` / `peer_addr`。
   - 单包大小受接口 MTU/最大 datagram 上限约束（默认最大 65507 字节，超限返回 `EMSGSIZE`）。
   - 支持阻塞与 `O_NONBLOCK`（无数据返回 `EAGAIN`）。
3. **TCP (`TcpListener` / `TcpStream`)**：
   - `TcpListener`：支持 `bind`、`listen(backlog)`、`accept(flags)`、`local_addr`。
     - 说明：`smoltcp` 单个 `tcp::Socket` 一次只监听一个连接；`netd` 需在 `TcpListener` 内部维护监听池（预创建并补充处于 `Listen` 状态的 `smoltcp` socket，数量受 `backlog` 与全局上限约束），以提供标准 POSIX `listen`/`accept` 语义。
   - `TcpStream`：支持 `connect`（阻塞/非阻塞，非阻塞返回 `EINPROGRESS` 并在可写时通过 `epoll` + `get_error` 报告结果）、`read`/`write`（基于 `MemoryObject` 数据面）、`shutdown(RD/WR/RDWR)`、`local_addr`、`peer_addr`、`set_nodelay`、`set_keepalive`、`get_error`。
   - 连接生命周期：客户端关闭 `TcpStream` 句柄时，`netd` 优雅关闭 TCP（`close()`），并保持 socket 在 `smoltcp` 中完成 FIN/TIME_WAIT 回收或按上限清理，防止端口与内存泄漏。

### 4.4 DNS、`/etc/hosts` 与 `/etc/resolv.conf`

现代网络应用（`ping <domain>`、`wget`、`curl`、`getaddrinfo`、Rust `ToSocketAddrs`）均依赖名称解析，因此 DNS 及标准配置文件纳入 **P0 必备能力**：

1. **解析链路与优先级**：
   1. **IP 字面量短路**：输入已是合法 IPv4 地址（如 `127.0.0.1`）时直接返回，不触发文件或网络查询。
   2. **`/etc/hosts` 本地解析**：
      - 在 `run/fakeroot/etc/hosts` 预置基础条目（至少包含 `127.0.0.1 localhost`）。
      - 支持标准格式（`#` 注释、空白分隔 `<ipv4> <canonical_name> [aliases...]`，大小写不敏感匹配）；文件缺失时保底内置 `localhost -> 127.0.0.1`。
      - 支持按文件 mtime/重新读取或 `netctl` 触发重载，修改后无需重启 `netd`。
   3. **内存 TTL 缓存**：命中未过期的缓存条目直接返回；缓存容量有界（如最多 256 条），采用 LRU/FIFO 淘汰，TTL 钳制在 `[5s, 3600s]`。
   4. **上游 DNS 查询**：通过 `smoltcp::socket::dns::Socket` 向配置的上游 DNS 服务器发起 UDP 53 端口 `A` 记录查询。
2. **`/etc/resolv.conf` 与上游 DNS 管理策略**：
   - **`netd` 内存中的 DNS 列表为单一事实来源**，避免将易变的 DHCP 租约直接写入持久化 FAT32 根盘：
     - **DHCP 动态生成**：`eth0` 通过 DHCPv4 获取上游 DNS（QEMU SLIRP 下为 `10.0.2.3`）后，更新内存列表，并同步写入内存文件系统（`tmpfs`）上的 `/tmp/resolv.conf`（标准 `nameserver <ip>` 格式）；若 `/etc/resolv.conf` 为指向 `/tmp/resolv.conf` 的符号链接，第三方自带解析器的程序可直接读取。
     - **静态覆盖**：若用户将 `/etc/resolv.conf` 替换为普通静态文件（包含 `nameserver <ip>`），或通过 `NetAdmin.set_dns_servers` 手动指定，则优先使用静态 DNS，不被 DHCP 续约覆盖。
3. **容错与并发**：
   - 支持多请求并发解析（有界并发查询槽位，如最多 16 个在途查询），相同域名的并发请求可合并或独立超时。
   - 单次查询支持超时与重试（例如单次 2s，最多尝试 3 次 / 轮询备用 DNS），失败返回明确错误码（`ENOENT` / `ETIMEDOUT` / `EAGAIN` 等，便于 `mlibc` 映射为 `EAI_NONAME` / `EAI_AGAIN`）。
4. **开放性**：
   - 除 `netd` 提供的 `resolve_host` 服务外，普通应用仍可直接通过 `UdpSocket` 向 53 端口发包，不限制应用自带自定义解析器（如 `nslookup` / Rust `hickory-dns`）。

---

## 5. 原生 NaoIDL 协议与 `epoll` 就绪通知设计

> **设计原则：协议一次到位，实现分阶段落地。** NaoIDL 结构体与方法在 M1 即按双栈（IPv4/IPv6）与完整 `epoll` 能力冻结，后续开启 IPv6 或扩展特性时无需破坏既有 ABI。
>
> Scope 编号延续当前已分配最大值（`FifoManager = 64`），网络协议分配为 **`65..69`**。

### 5.1 共享类型片段：`idl/system/fragments/net_types.naidl`

```naidl
// family: 4 = IPv4 (uses bytes[0..4]), 6 = IPv6 (uses bytes[0..16]), 0 = Unspecified
struct NetIpAddr {
    u32 family @id(1);
    array<u8, 16> bytes @id(2);
};

struct NetSocketAddr {
    NetIpAddr ip @id(1);
    u16 port @id(2);
    u16 scope_id @id(3); // IPv6 link-local scope, 0 for IPv4
};

// flags: bit 0 = UP, bit 1 = RUNNING (link_up), bit 2 = LOOPBACK, bit 3 = DHCP_ENABLED
struct NetInterfaceInfo {
    bytes<16> name @id(1) @inline;
    u32 index @id(2);
    u32 mtu @id(3);
    u32 flags @id(4);
    array<u8, 6> mac @id(5);
    NetIpAddr ipv4_addr @id(6);
    u32 ipv4_prefix_len @id(7);
    NetIpAddr ipv4_gateway @id(8);
    NetIpAddr ipv6_addr @id(9);
    u32 ipv6_prefix_len @id(10);
};

// proto: 1 = TCP, 2 = UDP
// state: 0 = CLOSED, 1 = LISTEN, 2 = SYN_SENT, 3 = ESTABLISHED, 4 = CLOSE_WAIT, 5 = FIN_WAIT, 6 = TIME_WAIT
struct NetSocketInfo {
    u64 socket_id @id(1);
    u32 proto @id(2);
    u32 state @id(3);
    NetSocketAddr local_addr @id(4);
    NetSocketAddr remote_addr @id(5);
    u32 rx_queued_bytes @id(6);
    u32 tx_queued_bytes @id(7);
};

struct NetMetrics {
    u64 rx_packets @id(1);
    u64 rx_bytes @id(2);
    u64 rx_drops @id(3);
    u64 tx_packets @id(4);
    u64 tx_bytes @id(5);
    u64 tx_drops @id(6);
    u64 active_tcp_sockets @id(7);
    u64 active_udp_sockets @id(8);
    u64 dns_cache_hits @id(9);
    u64 dns_cache_misses @id(10);
    u64 dns_timeouts @id(11);
};
```

### 5.2 协议定义草案

#### 1) `NetStack`（`idl/system/net_stack.naidl`，URI：`naos://system/net`，`@scope(65)`）

```naidl
library naos.system;
include "fragments/net_types.naidl";

// Common socket I/O flags:
//   bit 0 (0x1) = NONBLOCK
//   bit 1 (0x2) = PEEK (read/recv_from)
// Common ready_flags returned by I/O methods:
//   bit 0 (0x1) = READABLE, bit 1 (0x2) = WRITABLE, bit 2 (0x4) = HANGUP, bit 3 (0x8) = ERROR

protocol NetStack @revision(1) @features(0) @scope(65) @uapi_name("NET_STACK") @scope_name("NET_STACK") {
    method open_tcp_stream @id(1) @errors(EAFNOSUPPORT, EMFILE, ENOMEM, EINVAL) {
        u32 family @id(1); // 4 or 6
    } -> {
        handle<tcp_stream, transfer, move> stream @id(1);
        handle<resource, transfer, move> rx_event @id(2); // epoll READABLE/HANGUP source
        handle<resource, transfer, move> tx_event @id(3); // epoll WRITABLE/connect-done source
    };

    method open_tcp_listener @id(2) @errors(EAFNOSUPPORT, EMFILE, ENOMEM, EINVAL) {
        u32 family @id(1);
    } -> {
        handle<tcp_listener, transfer, move> listener @id(1);
        handle<resource, transfer, move> rx_event @id(2); // epoll READABLE when accept queue non-empty
    };

    method open_udp_socket @id(3) @errors(EAFNOSUPPORT, EMFILE, ENOMEM, EINVAL) {
        u32 family @id(1);
    } -> {
        handle<udp_socket, transfer, move> socket @id(1);
        handle<resource, transfer, move> rx_event @id(2);
        handle<resource, transfer, move> tx_event @id(3);
    };

    method ping @id(4) @max_bytes(512) @errors(EINVAL, EAFNOSUPPORT, ENETUNREACH, ETIMEDOUT, EIO) {
        NetIpAddr target @id(1);
        u16 seq @id(2);
        u32 timeout_ms @id(3);
        u32 payload_len @id(4); // 0..128
    } -> {
        NetIpAddr responder @id(1);
        u32 rtt_us @id(2);
        u32 ttl @id(3);
        u32 reply_bytes @id(4);
    };

    // family_hint: 0 = any (prefer IPv4 in M1/M2), 4 = IPv4 only, 6 = IPv6 only
    method resolve_host @id(5) @max_bytes(512) @errors(EINVAL, ENOENT, ETIMEDOUT, EAGAIN, ENETUNREACH) {
        bytes<255> hostname @id(1) @inline;
        u32 family_hint @id(2);
        u32 timeout_ms @id(3);
    } -> {
        u32 count @id(1); // 1..8
        array<NetIpAddr, 8> addrs @id(2);
        u32 ttl_secs @id(3);
    };
};
```

#### 2) `TcpListener`（`idl/system/tcp_listener.naidl`，`@scope(66)`）

```naidl
library naos.system;
include "fragments/net_types.naidl";

// option_id: 1 = SO_REUSEADDR (bool), 2 = IPV6_V6ONLY (bool)
protocol TcpListener @revision(1) @features(0) @scope(66) @uapi_name("TCP_LISTENER") @scope_name("TCP_LISTENER") {
    method bind @id(1) @errors(EADDRINUSE, EADDRNOTAVAIL, EAFNOSUPPORT, EINVAL) {
        NetSocketAddr addr @id(1);
    } -> {
        NetSocketAddr bound_addr @id(1);
    };

    method listen @id(2) @errors(EINVAL, EMFILE, ENOMEM) {
        u32 backlog @id(1);
    } ->;

    method accept @id(3) @errors(EAGAIN, EINVAL, ECONNABORTED, EMFILE, ENOMEM) {
        u32 flags @id(1); // bit 0 = NONBLOCK
    } -> {
        handle<tcp_stream, transfer, move> stream @id(1);
        handle<resource, transfer, move> rx_event @id(2);
        handle<resource, transfer, move> tx_event @id(3);
        NetSocketAddr peer_addr @id(4);
        u32 listener_ready_flags @id(5);
    };

    method local_addr @id(4) @errors(EINVAL) {
    } -> {
        NetSocketAddr addr @id(1);
    };

    method set_option @id(5) @errors(EINVAL, ENOPROTOOPT) {
        u32 option_id @id(1);
        u64 value @id(2);
    } ->;
};
```

#### 3) `TcpStream`（`idl/system/tcp_stream.naidl`，`@scope(67)`）

```naidl
library naos.system;
include "fragments/net_types.naidl";

// shutdown how: 0 = RD, 1 = WR, 2 = RDWR
// option_id: 1 = TCP_NODELAY (bool), 2 = SO_KEEPALIVE_MS (u64, 0=off),
//            3 = SO_RCVTIMEO_MS (u64), 4 = SO_SNDTIMEO_MS (u64)
protocol TcpStream @revision(1) @features(0) @scope(67) @uapi_name("TCP_STREAM") @scope_name("TCP_STREAM") {
    method connect @id(1) @errors(EINPROGRESS, ECONNREFUSED, ETIMEDOUT, ENETUNREACH, EISCONN, EINVAL, EAFNOSUPPORT) {
        NetSocketAddr remote_addr @id(1);
        u32 flags @id(2); // bit 0 = NONBLOCK
    } -> {
        NetSocketAddr local_addr @id(1);
        u32 ready_flags @id(2);
    };

    method read @id(2) @max_bytes(65536) @errors(EAGAIN, ECONNRESET, ENOTCONN, ETIMEDOUT, EACCES, EINVAL) {
        u64 size @id(1);
        u32 flags @id(2); // NONBLOCK | PEEK
        handle<memory_object, memory_object_write + memory_object_map + transfer, duplicate> buffer @id(3);
    } -> {
        u64 count @id(1); // 0 = peer EOF
        u32 ready_flags @id(2);
    };

    method write @id(3) @max_bytes(65536) @errors(EAGAIN, EPIPE, ECONNRESET, ENOTCONN, ETIMEDOUT, EACCES, EINVAL) {
        u64 size @id(1);
        u32 flags @id(2); // NONBLOCK
        handle<memory_object, memory_object_read + memory_object_map + transfer, duplicate> buffer @id(3);
    } -> {
        u64 count @id(1);
        u32 ready_flags @id(2);
    };

    method shutdown @id(4) @errors(ENOTCONN, EINVAL) {
        u32 how @id(1);
    } ->;

    method local_addr @id(5) @errors(ENOTCONN, EINVAL) {
    } -> {
        NetSocketAddr addr @id(1);
    };

    method peer_addr @id(6) @errors(ENOTCONN, EINVAL) {
    } -> {
        NetSocketAddr addr @id(1);
    };

    // Clears and returns pending async socket error (e.g. after nonblocking connect), 0 = OK.
    method get_error @id(7) {
    } -> {
        i64 error_code @id(1);
    };

    method set_option @id(8) @errors(EINVAL, ENOPROTOOPT) {
        u32 option_id @id(1);
        u64 value @id(2);
    } ->;
};
```

#### 4) `UdpSocket`（`idl/system/udp_socket.naidl`，`@scope(68)`）

```naidl
library naos.system;
include "fragments/net_types.naidl";

// option_id: 1 = SO_REUSEADDR, 2 = SO_RCVTIMEO_MS, 3 = SO_SNDTIMEO_MS, 4 = IPV6_V6ONLY
protocol UdpSocket @revision(1) @features(0) @scope(68) @uapi_name("UDP_SOCKET") @scope_name("UDP_SOCKET") {
    method bind @id(1) @errors(EADDRINUSE, EADDRNOTAVAIL, EAFNOSUPPORT, EINVAL) {
        NetSocketAddr addr @id(1);
    } -> {
        NetSocketAddr bound_addr @id(1);
    };

    method connect @id(2) @errors(EAFNOSUPPORT, ENETUNREACH, EINVAL) {
        NetSocketAddr remote_addr @id(1);
    } -> {
        NetSocketAddr local_addr @id(1);
    };

    method send_to @id(3) @max_bytes(65536) @errors(EAGAIN, EMSGSIZE, ENETUNREACH, EAFNOSUPPORT, EACCES, EINVAL) {
        NetSocketAddr remote_addr @id(1); // family=0 means use connected peer
        u64 size @id(2);
        u32 flags @id(3);
        handle<memory_object, memory_object_read + memory_object_map + transfer, duplicate> buffer @id(4);
    } -> {
        u64 count @id(1);
        u32 ready_flags @id(2);
    };

    method recv_from @id(4) @max_bytes(65536) @errors(EAGAIN, ETIMEDOUT, EACCES, EINVAL) {
        u64 size @id(1);
        u32 flags @id(2); // NONBLOCK | PEEK
        handle<memory_object, memory_object_write + memory_object_map + transfer, duplicate> buffer @id(3);
    } -> {
        u64 count @id(1);
        NetSocketAddr peer_addr @id(2);
        u32 ready_flags @id(3);
    };

    method local_addr @id(5) @errors(EINVAL) {
    } -> {
        NetSocketAddr addr @id(1);
    };

    method peer_addr @id(6) @errors(ENOTCONN, EINVAL) {
    } -> {
        NetSocketAddr addr @id(1);
    };

    method set_option @id(7) @errors(EINVAL, ENOPROTOOPT) {
        u32 option_id @id(1);
        u64 value @id(2);
    } ->;
};
```

#### 5) `NetAdmin`（`idl/system/net_admin.naidl`，URI：`naos://system/net/admin`，`@scope(69)`）

```naidl
library naos.system;
include "fragments/net_types.naidl";

protocol NetAdmin @revision(1) @features(0) @scope(69) @uapi_name("NET_ADMIN") @scope_name("NET_ADMIN") {
    method list_interfaces @id(1) {
    } -> {
        u32 count @id(1);
        array<NetInterfaceInfo, 8> interfaces @id(2);
    };

    method set_ip_static @id(2) @errors(ENOENT, EINVAL, EAFNOSUPPORT) {
        bytes<16> iface_name @id(1) @inline;
        NetIpAddr addr @id(2);
        u32 prefix_len @id(3);
        NetIpAddr gateway @id(4); // family=0 means no default gateway change
    } ->;

    method set_dhcp @id(3) @errors(ENOENT, EINVAL) {
        bytes<16> iface_name @id(1) @inline;
        u32 enabled @id(2);
    } ->;

    method get_dns_servers @id(4) {
    } -> {
        u32 count @id(1);
        array<NetIpAddr, 4> servers @id(2);
        u32 is_static_override @id(3);
    };

    method set_dns_servers @id(5) @errors(EINVAL, EAFNOSUPPORT) {
        u32 count @id(1); // 0 = clear static override, revert to DHCP
        array<NetIpAddr, 4> servers @id(2);
    } ->;

    method list_sockets @id(6) @max_bytes(4096) {
        u32 cursor @id(1);
    } -> {
        u32 count @id(1);
        u32 next_cursor @id(2); // 0 = end
        array<NetSocketInfo, 32> sockets @id(3);
    };

    method get_metrics @id(7) {
    } -> {
        NetMetrics value @id(1);
    };
};
```

### 5.3 数据面与内核原生 `epoll` 就绪通知机制

1. **数据面规范**：所有可变长收发数据均通过调用方传入的 `MemoryObject`（`memory_object_read/write + memory_object_map + transfer`）映射读写，不通过 IPC 控制帧拷贝大块负载，与 [stream.naidl](../idl/system/stream.naidl) 和 [network_device.naidl](../idl/system/network_device.naidl) 保持一致。
2. **双事件句柄 `rx_event` / `tx_event` 精确驱动内核 `epoll`（零内核改动）**：
   - NaOS 内核已提供 `NA_SYSCALL_EPOLL_CREATE/CTL/WAIT`（[abi.h](../naos/include/naos/abi.h)），支持 `READABLE` / `WRITABLE` / `ERROR` / `HANGUP` / `EDGE_TRIGGERED`（`EPOLLET`），严格不新增内核 `wait_many` 或专用 socket 系统调用。
   - **为什么不用单个 `raw_channel` 同时表示 `EPOLLIN` 和 `EPOLLOUT`？**
     在 NaOS 中，`raw_channel` 客户端侧的 `WRITABLE` 由“客户端 -> 服务端队列未满”决定；当数据走 `MemoryObject` RPC 时，该方向永远为空，单句柄的 `WRITABLE` 会**永远为真**，导致非阻塞 `connect` 等待 `EPOLLOUT` 和发送窗口满背压全部失效。
   - **精确方案**：每个双向 Socket（`TcpStream` / `UdpSocket`）返回两个内核 `eventfd`（`NA_BINDING_EVENTFD`，或单向 `raw_channel`）—— `rx_event` 与 `tx_event`（`TcpListener` 只需 `rx_event`）：
     - **`rx_event`**：当 socket 可读（接收缓冲非空 / 待 `accept` 队列非空 / 收到对端 FIN / 连接出错或 RST）时由 `netd` 置位 `READABLE`；当 `read`/`recv_from`/`accept` 排空缓冲时（`ready_flags` 的 `READABLE` 位清零），排空 `rx_event`。
     - **`tx_event`**：当 socket 发送缓冲有空间或非阻塞 `connect` 完成（成功或失败）时由 `netd` 置位 `READABLE`；当发送缓冲满或 `connect` 仍在握手中时保持非可读。
     - **`mlibc` 与 Tokio/Mio 映射**：当上层对 `sock_fd` 注册 `EPOLLIN` 时向内核 `epoll` 注册 `rx_event(READABLE)`；注册 `EPOLLOUT` 时向内核 `epoll` 注册 `tx_event(READABLE)` 并在 `epoll_wait` 返回时翻译为 `EPOLLOUT`；`ready_flags` 随每次 I/O RPC 返回，彻底消除“读完瞬间新包到达”的竞态。

---

## 6. 生态适配与系统集成

### 6.1 `initd` 服务配置

在 [services.toml](../naos/src/usr/rust/initd-config/services.toml) 中新增 `netd`（`phase = "system"`）：
- `provides`: `naos://system/net`（`NetStack`）、`naos://system/net/admin`（`NetAdmin`）
- `connect`:
  - `naos://system/pci/net`（`VirtioDeviceAccess`，可选存在，缺失不阻塞 `netd` 启动）
  - `naos://service/fs/vfs`（`Directory`，用于读取 `/etc/hosts`、`/etc/resolv.conf` 及写入 `tmpfs` 下的 `/run/resolv.conf`）
  - `naos://system/dev/urandom`（`EntropySource`，用于生成安全的 TCP ISN、临时端口、DNS TxID 和 DHCP XID）
- `restart`: `policy = "always"`
- `gettyd`（交互 shell 命名空间）默认授予 `naos://system/net`（以及按需授予 `naos://system/net/admin`）。

### 6.2 原生诊断命令（`/bin/ping` 与 `/bin/netctl`）

1. **`/bin/ping`（原生 Rust 实现，P0）**：
   - 不依赖 `SOCK_RAW` 或 `mlibc` POSIX socket，直接通过 `naos://system/net` 调用 `resolve_host` 与 `ping`，从而在 **M1 即可用**且无需向普通进程授予原始套接字权限。
   - 支持常用参数：`-c <count>`（发送次数，默认 4 或持续至 Ctrl-C）、`-i <interval_ms>`（发送间隔，默认 1000ms）、`-W <timeout_ms>`（单包超时，默认 2000ms）、目标参数支持 IPv4 与域名（如 `ping 10.0.2.2`、`ping localhost`）。
   - 输出标准单包结果（字节数、对端 IP、icmp_seq、TTL、RTT ms）与汇总统计（已发/已收/丢包率、min/avg/max RTT），全失败时返回非零退出码以便自动化脚本断言。
2. **`/bin/netctl`（原生 Rust 实现，P0）**：
   - 通过 `naos://system/net/admin`（`NetAdmin`）与 `naos://system/net` 提供网络管理与排障能力：
     - `netctl status` / `netctl addr`：查看各接口状态（`UP`/`DOWN`）、MAC、MTU、IP/掩码、网关、当前 DNS 列表及 RX/TX 统计；
     - `netctl sockets`：列出当前活跃 TCP/UDP 连接状态（`LISTEN`/`ESTABLISHED`/`TIME_WAIT` 及本地/对端地址，类似精简版 `ss`）；
     - `netctl resolve <host>`：直接测试 DNS 与 `/etc/hosts` 解析结果；
     - `netctl set-ip <iface> <ip/prefix> [gw]`、`netctl dhcp <iface>`、`netctl set-dns <ip...>`：动态切换静态/DHCP 配置或覆写 DNS。

### 6.3 `mlibc` POSIX 适配（P1）

在 `naos/libc/mlibc/sysdeps/naos/generic/generic.cpp` 中按地址族分发并扩展 `AF_INET`（及后续 `AF_INET6`）支持：
- `socket(domain, type, protocol)`：`AF_UNIX` 继续分发给现有 `udsd`，`AF_INET`/`AF_INET6` 解析 `naos://system/net` 打开对应 capability 与就绪句柄并挂入 mlibc fd 表。
- `bind` / `listen` / `accept` / `accept4` / `connect` / `send` / `recv` / `sendto` / `recvfrom` / `shutdown` / `getsockname` / `getpeername` / `setsockopt` / `getsockopt`（支持 `SO_ERROR`、`SO_REUSEADDR`、`TCP_NODELAY`、`SO_RCVTIMEO`/`SO_SNDTIMEO`、`MSG_PEEK`/`MSG_DONTWAIT`、写已关闭连接返回 `EPIPE`）。
- `dup`/`dup2`/`fork`：依赖底层 capability 引用计数，仅在最后一个句柄关闭时触发 TCP `close()`。
- `getaddrinfo` / `freeaddrinfo` / `gethostbyname` -> 对接 `NetStack.resolve_host`。
- `epoll_ctl` / `epoll_wait` / `poll` / `select` -> 直接复用 Socket 返回的内核 `raw_channel` 就绪句柄。

### 6.4 `rust-naos` 标准库适配（P1）

在 `naos/third_party/rust-naos` 的 NaOS `std::sys::net` 中对接 `NetStack` / `TcpStream` / `TcpListener` / `UdpSocket` / `resolve_host`，使普通 Rust 程序（及后续第三方 crate）可直接使用标准 `std::net::*`。

---

## 7. 非功能需求

1. **资源有界与防 DoS**：
   - 全局上限（默认值，可配置）：最大活跃 Socket 数 256、单 TCP Socket 接收/发送缓冲各 64 KiB、单 UDP Socket 缓冲 32 KiB / 32 包、`TcpListener` 单监听最大 backlog 32、DNS 缓存 256 条、在途 DNS 查询 16 个。
   - 超限时返回 `EMFILE` / `ENOMEM` / `EAGAIN`，不得 panic 或导致 `netd` OOM。
2. **故障隔离**：
   - 单个客户端断开、发送非法参数或取消等待，仅影响该客户端对应的 socket/请求，不影响其他连接或接口。
   - `virtionetd` 崩溃重启时，`netd` 记录日志并将 `eth0` 置为 `DOWN`，`lo` 流量不受影响，驱动恢复后自动重建 `eth0`。
3. **可观测性**：
   - 关键生命周期事件（`eth0` 上线/掉线、DHCP 租约变更、DNS 配置更新、协议异常）输出到 `_s_log`。
   - `NetAdmin.get_metrics()` 暴露接口级与协议栈级计数（RX/TX 包与字节数、丢包数、活跃 TCP/UDP 数、DNS 命中/未命中/超时数）。
4. **安全与协议健壮性**：
   - 所有外部输入的以太网/IP/TCP/UDP/DNS 报文均由 `smoltcp` 内存安全解析；所有 NaoIDL 传入的 `MemoryObject` 与长度参数严格校验边界与权限。

---

## 8. 关键工程风险与防偏移约束（Implementation Guardrails）

以下列出 `smoltcp` + Tokio + NaOS 能力模型落地时最容易“执行偏移”的 8 个工程坑，作为实现期的强制约束：

1. **【`epoll` 假可写与空转坑】严禁用单 `raw_channel` 的内核 `WRITABLE` 冒充 TCP 发送窗口**
   - *风险*：数据走 `MemoryObject` RPC 时，`raw_channel` 发送方向始终为空，内核会永远报告 `WRITABLE`，导致非阻塞 `connect` 提前返回或 TCP 窗口满时死循环 `EAGAIN`。
   - *约束*：严格按 5.3 节使用 `rx_event` / `tx_event` 双事件句柄精确同步 `can_recv()` / `can_send()`，并通过 RPC 返回值 `ready_flags` 消除排空竞态。
2. **【`smoltcp` 单连接监听坑】`TcpListener` 必须维护 `Listen` 槽位池**
   - *风险*：`smoltcp::socket::tcp::Socket` 一次握手完成后即转为 `Established`，不再监听新连接；单槽位会导致第二个并发客户端直接收到 `RST`。
   - *约束*：`TcpListener` 在 `listen(backlog)` 时预分配 `min(backlog, 32)` 个 `Listen` 状态 socket；握手完成后移入 `accept_queue` 并立即补充新 `Listen` 槽位。
3. **【主循环死锁坑】协议栈主循环禁止 `.await` 任何客户端阻塞等待**
   - *风险*：若阻塞型 RPC（`read`/`write`/`accept`/`connect`/`ping`/`resolve_host`）在持有 `Interface`/`SocketSet` 的任务里直接等待，会导致 `iface.poll()` 停摆、ARP/ACK 无法回复甚至自死锁。
   - *约束*：采用 Actor 模式——主循环仅非阻塞处理 `mpsc` 命令、RX/TX 队列和 `poll_at` 定时器；阻塞请求只登记 `oneshot::Sender` waiter，由各 RPC handler 任务独立 `.await`。
4. **【定时器遗漏坑】`smoltcp` 必须用单调时钟且每次状态变化后重算 `poll_at()`**
   - *风险*：使用墙上时钟或漏算 `poll_at()` 会导致 TCP 重传卡死、延迟 ACK 失灵或 DHCP 不续约。
   - *约束*：统一基于 `tokio::time::Instant` 计算毫秒时间戳；每次收到 RX 帧、发送 TX 帧或处理完任何 Socket 命令后，都执行 `poll()` 并用最新 `poll_at()` 重置定时任务。
5. **【多接口路由与通配绑定坑】`lo` 与 `eth0` 的本机地址分发**
   - *风险*：仅把 `127.0.0.1` 放 `lo`，会导致访问本机 `eth0` IP（`10.0.2.15`）或 `bind(0.0.0.0)` 监听时漏收某一块接口的流量。
   - *约束*：`127.0.0.0/8` 及发往本机 `eth0` 已分配 IP 的流量均走本机环回路径；`bind(0.0.0.0)` 的 `TcpListener` 必须在 `lo` 与 `eth0` 两个接口上都能接收连接。
6. **【孤儿 Socket 泄漏坑】客户端关闭句柄后必须带兜底超时回收**
   - *风险*：客户端断连后若直接 `abort()`，对端收不到优雅 FIN（HTTP 短连接报截断）；若只 `close()` 不设超时，对端失联会让 socket 永久占用 `SocketSet` 槽位直至 `EMFILE`。
   - *约束*：客户端关闭句柄时将 socket 转入 `closing_sockets` 执行 `close()`，超过 10s 未进入 `Closed` 则强制 `abort()` 并释放槽位与端口。
7. **【`virtionetd` 收发互斥与页表抖动坑】RX/TX 独立异步任务 + 复用 `MemoryObject`**
   - *风险*：每包创建/销毁 `MemoryObject` 会造成严重页表抖动；RX 与 TX 串行化会导致发包慢时饿死收包、触发驱动侧 `MAX_RX_QUEUED(32)` 丢包。
   - *约束*：为 `eth0` 拆分独立的 RX 任务与 TX 任务，各自常驻复用固定 `MemoryObject`（4 KiB），全程零重复分配/映射。
8. **【RPC 取消吞字节坑】仅在确认 waiter 存活后再从 `smoltcp` 消费数据**
   - *风险*：阻塞 `read()` 被客户端取消（如 Ctrl-C）时，如果先 `recv_slice()` 再发现发送失败，已读 TCP 字节会被静默丢弃。
   - *约束*：唤醒 waiter 前先检查 `oneshot` 未关闭，再从 `smoltcp` 读取并写入客户端已校验的 `MemoryObject`；若已取消则数据保留在协议栈缓冲中。

---

## 9. 测试与验收计划

严格遵循 NaOS 两阶段验证流程：

### 9.1 Stage 1：Linux 宿主单元测试与集成测试（`cargo test --locked --workspace`）

在宿主 Linux 上实现内存模拟 `NetworkDevice`（虚拟二层交换机，支持丢包/乱序/延迟注入与模拟 DHCP/DNS 应答器），覆盖：
1. `lo` 环回：TCP echo、大块数据（>1 MiB）流控与背压、半关闭（`shutdown(WR)`）、UDP 双向收发。
2. 双虚拟节点通过模拟 L2 交换机互通：ARP 解析、ICMP ping、TCP 三次握手/并发多连接/连接拒绝（`ECONNREFUSED`）/重置（`ECONNRESET`）。
3. DHCPv4 获取/续约/失租流程，以及静态 IP 与 DHCP 切换。
4. DNS 解析：hosts 命中、TTL 缓存命中与过期、上游超时重试、多上游切换、不存在域名错误码。
5. 负向与鲁棒性：非法端口/长度/缓冲权限、客户端中途断开清理、`NetworkDevice` 模拟断连与重连恢复。

### 9.2 Stage 2：NaOS QEMU 端到端验收

使用 `util/run.py --build-dir build-debug q --iso -n`（默认已附带 `virtio-net-pci` + `-netdev user`）后台启动，并通过 `util/vcon.py` 执行自动化验收（所有 smoke 诊断同时输出 `_s_log` 与 stdout）：

1. **无网卡启动回归**：移除网卡设备参数启动，确认系统正常进 shell，`netd` 正常提供 `lo`（`127.0.0.1` TCP/UDP 互通）。
2. **VirtIO-net + DHCP 验收**：默认 Q35 启动后，`netctl` 显示 `eth0` 为 `UP`，通过 DHCP 获取 `10.0.2.15`，网关 `10.0.2.2`，DNS `10.0.2.3`。
3. **L3 连通性验收**：`ping 10.0.2.2`（QEMU 虚拟网关）成功并打印 RTT。
4. **DNS + TCP 端到端验收（出站 + 入站）**：
   - **出站**：在宿主机起一个本地测试 HTTP 服务（经 QEMU SLIRP `10.0.2.2:<port>` 访问），在 NaOS 内通过 Rust smoke 及 BusyBox `wget` 完成 HTTP GET 并校验响应体内容（不依赖公网环境）。
   - **入站**：通过 QEMU `-netdev user,hostfwd=tcp:127.0.0.1:<host_port>-:<guest_port>` 转发端口，在 NaOS 内起 TCP echo/HTTP 服务端，由宿主机主动发起连接验收 `TcpListener` + `epoll` 多路复用。
   - **DNS**：验证 `localhost`（`/etc/hosts`）本地命中 + 向 `10.0.2.3` 发起真实 DNS 查询（或指向宿主机可控本地 mock DNS）。
5. **故障隔离验收**：终止 `virtionetd` 确认 `netd` 不崩溃且 `lo` 持续可用。

---

## 10. 分期交付路线

| 期次 | 交付内容 | 验收标志 |
| :--- | :--- | :--- |
| **M1：协议冻结 + L2/L3 + Ping** | 一次冻结双栈 NaoIDL（`net_types`/`NetStack`/`Tcp*`/`Udp*`/`NetAdmin`，`@scope(65..69)`）；通过 crates.io + `Cargo.lock` 引入 `smoltcp`；实现 `netd`、`lo` + `virtionetd` 适配、DHCPv4、ICMP ping、`EntropySource` 接入、`/etc/hosts` 预置、原生 `/bin/ping` 与 `/bin/netctl` | Linux 模拟测试通过；QEMU 内 `eth0` 自动拿到 `10.0.2.15`，`ping 10.0.2.2` 与 `ping localhost` 成功 |
| **M2：TCP/UDP + DNS + `epoll`** | 实现完整 TCP（含监听池与孤儿回收）/UDP/DNS、`/run/resolv.conf` 与 `/etc/resolv.conf` 同步/覆盖、`rx_event`/`tx_event` 内核 `epoll` 就绪通知、`netctl sockets/resolve`；原生 Rust smoke（含出站 + `hostfwd` 入站） | Linux + QEMU 下 TCP/UDP 并发收发、`epoll` 多连接、半关闭、DNS 解析（含 `ping <domain>`）、出/入站 HTTP 测试全通过 |
| **M3：POSIX (`mlibc`) 与 `std::net`** | `mlibc` `AF_INET`（含 `epoll`/`poll`/`select`、`getaddrinfo`、`dup`/`fork` 共享语义）；`rust-naos` `std::net` 与 Tokio/Mio 网络 readiness 适配 | BusyBox `nc`/`wget` 可用；`rust-smoke-suite` 纳入 `std::net` 与 Tokio TCP/UDP 回归 |
| **M4：IPv6 与性能优化（按需）** | 零 ABI 破坏开启 `smoltcp` `proto-ipv6`（NDP/SLAAC/ICMPv6/AAAA/`AF_INET6`）；压测评估 `NetworkDevice` 单帧 RPC 瓶颈并按需升级共享内存 Ring 批量数据面 | IPv6 `ping -6`/TCP 测试通过；实测吞吐/延迟报告归档 |

---

## 11. 已锁定技术决策

1. **协议栈依赖引入**：直接通过 crates.io 引入 `smoltcp` 并由根 `Cargo.lock` 锁定版本，不单独 vendor 到 `naos/third_party/`。
2. **协议与分期策略**：NaoIDL 从 M1 起即按双栈（IPv4/IPv6）和双事件句柄 `epoll` 语义一次冻结，M1–M4 按能力分期实现。
3. **配置文件与工具**：M1 交付原生 Rust `/bin/ping`、`/bin/netctl` 与 `run/fakeroot/etc/hosts`；`/etc/resolv.conf` 遵循 `netd` 内存为主 + `tmpfs` `/run/resolv.conf` 动态同步 + 静态文件覆盖策略。
