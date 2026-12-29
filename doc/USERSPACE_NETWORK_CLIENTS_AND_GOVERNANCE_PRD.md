# NaOS 网络客户端、TLS 基础层与网络治理能力 PRD

## 1. 背景与目标

NaOS 目前已具备完整的用户态网络基础栈与部分安全服务能力：

- **用户态协议栈与管理面**：`netd`（`naos/src/usr/rust/netd`，基于 `smoltcp 0.12`）已提供 `NetStack`（`naos://system/net`）与 `NetAdmin`（`naos://system/net/admin`），支持单以太网口 DHCPv4 / 静态 IPv4、基础 IPv6 link-local 与静态地址/默认路由、TCP/UDP socket、ICMP `ping` 及 DNS 解析，并配套 `/bin/netctl` 与 `/bin/ping`。
- **标准库与异步网络底座**：`rust-naos` 已实现原生 `std::net`（`library/std/src/sys/net/connection/naos.rs`），`naos/third_party/mio` 与 `naos/third_party/tokio` 已适配 NaOS capability epoll，`sshd`（`naos/src/usr/rust/sshd`）已验证 crates.io 原版 `russh 0.67.1`（纯 Rust 密码学）与 `russh-sftp 4.0.0`。
- **安全与观测能力**：内核提供 `_s_getrandom` 熵源，`vfsd`/`ttyd`/`authd` 均已服务化，仓库内已集成 `rbpf` 与 `naos-bpf-agent`。

然而，当前网络子系统在日常使用与系统运维场景下仍存在两大明显缺口：
1. **缺少常用安全网络客户端与公共 TLS 底座**：缺少统一的 `rustls` 客户端/服务端基础能力、缺少 `sftp`/`scp` 文件传输客户端以及 `curl` 类 HTTP/HTTPS 客户端。
2. **缺少完整的网络治理能力**：`netd` 当前围绕单网卡主机栈构建，尚不支持 IPv6 SLAAC/RA/DHCPv6 自动配置、多网卡全局路由与跨网卡 IP 转发、有状态防火墙（Stateful Firewall）及 NAT（SNAT/MASQUERADE/DNAT）。

### 与现有文档的边界划分

- **基础网络协议栈与 socket 语义**：由 [`USERSPACE_NETWORK_ADR.md`](USERSPACE_NETWORK_ADR.md) 定义，本 PRD 在其上扩展多网卡路由、IPv6 自动配置、防火墙与 NAT，不破坏既有 `NetStack` 契约。
- **SSH 服务端与 `mio::net` / `tokio::net` / `getrandom` 底座**：由 [`USERSPACE_SSHD_PRD.md`](USERSPACE_SSHD_PRD.md) 定义，本 PRD 直接复用其交付的 `tokio::net`、`getrandom` 与 `russh`/`russh-sftp` 生态。
- **Rust `std` 与通用生态补全**：由 [`RUST_USERSPACE_ECOSYSTEM_PRD.md`](RUST_USERSPACE_ECOSYSTEM_PRD.md) 定义，本 PRD 聚焦网络客户端、TLS 基础层与 `netd` 治理面。

### 核心目标

1. **建立纯 Rust 公共 TLS 基础层（`naos-tls`）**：基于 `rustls` + `rustls-rustcrypto`（纯 Rust `CryptoProvider`，零 C/汇编交叉编译负担），统一根证书加载策略（优先 `/etc/ssl/certs/ca-bundle.pem`，缺失时 fallback 内置 `webpki-roots`），服务所有 HTTPS/TLS 客户端与服务端。
2. **交付原生 `sftp` / `scp`（及后续 `curl`）客户端**：复用 `russh` + `russh-sftp` 交付 `/bin/sftp` 与 `/bin/scp`（默认 SFTP 协议），后续基于 `naos-tls` 快速补齐 `/bin/curl` 与 SNTP 对时。
3. **补齐 `netd` 网络治理能力**：在 `netd` 内引入纯 Rust 数据面流水线（`etherparse` + `prefix-trie` + Conntrack/5 链），完善 IPv6（SLAAC/RA/DAD/DHCPv6/DNSv6）、多网卡全局路由与转发、有状态防火墙与 NAT，无需引入独立的逐包防火墙进程。
4. **清晰的最小权限能力边界**：控制面拆分为 `NetAdmin`（`naos://system/net/admin`，接口/IPv6/路由/转发/观测）与 `NetFirewall`（`naos://system/net/firewall`，防火墙/NAT/Conntrack）两个 capability 端点，既满足最小权限隔离，又为未来可选的 `firewalld` 控制面编排预留演进位。

