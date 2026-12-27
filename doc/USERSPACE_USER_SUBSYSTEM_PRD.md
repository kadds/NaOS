# PRD：NaOS 用户子系统与文件系统权限架构（`authd`、内核凭证与 `vfsd` DAC）

- 状态：Draft / Review Ready（核心架构与边界已收敛，待最终审阅后进入 M1 实施）
- 日期：2026-12-27
- 适用范围：NaOS x86-64 内核进程凭证与 IPC 身份打标、用户态认证与用户管理服务 `authd`、公共 DAC 判定库 `naos-dac`、`vfsd` / `tmpfsd` / `exfatd` 文件系统权限、`ServiceDirectory` 视图隔离、`mlibc` POSIX 适配、`gettyd` / `ttyd` / `initd` 及基础用户态工具
- 关联文档：
  - [总体架构](ARCHITECTURE.md)
  - [原生对象与能力边界](OBJECT_CALL_ADR.md)
  - [用户态文件系统架构](USERSPACE_FILESYSTEM_ADR.md)
  - [VFS 与块设备架构](VFS_BLOCK_DEVICE_ADR.md)
  - [用户态 TTY / PTY 架构](TTY_PTY_USERSPACE_ADR.md)
  - [用户态输入子系统 PRD](USERSPACE_INPUT_PRD.md)

---

## 1. 背景与目标

### 1.1 当前现状与核心痛点

NaOS 已完成用户态 VFS（`vfsd`）、文件系统 worker（`exfatd` / `tmpfsd` / `ramdiskd`）、动态链接器（`ld-naos`）、终端链（`gettyd` / `ttyd` / `consoled`）、输入汇聚（`inputd`）与网络栈（`netd`）的微内核化建设，但在**主体身份（User/Group）与权限隔离**上仍处于单用户阶段：