---

## 2. 产品需求（PRD）

### 2.1 分期范围与验收标准

| 阶段 | 优先级 | 功能范围 | 验收标准 |
| :--- | :--- | :--- | :--- |
| **Phase 1** | **P0** | **公共 TLS 基础层与 SFTP/SCP 客户端**<br>- 新增共享 crate `naos-tls`（`rustls` + `rustls-rustcrypto`，优先读 `/etc/ssl/certs/ca-bundle.pem`，缺失时 fallback `webpki-roots`）<br>- 新增 `ssh-tools`（`/bin/sftp`、`/bin/scp`），复用 `russh` + `russh-sftp`<br>- 支持 Ed25519 公钥认证、密码认证、`~/.ssh/known_hosts` 校验<br>- `sftp` 支持交互式 REPL 与 `-b` 批处理；`scp` 默认走 SFTP 协议，支持 `-r` / `-P` / `-i` / `-p` 及 IPv6 `[addr]:path` | 1. Linux `cargo test` 覆盖 `naos-tls` 证书加载/回退、TLS 握手，以及 `sftp`/`scp` 上传、下载、递归目录、大文件流式传输与错误码；<br>2. NaOS QEMU 下可通过 `/bin/sftp` 与 `/bin/scp` 访问宿主机或本地 `sshd` 完成文件双向传输，且大文件传输内存占用恒定。 |
| **Phase 2** | **P0** | **多网卡全局路由、跨网卡转发与 IPv6 完善**<br>- `netd` 支持管理多张 `virtionetd` 网卡（`eth0..ethN`），支持接口 UP/DOWN、MTU 与多 CIDR<br>- 引入 `prefix-trie` 构建全局 IPv4/IPv6 FIB，支持直连路由、静态路由、多默认路由按 `metric` 选路<br>- 支持可开关的 IPv4/IPv6 跨网卡转发（TTL/HopLimit 递减、MTU 检查、ARP/NDP 邻居解析）<br>- IPv6 补齐 RS/RA SLAAC 自动配置、DAD、RDNSS、DHCPv6（`dhcproto`）及 DNSv6（A+AAAA）<br>- 扩展 `NetAdmin` IDL 与 `netctl iface/route/forward/ipv6` 子命令 | 1. Linux 虚拟多网卡拓扑单测验证 LPM 选路、跨 NIC 转发、TTL 超时回 ICMP、RA 自动下发前缀/默认路由/DNSv6；<br>2. NaOS QEMU 双网卡拓扑下可配置路由并完成跨网卡转发，`netctl route/iface` 展示与变更准确；IPv6 SLAAC 环境下自动获取全局地址并可 `ping`/通信。 |
| **Phase 3** | **P1** | **有状态防火墙、Conntrack 与 NAT**<br>- 在 `netd` 数据面接入 `etherparse` 5 链流水线（`PREROUTING`/`INPUT`/`FORWARD`/`OUTPUT`/`POSTROUTING`）<br>- 实现 5 元组 Conntrack（`NEW`/`ESTABLISHED`/`RELATED`/`CLOSING`、分级超时与容量上限）<br>- 实现规则匹配与动作（`ACCEPT`/`DROP`/`REJECT`、链默认策略、命中计数）<br>- 实现 `SNAT` / `MASQUERADE` / `DNAT` 及 L3/L4 校验和重算<br>- 新增 `NetFirewall`（`naos://system/net/firewall`）协议与 `netctl fw/nat/conntrack` 子命令<br>- 支持从 `/etc/netd/firewall.toml`（或 `netctl fw apply`）启动恢复规则 | 1. Linux 虚拟多网卡拓扑单测覆盖 5 链过滤、状态跟踪放行回程包、MASQUERADE 端口复用、DNAT 端口转发、Conntrack 超时淘汰；<br>2. NaOS QEMU 双网卡网关场景下，内网节点经 NaOS `MASQUERADE` 访问外部网络成功，配置 `DROP` 规则后非法流量被准确拦截且计数递增。 |
| **Phase 4** | **P1/P2** | **HTTP/HTTPS 客户端与 `timesyncd` 时间同步服务**<br>- 基于 `naos-tls` + `ureq`（或 `hyper` + `tokio-rustls`）交付 `/bin/curl`（支持 HTTP/HTTPS GET/POST、自定义 Header、输出到文件、跟随重定向、`-k` 跳过校验、自定义 `--cacert`）<br>- 新增轻量系统服务 `timesyncd`（由 `initd` 托管，仅授予 `NetStack` + `RtcClock(rtc_admin)` 最小权限），基于 `sntpc` 提供开机对时、周期性校时与单次校准命令，保障 TLS 证书有效期校验所需 UTC 时钟精度 | 1. Linux 本地 HTTPS 与模拟 NTP 服务单测通过；<br>2. NaOS QEMU 下 `timesyncd` 可完成校时并同步系统时间，`/bin/curl https://...` 正常校验 CA 证书并拉取内容，自签 CA 可通过 `/etc/ssl/certs/ca-bundle.pem` 或 `--cacert` 验证通过。 |

### 2.2 非目标（Out of Scope）

- 不引入 `openssl`、`native-tls`、`curl-rust`、`libssh2`（`ssh2`）、`ring`、`aws-lc-rs` 等依赖 C/汇编或 Linux 专属 netlink（`nftnl`/`rtnetlink`）的 crate。
- `scp` 不实现已废弃的传统 `-O`（legacy SCP）协议，统一采用现代 OpenSSH 默认的 SFTP 传输模式。
- 不在内核态实现任何 TLS、SSH、防火墙或 NAT 逻辑。
- 现阶段不引入独立的 `firewalld` 常驻进程，也不将 DHCPv4/DHCPv6 客户端从 `netd` 拆分为独立进程；数据面与 DHCP 客户端留在 `netd` 内（避免向外部暴露 raw/L2 socket 权限），仅未来需要提供内网地址分配（DHCP Server `dhcpd`）或高级策略编排（`firewalld`）时再单独建服务。
- 不在本 PRD 中实现动态路由协议（BGP/OSPF）或 IPsec/WireGuard VPN（可作为后续独立 PRD）。

### 2.3 非功能性需求

- **数据面零额外进程跳数**：防火墙、NAT、路由转发全部在 `netd` 进程内同步流水线完成，严禁拆成独立进程做逐包 IPC 中转。
- **内存与状态有界**：Conntrack 表、ARP/NDP 转发 pending 队列、NAT 端口池与 SFTP 文件读写缓冲区均设明确上限与超时淘汰策略，防止异常流量或大文件传输耗尽内存。
- **安全默认策略**：`ipv4_forwarding` / `ipv6_forwarding` 默认关闭；`sftp`/`scp` 默认开启主机指纹校验（`accept-new` 或 `yes`），严禁日志打印密码、私钥或会话密钥；TLS 默认强制校验服务端证书链与主机名。
- **双阶段测试友好**：所有核心逻辑（TLS 封装、SFTP/SCP 客户端状态机、FIB 查表、转发、SLAAC、Conntrack、防火墙与 NAT）均与 NaOS 底层传输解耦，优先在 Linux 宿主机通过 `cargo test --locked --workspace` 全覆盖验证。

---

## 3. 总体架构与分层设计