1. **内核与 POSIX 均无真实身份模型**：`mlibc` 中的 `GetUid` / `GetEuid` / `GetGid` / `GetEgid`（[`generic.cpp`](../naos/libc/mlibc/sysdeps/naos/generic/generic.cpp#L10128-L10133)）全部硬编码返回 `0`；内核进程对象仅追踪 `pid` / `instance_id` / `session` / `pgrp`，不维护不可伪造的用户/组凭证。
2. **文件系统未执行权限检查**：[`stat.naidl`](../idl/system/fragments/stat.naidl) 虽已冻结 `mode` / `uid` / `gid` 字段，[`metadata.naidl`](../idl/system/fragments/metadata.naidl) 仅支持修改 `mode` 与时间戳，尚无 `uid`/`gid` 更新；`vfsd` 在路径遍历、打开、创建、删除、重命名时均未执行 POSIX DAC 判定。
3. **当前生产根分区为 FAT32（`exfatd`）**：磁盘格式本身不存储 Unix `uid` / `gid` / `mode`，若直接强制要求所有挂载具备原生 POSIX 元数据会导致现有系统盘不可用；需要明确的挂载合成与兼容策略。
4. **缺少登录鉴权与服务权限隔离**：`gettyd` 目前直接为每个串口/控制台拉起无隔离的 root `/bin/sh`，且所有进程默认继承完整 `ServiceDirectory`，普通进程理论上可直接解析 `platformd`、`vfs_mount`、`net_admin` 等高危管理服务。
5. **传统 Unix 机制存在安全与历史包袱**：照搬 `/etc/passwd`、`/etc/shadow`、`crypt(3)`、PAM、`setuid-root` 二进制与庞大的 `systemd-logind` 与 NaOS 的 Capability-first 哲学背道而驰，且会引入环境污染、TOCTOU、共享 `/tmp` 竞态等经典漏洞。

### 1.2 核心设计原则与目标

1. **Capability 与 Credentials 正交分层**：
   - **Capability 层**决定进程能触达哪些内核/系统服务与对象（通过 `ServiceDirectory.derive_view` 与对象权利位收敛）；
   - **Credentials 层**决定进程在共享命名空间（文件系统、Socket、信号、IPC）中以何种 POSIX `uid`/`gid` 身份操作。
   - `uid == 0` 仅代表 POSIX DAC 语义下的超级用户，**绝不自动赋予**绕过 Capability 边界的硬件/挂载/关机权限。
2. **极简 `authd`，不引入 `logind`**：Seat/VT 切换已由 `inputd`（[`InputSeat`](../idl/system/input_seat.naidl) / [`InputSession`](../idl/system/input_session.naidl)）管理，电源管理已由 `platformd` 管理，终端桥接已由 `gettyd` / `ttyd` 管理；用户子系统仅需一个轻量常驻服务 **`authd`** 负责账户管理、凭据验证与受控会话拉起。
3. **告别 `/etc/passwd`、`/etc/shadow` 与 `setuid-root` 二进制**：
   - 密码与账户存储完全由 `authd` 私有管理（结构化存储 + Argon2id + `EntropySource`）；
   - `mlibc` 的 `getpwnam` / `getpwuid` / `getgrnam` / `getgrgid` 直接通过只读 `UserDirectory` NaoIDL 接口查询 `authd`；
   - 不支持隐式 `setuid-root` 可执行文件提权，`login` / `su` / `sudo` / `passwd` 均为无特权客户端，通过 `naos://system/auth` 请求 `authd` 代办。
4. **文件系统权限兼容 POSIX 同时发挥 Capability 优势**：
   - `vfsd` 作为统一策略执行点（PEP）执行完整 POSIX DAC；
   - 在协议与句柄层引入**目录作用域封顶（`CONFINED` / `READ_ONLY` / `NOEXEC`）**、**`File` `EXEC` 权利与 `File.materialize` 闭环**、**原子路径解析标志（类 `openat2`）**、**句柄单向衰减**与**每用户私有 `/run/user/<uid>` / `/tmp`**。

---

## 2. 范围与非目标

### 2.1 本期覆盖范围（In Scope）

| 层级 / 模块 | 覆盖内容 | 优先级 |
| :--- | :--- | :--- |
| 内核凭证与 IPC 打标 | `ProcessCredentials`（`ruid`/`euid`/`suid`、`rgid`/`egid`/`sgid`、附加组、`cred_generation`）；`na_channel_receive_frame` 零拷贝身份打标；`Process` 协议凭证读写；`ProcessCredAuthority` 唯一提权权威 | P0 |
| 公共 DAC 判定库 | 平台无关 Rust crate `naos-dac`（路径遍历、rwx/sticky/setgid、chmod/chown 规则、可选简化扩展授权条目），支持 Linux 单元测试与 NaOS 复用 | P0 |
| `vfsd` 与文件系统协议 | `vfsd` 统一接入 `naos-dac`；`MetadataUpdate` 扩展 `UID`/`GID`；`Vfs.prepare_mount` 扩展默认权限与 `quiet` 选项；`Directory` 作用域衰减与防 TOCTOU 解析标志；`File` `EXEC` 权利闭环 | P0 |
| FS Worker 适配 | `tmpfsd` / `ramdiskd` 完整持久化 `uid`/`gid`/`mode`（含 sticky/setgid）；`exfatd`（FAT32/exFAT）挂载默认权限合成与兼容模式 | P0 |
| `authd` 服务 | Rust 用户态服务；私有结构化账户/凭据库（Argon2id + `EntropySource`）；`UserDirectory` 只读查询、`AuthService` 认证/会话拉起/改密、`AuthAdmin` 用户与策略管理；通过 `ServiceDirectory.derive_view` 派生角色服务视图 | P0 |
| `mlibc` 生态适配 | 接通 `get*/set*uid/gid/groups`、`umask`、`chmod/fchmod/chown/fchown/lchown`、`access/faccessat`、`getpwnam/getpwuid/getgrnam/getgrgid`（直连 `UserDirectory`） | P0 |
| 登录链路与原生工具 | `gettyd` + `ttyd` 接入 `/bin/login` 与登出 PTY `revoke`（保留 `vcon` 免密调试配置）；原生 Rust 工具 `/bin/login`、`/bin/passwd`、`/bin/su`、`/bin/sudo`、`/bin/userctl`、`/bin/id` | P1 |
| 跨子系统权限收口 | `Process` 信号/调试/调度权限校验；`udsd` `SO_PEERCRED`；`shmd` / `fifod` 接入 `naos-dac`；`initd` 支持以非 root 服务账号启动系统守护进程 | P1 |

### 2.2 明确非目标（Non-Goals）

- **不实现 `systemd-logind` / D-Bus / Polkit / PAM**：Seat、电源、TTY 已由现有服务各司其职；认证与策略内聚在 `authd`。
- **不维护 `/etc/passwd`、`/etc/group`、`/etc/shadow` 作为权威源**：不引入 `crypt(3)` 历史哈希格式。
- **不支持隐式 `setuid-root` 可执行文件自动提权**：避免用户态动态链接器环境注入与权限混淆。
- **不实现复杂 POSIX.1e ACL（mask/default 继承）与 SELinux/AppArmor 强制访问控制**：多主体共享通过目录 Capability 衰减与轻量扩展授权条目解决。
- **不在 FAT32/exFAT 磁盘上发明私有隐藏 sidecar 文件模拟 Unix 权限**：避免与宿主机 FAT32 工具状态分裂；持久化多用户根分区留待原生 POSIX 磁盘文件系统（如 ext2/ext4）接入。
- **网络认证后端（LDAP / Kerberos / OIDC）**：本期仅支持本地凭据库，协议层预留多凭据类型以便未来扩展。

---

## 3. 总体架构与信任边界

```text
┌─────────────────────────────────────────────────────────────────────────────┐
│ 用户进程 / 原生工具 / POSIX 程序 (via mlibc)                                  │
│  ┌──────────────┐  ┌─────────────────────────┐  ┌────────────────────────┐  │
│  │ login/su/sudo│  │ ls / ps / id / BusyBox  │  │ 普通用户应用 & Shell    │  │
│  │ passwd/userctl  │ (getpw*/stat/open/chmod)│  │ (受限 ServiceDirectory) │  │
│  └──────┬───────┘  └────────────┬────────────┘  └───────────┬────────────┘  │
└─────────┼───────────────────────┼───────────────────────────┼───────────────┘
          │ naos://system/auth    │ naos://system/user-dir    │ 受限 URI 视图
          │ (AuthService/Admin)   │ (UserDirectory 只读)      │ (derive_view)
          ▼                       ▼                           ▼
┌─────────────────────────────────────────┐     ┌─────────────────────────────┐
│ authd (Rust 系统服务，initd 监管)        │     │ vfsd (统一权限判定点 PEP)    │
│ • 私有结构化账户/凭据库 (/etc/auth/*)    │     │ • 内置 naos-dac 判定引擎     │
│ • Argon2id + EntropySource 验密与锁退避  │     │ • 消费内核打标 caller_euid/  │
│ • 唯一持有 ProcessCredAuthority         │     │   egid/ruid/rgid/cred_gen   │
│ • 调 ServiceDirectory.derive_view 派生  │     │ • 句柄级权限固化与目录封顶   │
│   角色视图并拉起目标 uid/gid 会话        │     │ • 协调 tmpfsd / exfatd / FS  │
└───────────────────┬─────────────────────┘     └──────────────┬──────────────┘
                    │ ProcessCredAuthority                     │ Kernel IPC
                    ▼                                          ▼
┌─────────────────────────────────────────────────────────────────────────────┐
│ NaOS 内核                                                                    │
│ • ProcessCredentials (ruid/euid/suid, rgid/egid/sgid, groups[32], cred_gen) │
│ • na_channel_receive_frame 自动打标不可伪造调用者身份                         │
│ • ServiceDirectory (已有 create_view / derive_view 内核校验视图衰减)          │
│ • Process 协议 (凭证读取/降权、信号与观测权限校验)                            │
└─────────────────────────────────────────────────────────────────────────────┘
```

### 3.1 服务 URI 与角色视图分级

完全复用内核 [`ServiceDirectory.derive_view`](../idl/system/service_directory.naidl#L72-L79)，无需新增内核注册表机制：

| URI | 协议 | 提供方 | 系统/Root 视图 | 普通用户视图（`authd` 派生） |
| :--- | :--- | :--- | :--- | :--- |
| `naos://system/user-dir` | `UserDirectory` | `authd` | 可见（只读） | **可见（只读）** |
| `naos://system/auth` | `AuthService` | `authd` | 可见 | **可见**（受限：仅自改密码、验密与按策略申请会话） |
| `naos://system/auth/admin` | `AuthAdmin` | `authd` | 仅特权/管理员 | **不可见** |
| `naos://service/fs/vfs` | `Vfs` | `vfsd` | 完整权利 | **仅 `vfs_lookup`**（剥离 `vfs_mount` / `vfs_inspect`）或仅经 bootstrap `Directory` 访问 |
| `naos://system/net` | `NetStack` | `netd` | 可见 | **可见**（或按用户策略控制） |
| `naos://system/net/admin` | `NetAdmin` | `netd` | 仅特权 | **不可见** |
| `naos://system/platform-power` | `PlatformPowerControl` | `platformd` | 仅特权 | **不可见** |
| `naos://system/input/admin` | `InputAdmin` | `inputd` | 仅特权 | **不可见** |
| `naos://kernel/*` | 内核硬件/控制视图 | 内核 | 按服务最小授权 | **不可见** |

### 3.2 核心信任不变量

1. **调用方身份不可伪造**：任何用户态服务（`vfsd`、`authd`、`udsd`、`shmd`、`fifod`）**严禁**信任请求体中由客户端自报的 `uid`/`gid`，必须且只能以内核在 `na_channel_receive_frame` 中打标的凭证为准。
2. **提权权威唯一收敛**：内核仅在早期引导阶段向 `initd` 授予 `ProcessCredAuthority`（由 `initd` 派生/移交给 `authd`）；普通进程永远无法通过 `ServiceDirectory` 或 `Process` 句柄获取跨用户设凭证能力。
3. **Bootstrap 契约不变**：遵守 `AGENTS.md` 规范，不向通用进程 bootstrap 新增用户专属能力类型；`UserDirectory` / `AuthService` 均通过 `ServiceDirectory` URI 解析。

---

## 4. 内核凭证模型与不可伪造 IPC 传递

### 4.1 内核 `ProcessCredentials` 结构

在内核进程控制块中新增不可直接由用户态篡改的凭证结构：

```cpp
struct process_credentials {
    uint32_t ruid;
    uint32_t euid;
    uint32_t suid;
    uint32_t rgid;
    uint32_t egid;
    uint32_t sgid;
    uint32_t flags;             // bit0 = NO_NEW_PRIVS
    uint32_t group_count;       // 0..32
    uint32_t groups[32];        // 升序去重存储，便于二分/线性扫描
    uint64_t cred_generation;   // 进程内单调递增，每次变更 +1
};
```

- **初始状态**：内核启动的早期系统服务（`platformd`、`pcied`、`vfsd`、`exfatd`、`initd`）默认 `uid = 0, gid = 0, cred_generation = 1`。
- **继承规则**：`fork` 与原生两阶段 `spawn` 默认继承父进程当前的 `ProcessCredentials`；持有 `ProcessCredAuthority` 的父进程（如 `initd` / `authd`）可在子进程处于 `DEFERRED` 状态（`Process.start` 之前）一次性设定目标子进程的初始凭证，再调用 `Process.start` 启动。

### 4.2 进程自身凭证变更规则（POSIX 语义）

进程可通过自身的 `Process` handle 调用 `set_credentials`：
- **当 `euid == 0`**：允许修改为任意合法 `ruid`/`euid`/`suid`/`rgid`/`egid`/`sgid` 及附加组（典型场景：降权放弃 root）。一旦将 `ruid`/`euid`/`suid` 全部降为非零，后续无法自行恢复为 `0`。
- **当 `euid != 0`**：仅允许在当前 `{ruid, euid, suid}` 集合内切换 `euid`（及在 `{rgid, egid, sgid}` 内切换 `egid`），禁止修改附加组，禁止设为集合外的任意 `uid`/`gid`，违者返回 `EPERM`。
- **跨用户切换**：只有持有 `ProcessCredAuthority`（且目标子进程处于 `DEFERRED` 状态）时，才允许为新进程注入任意目标用户的完整 `ProcessCredentials`。

### 4.3 `na_channel_receive_frame` 零拷贝身份打标

扩展 [`na_channel_receive_frame`](../naos/include/naos/abi.h#L800-L819)（利用首字段 `struct_size` 保持 ABI 前向兼容）：

```c
typedef struct na_channel_receive_frame
{
    /* ... 现有字段保持不变，直至 caller_pid ... */
    uint64_t caller_pid;
    /* 以下为新增输出字段，内核在投递协议请求时原子快照调用方当前凭证；
     * 原始 raw channel receive 保持全 0。 */
    uint32_t caller_euid;
    uint32_t caller_egid;
    uint32_t caller_ruid;
    uint32_t caller_rgid;
    uint64_t caller_cred_generation;
} na_channel_receive_frame_t;
```

**附加组（supplementary groups）懒查询机制**：
- 绝大部分文件系统/IPC 请求只需比对 `caller_euid` 和 `caller_egid`，热路径 **0 额外 syscall / 0 额外 IPC**。
- 仅当服务端（如 `vfsd`）判定“owner 不匹配、primary `egid` 不匹配、且目标资源具有有效的 `group` 权限位”时，调用内核轻量查询接口（按 `caller_pid` 读取 `(cred_generation, groups[])`），并在服务端 LRU 缓存 `(pid, cred_generation) -> groups`；一旦后续请求携带的 `caller_cred_generation` 变化，缓存自动失效。

---

## 5. 原生认证与用户管理服务（`authd`）

### 5.1 账户与凭据数据模型（无 `/etc/passwd` 与 `/etc/shadow`）

`authd` 是系统内用户、组、凭据与提权策略的唯一事实来源，数据保存在仅 `authd` 可访问的私有目录 `/etc/auth/`（权限 `0700`，属主 `0:0` 或 `_authd`）：

```text
/etc/auth/
├── users.toml          # 用户元数据（uid, name, primary_gid, home, shell, role, locked, extra_gids）
├── groups.toml         # 组定义（gid, name, members）
├── credentials.toml    # 敏感凭据（Argon2id PHC 串、Ed25519 公钥、允许免密策略、失败计数）
└── policy.toml         # 提权策略（类似精简 sudoers：哪些用户/组可免密或验密提权）
```

> 所有写入均采用 **`write(tmp)` + `fsync` + `rename_at` 原子替换**，避免断电或崩溃导致账户库损坏。

**保留 UID/GID 区间约定**：
- `0`：`root`（系统管理员账号，POSIX DAC 超级用户）
- `1..999`：系统服务专用账号（如 `_vfsd`、`_authd`、`_netd`、`_udsd`、`_consoled`、`_inputd`、`tty` 组等，默认 `shell = /bin/false`、禁止交互登录）
- `1000..65533`：普通交互用户
- `65534`：`nobody` / `nogroup`（无特权匿名主体）

### 5.2 密码学与安全防护

- **口令哈希**：固定使用 **Argon2id**（默认参数按 QEMU/实体机均衡调优，例如 `m = 16 MiB, t = 2, p = 1`，并在配置文件中记录参数以便未来平滑升级），盐值固定 16 字节，从 `naos://service/entropy`（`EntropySource`）获取。
- **常量时间比对**：哈希校验采用常量时间比较，避免时序侧信道。
- **暴力破解防护**：按 `uid` 维护连续失败计数与指数退避延迟（如 3 次失败后递增等待 1s → 2s → 4s → 8s），超过阈值临时锁定并记录审计日志（经 `_s_log` 输出）。
- **多凭据扩展**：凭据条目使用 tagged enum（`Password(Argon2id)`、`Ed25519PubKey`、`NoPasswordLocalOnly`），未来接入 SSH 或硬件密钥时无需重构存储格式。

### 5.3 会话拉起与 `ServiceDirectory` 角色视图

当 `login` / `su` / `sudo` 调用 `AuthService.open_session` 或 `exec_as` 时，`authd` 执行以下原子流程：
1. 校验调用者身份（`caller_euid`）与认证凭据或 `policy.toml` 策略；
2. 检查目标用户未被锁定且允许对应会话类型；
3. 根据目标用户角色（`admin` / `standard` / `service`）调用 `ServiceDirectory.derive_view` 构造受限 `ServiceDirectory` 句柄；
4. 为交互用户确保 `/run/user/<uid>`（`0700`）存在（位于 `tmpfsd`）；若传入 PTY slave 句柄，通知 `ttyd` 将该 PTY 归属更新为 `target_uid:tty (0620)`；
5. 使用 `ProcessCredAuthority` 创建 `DEFERRED` 子进程，设置目标 `ProcessCredentials`，通过标准 bootstrap 移交 `Directory`（root/cwd，可按策略叠加作用域衰减）、衰减后的 `ServiceDirectory` 与 `stdio`/PTY，并注入干净的环境变量白名单（`USER`、`LOGNAME`、`HOME`、`SHELL`、`XDG_RUNTIME_DIR`、`PATH`、`TERM`）；
6. 调用 `Process.start` 启动子进程，仅将带 `process_wait | process_inspect` 权利的子进程句柄返回给调用方。

---

## 6. 文件系统与 VFS 权限兼容及 Capability 增强

### 6.1 统一策略执行点：`vfsd` + 公共 `naos-dac` Crate

所有文件系统访问控制统一在 **`vfsd`** 内执行，抽离为无平台依赖的纯 Rust 库 **`naos-dac`**（可同时被 `shmd` / `fifod` 复用，并直接在 Linux 上跑完整单元测试）。

#### 核心判定规则（完全兼容 POSIX.1-2017）

1. **路径遍历**：解析路径每一级中间目录时检查 `X_OK`（搜索权限）。
2. **主客体匹配顺序**：
   - 若 `subject.euid == 0`：读写绕过普通 DAC 限制；**执行权限（`X_OK`）仍要求普通文件至少存在任意一个执行位（`mode & 0111 != 0`）**（与 Linux 语义一致）。
   - 若 `subject.euid == inode.uid`：取 owner 位（`mode >> 6`）。
   - 若 `subject.egid == inode.gid` 或 `inode.gid ∈ subject.groups`：取 group 位（`mode >> 3`）。
   - 否则：取 other 位（`mode & 07`）。
3. **打开与创建**：
   - `Directory.open` 按访问意图检查 `R_OK` / `W_OK` / `X_OK`；`O_CREAT` 不存在时检查父目录 `W_OK | X_OK`，新节点 `uid = caller_euid`，`gid = (parent.mode & S_ISGID) ? parent.gid : caller_egid`；若新建目录且父目录有 `S_ISGID`，子目录继承 `S_ISGID`。
   - `access` / `faccessat`：默认按 `(caller_ruid, caller_rgid)` 判定，带 `AT_EACCESS` 时按 `(caller_euid, caller_egid)` 判定。
4. **删除与重命名（Sticky Bit）**：
   - 检查父目录 `W_OK | X_OK`；
   - 若父目录含 `S_ISVTX`（`01000`），要求 `caller_euid == 0 || caller_euid == parent.uid || caller_euid == target.uid`，否则返回 `EPERM`。
5. **`chmod` / `chown` / `utimens`（`set_metadata`）**：
   - `chmod`：要求 `caller_euid == 0 || caller_euid == target.uid`；非 root 且目标 `gid` 不在调用者组中时自动清除 `S_ISGID`。
   - `chown`：非 root 禁止更改 `uid`（允许 `uid` 不变），修改 `gid` 时目标 `gid` 必须属于调用者的主组或附加组；成功变更属主/属组后自动清除 `S_ISUID` / `S_ISGID`。
   - 写入数据（`pwrite` / `write` / `truncate`）时，若非 root，自动清除 `S_ISUID` / `S_ISGID`。
6. **打开时检查 + 句柄权限固化**：
   - `Directory.open` 通过检查后，在 `vfsd` 会话状态中固化该 `File` / `Directory` 句柄被批准的操作掩码（`READ` / `WRITE` / `EXEC` / `ADMIN`）。
   - 后续 `File.read` / `write` / `truncate` 仅校验句柄绑定权限，符合 POSIX“打开后 `chmod` 不影响已打开 fd”语义。

### 6.2 多文件系统后端兼容矩阵

| 文件系统后端 | 元数据能力 | 兼容与持久化策略 |
| :--- | :--- | :--- |
| **`tmpfsd` / `ramdiskd`** | 原生内存 inode | 完整支持 `uid` / `gid` / `mode`（含 `S_ISVTX` / `S_ISGID`）及可选扩展授权条目；`/tmp` 默认 `01777`，`/run/user/<uid>` 默认 `0700`。 |
| **`exfatd`（FAT32 / exFAT，当前根盘）** | 磁盘无 Unix 元数据 | **挂载参数合成 + Quiet 兼容**：<br>1. `Vfs.prepare_mount` 传入 `default_uid=0, default_gid=0, dmask=0022, fmask=0022`（保留可执行位，确保 `/bin/*` 正常执行）；<br>2. 默认开启 **`QUIET_METADATA` 兼容模式**：`chmod`/`chown` 仍先经过 `vfsd` 权限合法性检查（防止普通用户误以为可以修改系统文件），检查通过后因底层介质不支持持久化元数据而静默返回 `OK`（避免 `tar`、`cp -p`、coreutils 脚本在 FAT32 根盘上失败）；可通过挂载标志切换为严格模式（返回 `EOPNOTSUPP`）；<br>3. 不在 FAT32 上写隐藏 sidecar 文件。 |
| **未来原生 POSIX 磁盘 FS（如 ext2/ext4）** | 原生磁盘 inode | 直接持久化 `vfsd` 透传的 `uid` / `gid` / `mode`，零协议改动切换为完整多用户根分区。 |

### 6.3 超越传统 POSIX 的 Capability 权限增强

在保持 POSIX 100% 兼容的基础上，利用 NaOS `Directory` / `File` 句柄机制落地五项结构性优化：

1. **目录句柄作用域衰减（替代 `chroot` / Mount Namespace）**：
   - 扩展 [`directory.naidl`](../idl/system/directory.naidl) 增加 `clone_scoped(scope_flags)`：
     - `DIR_SCOPE_CONFINED`：`..` 封顶在该目录，无法逃逸到父目录（零 root 轻量沙箱，供 `initd` 隔离服务和 `authd` 隔离用户使用）；
     - `DIR_SCOPE_READ_ONLY`：屏蔽该句柄及一切派生句柄的写、创建、删除、修改元数据操作；
     - `DIR_SCOPE_NOEXEC`：禁止从该子树以可执行意图打开文件。
   - 衰减单向不可逆（子句柄只能叠加更严格的标志）。
2. **`EXEC` 权利与 `File.materialize` 闭环**：
   - 只有通过 `Directory.open` 的可执行检查（且无 `NOEXEC` 挂载/目录限制）获得的 `File` 句柄才具备 `EXEC` 权限；
   - `File.materialize` 及内核可执行文件加载器校验该权限，在架构层面严格闭环 `noexec` 与 `W^X`。
3. **原子路径解析标志（防 TOCTOU，类 `openat2`）**：
   - `Directory.open` / `stat_node` 的 `flags` 支持 `RESOLVE_BENEATH`、`RESOLVE_NO_SYMLINKS`、`RESOLVE_NO_XDEV`，供 `authd`、包管理及安全敏感服务彻底消除符号链接与跨挂载点竞争。
4. **轻量扩展授权条目（简化 ACL 预留）**：
   - 在 `naos-dac` 与原生后端预留每节点最多 8 条 `(subject_kind: uid|gid, id, rwx)` 扩展授权条目；判定规则为“显式匹配优先，未命中回退标准 9-bit `rwx`”，不实现复杂的 POSIX.1e mask 计算，解决多守护进程安全共享目录而无需 `0777` 的痛点。
5. **Per-User 隔离目录与 PTY Capability 吊销**：
   - `authd` 为每个登录会话在 `tmpfsd` 中准备 `0700` 的 `/run/user/<uid>`（并支持通过 per-session 绑定提供私有 `/tmp`）；
   - 用户登出或终端断连时，`ttyd` / `gettyd` 直接吊销（`revoke`）该会话的 PTY slave endpoint，残留后台进程无法继续读写终端。

---

## 7. NaoIDL 协议详细定义

### 7.1 新增 `idl/system/auth.naidl`

```naidl
library naos.system;

struct UserInfo {
    u32 uid @id(1);
    u32 primary_gid @id(2);
    u32 flags @id(3);               // bit0=LOCKED, bit1=NO_LOGIN, bit2=ADMIN
    u32 name_len @id(4);
    array<u8, 64> name @id(5);
    u32 home_len @id(6);
    array<u8, 256> home @id(7);
    u32 shell_len @id(8);
    array<u8, 256> shell @id(9);
};

struct GroupInfo {
    u32 gid @id(1);
    u32 name_len @id(2);
    array<u8, 64> name @id(3);
    u32 member_count @id(4);
    array<u32, 64> member_uids @id(5);
};

// 只读身份映射服务（naos://system/user-dir），供 mlibc getpw*/getgr* 与工具查询
protocol UserDirectory @uuid("a1c4e910-7b2f-4d8a-9c51-3e8f2a104b11") @revision(1) @features(0) @scope(73) @uapi_name("USER_DIRECTORY") {
    method lookup_user_by_uid @id(1) @concurrent @errors(ENOENT) {
        u32 uid @id(1);
    } -> {
        UserInfo user @id(1);
    };
    method lookup_user_by_name @id(2) @concurrent @errors(ENOENT, EINVAL) {
        u32 name_len @id(1);
        array<u8, 64> name @id(2);
    } -> {
        UserInfo user @id(1);
    };
    method lookup_group_by_gid @id(3) @concurrent @errors(ENOENT) {
        u32 gid @id(1);
    } -> {
        GroupInfo group @id(1);
    };
    method lookup_group_by_name @id(4) @concurrent @errors(ENOENT, EINVAL) {
        u32 name_len @id(1);
        array<u8, 64> name @id(2);
    } -> {
        GroupInfo group @id(1);
    };
    method list_users @id(5) @concurrent @errors(EINVAL) {
        u32 after_uid @id(1);
        u32 max_count @id(2);
        handle<memory_object, memory_object_write + memory_object_map + transfer, duplicate> buffer @id(3);
    } -> {
        u32 count @id(1);
        u32 next_after_uid @id(2);
    };
};

// 面向 login / su / sudo / passwd 的认证与受控会话服务（naos://system/auth）
protocol AuthService @uuid("b2d5fa21-8c30-4e9b-ad62-4f903b215c22") @revision(1) @features(0) @scope(74) @uapi_name("AUTH_SERVICE") {
    // 验证凭据并以目标用户身份及衰减后的 ServiceDirectory 视图拉起会话或单条命令
    method open_session @id(1) @max_bytes(65536) @errors(EACCES, EPERM, ENOENT, EAGAIN, EINVAL) {
        u32 flags @id(1);               // bit0=INTERACTIVE_LOGIN, bit1=SUDO_POLICY
        u32 target_name_len @id(2);
        array<u8, 64> target_name @id(3);
        u32 secret_kind @id(4);         // 0=NONE, 1=PASSWORD
        u32 secret_len @id(5);
        bytes<256> secret @id(6) @inline;
        u32 exec_path_len @id(7);       // 为 0 时使用用户默认 shell
        bytes<256> exec_path @id(8) @inline;
        u32 argv_bytes_len @id(9);      // NUL 分隔参数列表
        bytes<4096> argv_bytes @id(10) @inline;
        handle<resource, transfer, move> stdin_handle @id(11);
        handle<resource, transfer, move> stdout_handle @id(12);
        handle<resource, transfer, move> stderr_handle @id(13);
        client_end<directory, transfer, move> cwd @id(14);
    } -> {
        handle<process, process_wait + process_inspect + transfer, move> process @id(1);
        u32 uid @id(2);
        u32 gid @id(3);
    };

    // 修改密码：普通用户仅可改自己且须验旧密码；euid==0 可指定任意 target_uid
    method change_password @id(2) @errors(EACCES, EPERM, ENOENT, EINVAL) {
        u32 target_uid @id(1);
        u32 old_secret_len @id(2);
        bytes<256> old_secret @id(3) @inline;
        u32 new_secret_len @id(4);
        bytes<256> new_secret @id(5) @inline;
    } ->;

    // 纯凭据校验（供锁屏/图形解锁使用，不创建进程）
    method verify_credentials @id(3) @errors(EACCES, ENOENT, EAGAIN, EINVAL) {
        u32 name_len @id(1);
        array<u8, 64> name @id(2);
        u32 secret_kind @id(3);
        u32 secret_len @id(4);
        bytes<256> secret @id(5) @inline;
    } -> {
        u32 uid @id(1);
    };
};

// 管理员用户管理面（naos://system/auth/admin），仅在管理员视图可见
protocol AuthAdmin @uuid("c3e60b32-9d41-4fac-be73-50a14c326d33") @revision(1) @features(0) @scope(75) @uapi_name("AUTH_ADMIN") {
    method create_user @id(1) @errors(EEXIST, EINVAL, EACCES, ENOSPC) {
        UserInfo spec @id(1);
        u32 initial_secret_len @id(2);
        bytes<256> initial_secret @id(3) @inline;
    } -> {
        u32 assigned_uid @id(1);
    };
    method update_user @id(2) @errors(ENOENT, EINVAL, EACCES) {
        u32 uid @id(1);
        u32 mask @id(2);
        UserInfo spec @id(3);
    } ->;
    method delete_user @id(3) @errors(ENOENT, EBUSY, EACCES) {
        u32 uid @id(1);
    } ->;
    method set_group_membership @id(4) @errors(ENOENT, EINVAL, EACCES) {
        u32 gid @id(1);
        u32 uid @id(2);
        u8 present @id(3);
    } ->;
};
```

### 7.2 现有协议增量扩展

1. **[`idl/system/process.naidl`](../idl/system/process.naidl)**：
   - 新增 `get_credentials @id(24)`（返回 `ruid/euid/suid/rgid/egid/sgid/flags/cred_generation` 与 `vector<u32, 32> groups`）。
   - 新增 `set_credentials @id(25)`（支持 POSIX `setuid`/`seteuid`/`setresuid`/`setgid`/`setgroups` 降权与同族切换；当调用方持有 `ProcessCredAuthority` 且目标进程处于 `DEFERRED` 状态时允许设置任意凭证）。
2. **[`idl/system/fragments/metadata.naidl`](../idl/system/fragments/metadata.naidl)**：
   - `MetadataUpdate.mask` 扩展：`UID = bit 3`，`GID = bit 4`；新增字段 `u32 uid @id(7)`、`u32 gid @id(8)`。
3. **[`idl/system/directory.naidl`](../idl/system/directory.naidl)**：
   - 新增 `clone_scoped @id(20)`（入参 `u64 scope_flags`：`CONFINED | READ_ONLY | NOEXEC`，返回衰减后的 `client_end<directory>`）。
   - `Directory.open` / `stat_node` 预留高层标志位支持 `RESOLVE_BENEATH` / `RESOLVE_NO_SYMLINKS` / `RESOLVE_NO_XDEV` 与 `OPEN_EXEC` 意图位。
4. **[`idl/system/vfs.naidl`](../idl/system/vfs.naidl)**：
   - `VfsPrepareMountFlag` 新增 `NOEXEC`、`NOSUID`、`QUIET_METADATA`；扩展挂载默认属主/掩码配置（用于 `exfatd` 等无原生权限文件系统）。

---

## 8. 生态适配与系统集成

### 8.1 `mlibc` POSIX 兼容层

- **身份 syscall**：替换 [`generic.cpp`](../naos/libc/mlibc/sysdeps/naos/generic/generic.cpp#L10128-L10133) 中的硬编码 `0`，接通 `getuid` / `geteuid` / `getgid` / `getegid` / `setuid` / `seteuid` / `setreuid` / `setresuid` / `setgid` / `setegid` / `setregid` / `setresgid` / `getgroups` / `setgroups`（走 `Process.get_credentials` / `set_credentials`，可在进程内按 `cred_generation` 或调用点轻缓存）。
- **权限相关文件操作**：接通 `umask`（进程内维护并在 `open`/`mkdir`/`mkfifo` 创建时应用）、`chmod`/`fchmod`/`fchmodat`、`chown`/`fchown`/`lchown`/`fchownat`、`access`/`faccessat`。
- **用户数据库函数**：`getpwnam` / `getpwuid` / `getgrnam` / `getgrgid` 直接调用 `naos://system/user-dir`（`UserDirectory`），不依赖 `/etc/passwd` 或 `/etc/group` 文件；若早期引导阶段 `authd` 尚未启动，提供 `uid=0 -> root` 极简回退。

### 8.2 `gettyd`、`ttyd` 与登录流

- **`gettyd` 双模式**：
  - 交互模式（默认用于物理控制台 / `consoled`）：启动 `/bin/login`，由 `login` 读取用户名与密码（通过 `ttyd` 关闭回显 `ECHO`）并调用 `AuthService.open_session` 启动用户 shell；
  - 开发/自动化模式（用于 `vcon` 调试端口）：保留通过配置启用的直通/自动登录选项，确保现有 `util/vcon.py` 自动化测试零破坏。
- **`ttyd` PTY 归属与吊销**：支持由 `authd` 变更指定 PTY slave 的 `(uid, gid, mode)`，并在会话结束或断开连接时 `revoke` 该 slave endpoint。

### 8.3 跨子系统联动

- **`udsd`**：消费内核打标的 `caller_pid`/`caller_euid`/`caller_egid`，实现 POSIX `SO_PEERCRED`；Socket 路径创建与连接复用 `vfsd` 目录权限。
- **`shmd` / `fifod`**：对象记录创建者 `(uid, gid, mode)`，打开时复用 `naos-dac` 判定。
- **`Process` 信号与观测**：跨进程发送信号（`kill`）、打开 `debug_session` / `profile_session` 或修改 `nice` / `affinity` 时，除检查 capability 外，对按 PID 查找路径校验 `caller_euid == 0 || caller_euid == target.ruid || caller_euid == target.suid`。
- **`initd` 服务降权**：`initd-config` 支持为系统服务配置 `user` / `group` 与 `directory_scope`（例如 `_netd`、`_udsd`、`_consoled`），按最小权限启动守护进程。

### 8.4 原生用户态工具（Rust）

- `/bin/login`：终端登录前端（无特权，调 `AuthService.open_session`）。
- `/bin/passwd`：密码修改工具（无特权，调 `AuthService.change_password`）。
- `/bin/su` / `/bin/sudo`：切换用户与策略提权前端（无特权，调 `AuthService.open_session`）。
- `/bin/userctl`：用户/组增删改查管理工具（调 `AuthAdmin` / `UserDirectory`）。
- `/bin/id` / `/bin/whoami`：展示当前凭证与组信息（BusyBox 亦可直接通过 `mlibc` 正常运作）。

---

## 9. 关键工程风险与防偏移约束（Implementation Guardrails）

1. **严禁伪造身份**：任何服务端代码不得从请求载荷读取调用方 `uid`/`gid` 用于鉴权；必须直接从内核投递的 `na_channel_receive_frame` 提取。
2. **严禁绕过 `ServiceDirectory` 隔离**：不得给普通用户视图暴露 `AuthAdmin`、`Vfs`（带 `vfs_mount`）、`NetAdmin`、`PlatformPowerControl`、`InputAdmin` 或任何 `naos://kernel/*` 端点。
3. **防止 FAT32 根盘破坏正常启动**：在启用 `vfsd` DAC 检查时，根分区（`exfatd`）必须正确挂载默认 `uid=0, gid=0, dmask=0022, fmask=0022` 与 `QUIET_METADATA`，确保普通用户仍可读/执行 `/bin/*` 与共享库 `/lib/*` 而不可篡改系统二进制。
4. **口令内存清理**：`login` / `passwd` / `authd` 中的明文口令缓冲区在使用完毕后必须显式清零（`zeroize`），严禁写入 `_s_log` 或 `kernel_out.log`。
5. **保持两阶段验证纪律**：`naos-dac`、`authd` 核心状态机与 `vfsd` 权限逻辑必须先在 Linux 上通过 `cargo test --locked --workspace`，再构建定制 Rust 工具链进行 NaOS QEMU 启动与 `vcon` 端到端验证。
6. **不破坏 `vcon` 自动化测试**：默认测试镜像或 `vcon` 端口不得因强制登录提示阻塞 `util/vcon.py`；多用户登录验收通过独立会话或显式调用 `/bin/login` / `authd` 测试用例覆盖。

---

## 10. 测试与验收计划

### 10.1 Linux 预检单元测试（`cargo test --locked --workspace`）

- **`naos-dac` 权限矩阵测试**：覆盖 owner / primary group / supplementary group / other 优先级、root 绕过与 root 执行位要求、目录 `+x` 遍历、sticky bit 删除/重命名限制、父目录 `S_ISGID` 继承、`chmod`/`chown` 权限边界与清除 `S_ISUID`/`S_ISGID`、简化扩展授权条目优先级。
- **`authd` 核心测试**：Argon2id 哈希与验证、错误密码失败退避与锁定、用户/组 CRUD 与原子落盘、`sudo` 策略匹配、禁止普通用户修改他人密码。
- **`vfsd` 集成测试（Linux UDS + `tmpfsd` / `ramdiskd`）**：打开时权限固化（打开后 `chmod 0000` 仍可读）、`CONFINED` 目录 `..` 逃逸拦截、`READ_ONLY`/`NOEXEC` 目录拦截、`RESOLVE_BENEATH` 符号链接越界拦截、`QUIET_METADATA` 挂载兼容行为。

### 10.2 NaOS QEMU 端到端验收（`vcon` + 多用户场景）

1. **凭证与继承验收**：`id` / `whoami` / `ls -l` 正确显示用户名与组名；`fork` / `exec` 正确继承凭证；普通进程调用 `setuid(0)` 返回 `EPERM`。
2. **文件权限验收（`tmpfs` `/tmp`）**：用户 A 创建 `0600` 文件，用户 B 读/写/删除返回 `EACCES`；`/tmp`（`01777`）下用户 B 无法删除用户 A 文件；`chmod` / `chown` 行为符合 POSIX。
3. **FAT32 根盘兼容验收**：普通用户可执行 `/bin/sh`、`/bin/ls`，无法向 `/bin` 写入；`cp -p` / `tar` 在 `QUIET_METADATA` 下不因元数据不支持而异常中止。
4. **登录与提权隔离验收**：通过 `userctl` 创建普通用户并设密码；通过 `su` / `login` 切换至普通用户，验证无法 `resolve` `naos://system/platform-power`（`poweroff` 失败）与 `naos://system/auth/admin`；通过 `sudo` 验密后可执行授权命令；`passwd` 可成功改密。
5. **回归验收**：现有 `rust-smoke-suite`、`mlibc` 冒烟、BusyBox 常用命令与 `vcon` 自动化脚本全部通过。

---

## 11. 分期交付路线与已锁定技术决策

### 11.1 分期交付路线

| 里程碑 | 交付内容 | 退出标准 |
| :--- | :--- | :--- |
| **M1：内核凭证与 IPC 打标** | 内核 `ProcessCredentials`、`ProcessCredAuthority`、`na_channel_receive_frame` 身份打标、`Process` 凭证协议、`mlibc` `get*/set*uid/gid/groups` 接通 | 系统正常启动，所有现有测试 100% 通过；新增加降权/凭证继承冒烟通过 |
| **M2：`vfsd` DAC 与文件系统权限** | `naos-dac` crate、`MetadataUpdate` 扩展 `uid/gid`、`vfsd` 统一判定、`tmpfsd` 完整元数据、`exfatd` 默认权限 + `QUIET_METADATA`、`Directory.clone_scoped` 与 `File` `EXEC` 闭环 | Linux 全量 DAC 单测通过；QEMU 下 `tmpfs` 完整 POSIX 权限与 FAT32 兼容验收通过 |
| **M3：`authd` 与多用户登录** | `auth.naidl`、`authd` 服务（Argon2id + 私有存储 + `ServiceDirectory.derive_view`）、`mlibc` `getpw*/getgr*` 直连 `UserDirectory`、`/bin/login`/`passwd`/`su`/`sudo`/`userctl`、`gettyd`/`ttyd` 接入与 PTY `revoke` | 可创建普通用户、验密登录、改密；普通用户无法访问高危管理服务 |
| **M4：全系统权限收口** | `udsd` `SO_PEERCRED`、`shmd`/`fifod` 接入 `naos-dac`、`Process` 信号/调试/调度权限收口、`initd` 支持守护进程降权与目录封顶 | 跨子系统权限回归通过，核心守护进程按最小权限运行 |

### 11.2 已锁定技术决策

1. **架构裁剪**：不引入 `logind`，仅新增极简常驻服务 `authd`（Seat/VT 归 `inputd`，电源归 `platformd`，PTY 归 `ttyd`/`gettyd`）。
2. **密码与账户存储**：不引入 `/etc/passwd`、`/etc/group`、`/etc/shadow`、`crypt(3)` 与 PAM；由 `authd` 私有维护结构化存储 + Argon2id + `EntropySource`，`mlibc` 的 `getpw*`/`getgr*` 直接查询 `UserDirectory` NaoIDL 接口。
3. **提权模型**：不支持传统隐式 `setuid-root` 二进制提权；统一由无特权前端通过 `naos://system/auth` 请求 `authd` 代办。
4. **服务隔离方式**：直接复用内核既有 `ServiceDirectory.derive_view`，由 `authd` 按角色派生衰减后的服务视图注入用户会话。
5. **FAT32 根盘过渡策略**：采用挂载参数合成默认 `uid`/`gid`/`fmask`/`dmask` + 默认 `QUIET_METADATA` 兼容模式，不在 FAT32 上写私有隐藏元数据文件。