```mermaid
flowchart TB
    subgraph Clients["用户态网络客户端与管理工具"]
        SftpScp["/bin/sftp, /bin/scp (ssh-tools)"]
        Curl["/bin/curl (Phase 4)"]
        Netctl["/bin/netctl"]
    end

    subgraph SharedLibs["公共纯 Rust 基础库"]
        NaosTls["naos-tls (rustls + rustls-rustcrypto + CA store)"]
        Russh["russh + russh-sftp"]
    end

    subgraph Netd["netd (单一用户态网络栈进程)"]
        direction TB
        NetStackEp["NetStack (naos://system/net)"]
        NetAdminEp["NetAdmin (naos://system/net/admin)"]
        NetFwEp["NetFirewall (naos://system/net/firewall)"]

        subgraph ControlPlane["控制面状态"]
            Fib["全局 FIB (prefix-trie: IPv4/IPv6)"]
            FwTbl["5 链规则表 / NAT 表 / Conntrack"]
            Ipv6Ctrl["IPv6 SLAAC / DAD / DHCPv6 (dhcproto)"]
        end

        subgraph DataPlane["数据面流水线 (etherparse)"]
            Pipeline["PREROUTING(DNAT) -> Route -> INPUT/FORWARD(FW) -> OUTPUT(FW) -> POSTROUTING(SNAT)"]
            Smoltcp["多网卡 smoltcp::Interface (lo, eth0..ethN)"]
        end
    end

    Nic["virtionetd (eth0..ethN)"]
    Vfs["vfsd (/etc/ssl/certs, ~/.ssh, /etc/netd)"]
    Rng["Kernel _s_getrandom"]

    SftpScp --> Russh --> NetStackEp
    Curl --> NaosTls --> NetStackEp
    Netctl -->|"接口/路由/IPv6"| NetAdminEp
    Netctl -->|"防火墙/NAT/Conntrack"| NetFwEp

    NaosTls -.->|"CA PEM"| Vfs
    NaosTls -.-> Rng
    Russh -.-> Rng

    NetAdminEp --> Fib
    NetAdminEp --> Ipv6Ctrl
    NetFwEp --> FwTbl

    Nic <-->|"L2 原始帧"| Pipeline
    Pipeline <-->|"本机流量"| Smoltcp
    Pipeline -.-> Fib
    Pipeline -.-> FwTbl
    Smoltcp <--> NetStackEp
```

---

## 4. 关键技术设计

### 4.1 公共 TLS 基础层（`naos/src/usr/rust/naos-tls`）

- **依赖选型**：
  - `rustls`（`default-features = false, features = ["logging", "std", "tls12"]`）
  - `rustls-rustcrypto`（提供纯 Rust `CryptoProvider`，通过 `rustls::ClientConfig::builder_with_provider(...)` 显式注入，不依赖 `ring` / `aws-lc-rs`）
  - `rustls-pemfile`（解析 PEM 格式 CA 证书、客户端证书与私钥）
  - `webpki-roots`（内置 Mozilla 根证书集合作为 fallback）
  - 可选 feature：`tokio`（引入 `tokio-rustls`），默认支持 `std::net` 同步流。
- **根证书加载顺序**：
  1. 若调用方显式指定 `--cacert <path>`，仅加载该文件；
  2. 否则尝试加载 `/etc/ssl/certs/ca-bundle.pem`（若存在且包含有效证书则使用）；
  3. 若文件不存在，自动 fallback 至内置 `webpki-roots` 并记录一次性 debug 日志，保证系统未部署证书包时仍可正常使用 HTTPS。
- **时钟与熵源要求**：
  - 随机数依赖已接入 `_s_getrandom` 的 `getrandom` custom backend；
  - 证书有效期校验依赖系统 UTC 墙钟，Phase 4 配套提供 SNTP 客户端（`sntpc`）防止 RTC 偏差导致握手失败。

### 4.2 SFTP / SCP 客户端（`naos/src/usr/rust/ssh-tools`）

- **Crate 结构**：
  - `src/common.rs`：共享 SSH 连接建立、密钥/密码认证、`~/.ssh/known_hosts` 读写与指纹校验；
  - `src/bin/sftp.rs`：交互式 REPL 与 `-b` 批处理客户端；
  - `src/bin/scp.rs`：基于 `russh-sftp` 的命令行文件/目录拷贝客户端。
- **依赖复用**：严格对齐 [sshd/Cargo.toml](file:///home/fox/code/naos/naos/src/usr/rust/sshd/Cargo.toml) 中的 `russh` 与 `russh-sftp` 版本及纯 Rust feature 集，避免重复编译多版本密码学 crate。
- **`scp` 设计要点**：
  - 目标解析支持 `[[user@]host:]path` 与 IPv6 `[2001:db8::1]:path`，支持本地→远端、远端→本地（远端→远端可作为后续扩展）；
  - 默认且仅走 SFTP 协议，通过固定 64 KiB 分块流式读写实现大文件传输；
  - 支持 `-r`（递归目录创建与遍历）、`-P <port>`、`-i <identity_file>`、`-p`（保留权限与 mtime）。

### 4.3 `netd` 双层重构与多网卡全局路由

当前 `netd` 的 [device.rs](file:///home/fox/code/naos/naos/src/usr/rust/netd/src/device.rs) 已通过 `ChannelDevice` 解耦了 `virtionetd` 与 `smoltcp::Interface`，改造聚焦在以下三点：

1. **多网卡实例管理**：
   - 将 `netd` 内单一以太网口扩展为接口表（`lo` + `eth0..ethN`，支持动态注册多张 `virtionetd`），每张接口维护独立的 `ChannelDevice`、`smoltcp::Interface`、状态标志（`IFF_UP`/`IFF_RUNNING`）、MTU 及多个 IPv4/IPv6 CIDR。
2. **全局 FIB（`prefix-trie`）**：
   - 使用 `prefix-trie` 分别维护 IPv4 与 IPv6 最长前缀匹配（LPM）表，表项结构：
     ```text
     RouteEntry {
         prefix: IpCidr,           // 目的网段
         next_hop: Option<IpAddr>, // None 表示直连
         oif: IfaceId,             // 出接口
         metric: u32,              // 优先级（越小越优先）
         source: Connected | Static | Dhcp | Slaac,
     }
     ```
   - 接口地址变更或 DOWN 时，自动同步增删对应的 `Connected`/`Dhcp`/`Slaac` 路由。
   - 本机主动发起连接（TCP/UDP/ICMP）时，先查全局 FIB 确定出接口与源 IP，再在对应 `smoltcp::Interface` 上创建或驱动 socket。
3. **跨网卡 IP 转发**：
   - 仅在 `ipv4_forwarding` / `ipv6_forwarding` 开启且目的地址不属于本机任意接口时触发；
   - 转发路径执行：校验和与头部合法性检查 -> TTL / HopLimit 减 1（归零则回 ICMP Time Exceeded）-> 出接口 MTU 检查（IPv4 DF 或 IPv6 超限回 ICMP Fragmentation Needed / Packet Too Big）-> 查询出接口 ARP/NDP 邻居缓存重写 L2 源/目的 MAC -> 写入目标 `ChannelDevice` TX 队列；
   - 邻居未命中时将包缓存在有界 pending 队列（如每邻居最多 8 包、超时 2s）并触发目标接口发送 ARP Request / Neighbor Solicitation。

### 4.4 IPv6 完善

- **SLAAC + NDP（复用 `smoltcp::wire`）**：
  - 接口 UP 且开启 IPv6 自动配置时，周期发送 Router Solicitation（RS，按 RFC 4861 退避）；
  - 接收 Router Advertisement（RA），提取：
    - Prefix Information Option（A-flag 置位时基于 EUI-64 或稳定后缀生成全局单播地址，跟踪 valid/preferred lifetime）；
    - 默认路由器与路由器生命周期，写入全局 IPv6 FIB；
    - MTU Option 与 RDNSS Option（自动更新 DNSv6 服务器列表）；
  - 配置地址前执行 DAD（发 Neighbor Solicitation，检测冲突则标记地址无效并告警）。
- **DHCPv4 / DHCPv6 客户端进程归属**：
  - 现有 DHCPv4 客户端（`smoltcp::socket::dhcpv4::Socket`）及新增的 DHCPv6 客户端（`dhcproto`）均保留在 `netd` 内部，不拆分为独立进程，避免为未获取 IP 前的 L2/UDP 广播或多播收发额外开放 raw socket 权限；仅未来实现 DHCP Server（`dhcpd`）时再独立部署。
- **DHCPv6（`dhcproto`）**：
  - 监听 RA 的 M-flag（Managed，Stateful DHCPv6 获取地址 + DNS）与 O-flag（Other，Stateless DHCPv6 仅获取 DNS/域名），通过 UDP 546/547 完成 Solicit/Advertise/Request/Reply 或 Information-Request/Reply 状态机。
- **双栈 Socket 与 DNSv6**：
  - 升级 `NetStack::resolve_host`（[net_stack.naidl](file:///home/fox/code/naos/idl/system/net_stack.naidl)），支持同时查询并合并 A 与 AAAA 记录；
  - 补齐 `IPV6_V6ONLY=0` 时的双栈监听与 IPv4-mapped IPv6 地址转换。

### 4.5 防火墙、Conntrack 与 NAT

- **为什么不设独立防火墙进程**：
  - 防火墙/NAT/Conntrack 与路由查表同属逐包数据面，留在 `netd` 内可避免每包额外 IPC 与状态同步问题；
  - 未来若需要 Zone / 服务名编排等高级策略抽象，可在控制面增加可选 `firewalld` 进程并授予其 `NetFirewall` capability，数据面架构无需改动。
- **数据面流水线（`etherparse`）**：
  - 使用 `etherparse` 零拷贝解析 L2/L3/L4 头部，按精简 Netfilter 5 链执行：
    1. 入站网卡帧 → `PREROUTING`（匹配 Conntrack 反向 NAT 或 DNAT 规则，改写目的 IP/端口并重算校验和）→ 查全局 FIB；
    2. 目的为本机 → `INPUT`（防火墙过滤）→ 投递至对应 `smoltcp::Interface`；
    3. 目的非本机且转发开启 → `FORWARD`（防火墙过滤）→ `POSTROUTING`（SNAT/MASQUERADE 改写源 IP/端口并重算校验和）→ 邻居解析与目标网卡发送；
    4. 本机 `smoltcp` 发包 → 查全局 FIB → `OUTPUT`（防火墙过滤）→ `POSTROUTING`（SNAT/MASQUERADE）→ 网卡发送。
- **Conntrack 设计**：
  - 5 元组 `(proto, src_ip, src_port, dst_ip, dst_port)`（ICMP/ICMPv6 使用 type/code/id）映射到双向条目，记录状态（`NEW` / `ESTABLISHED` / `RELATED` / `CLOSING`）、双向 NAT 改写信息及最后活跃时间戳；
  - 分级超时：TCP Established（如 3600s）、TCP 握手/挥手（60s）、UDP（60s）、ICMP（30s），默认容量上限（如 8192 条），满载时优先淘汰最久未活跃的非 ESTABLISHED 条目。
- **规则与 NAT 模型**：
  - 过滤规则字段：`id`、`chain`、`priority`、`in_iface`、`out_iface`、`family`、`proto`、`src_cidr`、`dst_cidr`、`src_port_range`、`dst_port_range`、`ct_state_mask`、`action (ACCEPT|DROP|REJECT)`、`hit_packets`、`hit_bytes`；
  - NAT 规则字段：`id`、`chain (PREROUTING|POSTROUTING)`、`in_iface`/`out_iface`、`proto`、`match_src_cidr`/`match_dst_cidr`、`match_dst_port`、`kind (SNAT|MASQUERADE|DNAT)`、`translate_ip`、`translate_port_range`。

### 4.6 控制面能力边界：`NetAdmin` 与 `NetFirewall`

遵循 NaOS capability 最小权限原则，将管理协议划分为两个独立端点（均由 `netd` 发布）：

1. **扩展 `NetAdmin`（`naos://system/net/admin`，[net_admin.naidl](file:///home/fox/code/naos/idl/system/net_admin.naidl)）——连通性配置面**：
   - 保留现有接口列表、静态 IP、DHCP、DNS、socket 列表与指标方法；
   - 新增：`set_iface_state`（UP/DOWN/MTU）、`set_ipv6_autoconf`（SLAAC/DHCPv6 开关）、`list_routes`、`add_route`、`del_route`、`get_forwarding`、`set_forwarding`。
2. **新增 `NetFirewall`（`naos://system/net/firewall`，`idl/system/net_firewall.naidl`）——安全策略面**：
   - 方法：`get_chain_policies`、`set_chain_policy`、`list_fw_rules`、`add_fw_rule`、`del_fw_rule`、`flush_fw_rules`、`list_nat_rules`、`add_nat_rule`、`del_nat_rule`、`list_conntrack`、`flush_conntrack`。
   - 后续可基于 capability rights 细化只读查询与策略写权限，无需再拆协议。
3. **`netctl` CLI 扩展（[netctl.rs](file:///home/fox/code/naos/naos/src/usr/rust/netd/src/bin/netctl.rs)）**：
   - `netctl iface up|down|mtu <ifname> ...`
   - `netctl ipv6 autoconf <ifname> on|off`
   - `netctl route list|add|del ...`、`netctl forward ipv4|ipv6 on|off`
   - `netctl fw list|add|del|policy|flush|apply ...`
   - `netctl nat list|add|del ...`、`netctl conntrack list|flush`

### 4.7 （Phase 4）HTTP/HTTPS 客户端 `curl` 与 `timesyncd` 时间同步服务

- **`/bin/curl`**：基于 `naos-tls` + `ureq 3.x`（同步轻量，直接走 NaOS `std::net`；若需 HTTP/2 可切换 `hyper` + `tokio-rustls`），支持 `-X`、`-H`、`-d`、`-o`/`-O`、`-L`、`-i`/`-I`、`-k`、`--cacert`、`--connect-timeout`。
- **`timesyncd`（SNTP/NTP 时间同步服务）**：
  - **进程与权限边界**：作为独立轻量守护进程由 `initd` 托管，仅授予 `NetStack`（UDP 123）与 `RtcClock`（`rtc_admin` right，见 [rtc_clock.naidl](file:///home/fox/code/naos/idl/system/rtc_clock.naidl)）最小权限，普通进程无需获取改时权限（落地时需确认 `RtcClock::set_time` 或内核时钟接口同步更新系统墙钟）；
  - **Crate 选型与演进**：前期使用纯 Rust 的 **`sntpc`**（备选 `rsntp`）实现开机对时 + 周期性校时及手动单次同步命令（类 `systemd-timesyncd`）；未来若内核支持平滑调时（`adjtime`/slew）且需要多源时钟筛选或 NTS 加密对时，可平滑升级底层协议库至 `ntpd-rs` 的平台无关纯 Rust 核心 **`ntp-proto`**。

---

## 5. 测试与验收策略

严格遵循 NaOS 双阶段验证流程：

1. **阶段一：Linux 宿主机预检（`cargo test --locked --workspace`）**
   - `naos-tls`：验证自定义 CA PEM 加载、文件缺失自动回退 `webpki-roots`、自签证书握手成功与过期/域名不匹配拒绝；
   - `ssh-tools`：启动内存/回环 `russh::server` 测试夹具，验证 `sftp` 与 `scp` 的上传/下载、递归目录、大文件流控、主机指纹校验与权限错误；
   - `netd` 数据面与控制面：构建纯内存多网卡虚拟交换机测试夹具，覆盖 LPM 多默认路由选路、跨网卡转发（TTL/MTU/ARP/NDP）、IPv6 RA/SLAAC/RDNSS/DHCPv6、5 链防火墙过滤、Conntrack 超时淘汰、SNAT/MASQUERADE/DNAT 校验和正确性。
2. **阶段二：NaOS 工具链交叉编译与 QEMU 端到端验收**
   - 使用固定 Rust 工具链构建完整系统镜像，通过 `util/run.py` 启动 QEMU 并使用 `util/vcon.py` 执行端到端命令检查：
     - Phase 1：在 NaOS 内执行 `/bin/sftp`、`/bin/scp` 与宿主机/本地 `sshd` 传输并校验 SHA-256；
     - Phase 2：双 VirtIO-Net 网卡 QEMU 拓扑下验证 `netctl route/forward` 跨网段转发与 IPv6 SLAAC 自动配置；
     - Phase 3：双网卡拓扑下验证 `netctl fw/nat` 规则拦截、计数、端口转发与 MASQUERADE 共享上网；
     - Phase 4：执行 `/bin/curl https://...` 验证真实 TLS 握手与证书校验。

---

## 6. 风险与缓解措施

| 风险项 | 影响 | 缓解措施 |
| :--- | :--- | :--- |
| **纯 Rust TLS 握手性能** | `rustls-rustcrypto` 相比汇编优化的 `ring`/`aws-lc-rs` 握手 CPU 开销更高 | 客户端与常规管理流量完全够用；开启 Release LTO 优化；架构上通过 `naos-tls` 隔离 `CryptoProvider`，未来如有高并发需求可无痛替换底层 provider。 |
| **RTC 墙钟偏差导致 TLS 校验失败** | QEMU 或真机时间滞后/超前会触发 X.509 `NotValidYet`/`Expired` | QEMU 默认同步宿主机 UTC；Phase 4 提供 SNTP 对时工具，且 `curl` 保留调试用 `-k` 选项。 |
| **Conntrack / pending 队列内存膨胀** | 扫描流量或端口洪泛可能导致 `netd` OOM | 所有表项强制固定上限 + LRU/非活跃优先淘汰 + 分级超时回收，并在 `NetAdmin` 指标中暴露淘汰计数。 |
| **多网卡转发环路与校验和错误** | 错误路由或 NAT 改写导致包被对端静默丢弃 | 严格执行 TTL/HopLimit 递减与 ICMP 报错；使用 `etherparse` 标准校验和计算并在 Linux 单测中对比 `smoltcp` 协议栈收包校验结果。 |
