# ADR：由 initd 监督服务、由 vfsd 准备受限启动策略

- 状态：Accepted
- 日期：2026-12-06
- 负责人：NaOS kernel / userland 维护者
- 适用范围：NaOS x86-64 启动配置、early service、磁盘根交接、system service 与交互会话
- 相关文档：[根盘启动 ADR](INITRAMFS_BOOT_ADR.md)、[总体架构](ARCHITECTURE.md)、[用户态文件系统 ADR](USERSPACE_FILESYSTEM_ADR.md)、[动态链接器 ADR](USERSPACE_DYNAMIC_LINKER_ADR.md)

## 1. 背景

系统需要在挂载磁盘根之前启动平台、PCI 和根文件系统服务，并在挂载后启动 `initd`、终端、控制台和交互 shell。启动配置还需要描述服务依赖、就绪条件、重启策略及各服务能访问和发布的 URI。

这些职责跨越不同的信任边界：`vfsd` 持有挂载后的文件系统和启动策略准备权限；内核负责受限映像、Process 与 capability 的校验；`initd` 需要监督进程、处理依赖变化并管理终端会话。让其中任一组件同时拥有任意映像启动权和全部生命周期策略，会扩大其权限或混合不相关的职责。

旧的根盘启动 ADR 已决定由 `vfsd` 在真实根挂载后启动磁盘上的 `/bin/sys/initd`，并将启动管理契约留待独立决策。本 ADR 记录该契约的最终边界。

## 2. 决策

### 2.1 配置与启动阶段

启动配置是一份版本化 TOML，通过 Multiboot `configset` 模块交付。内核验证模块的数量、长度和物理范围，将只读 backing 作为 `naos://service/boot/configset` 暴露给受限的启动管理视图；普通进程不能从全局目录取得该对象。`vfsd` 与 `initd` 读取同一对象并记录摘要，便于确认生效配置一致。

内核启动 `vfsd` 后，由 `vfsd` 按 early 依赖准备 `platformd`、`pcied` 和根文件系统 worker。根文件系统 worker 只有在真实根卷挂载并绑定成功后才算就绪。根挂载失败或必需 early 服务失败时，不启动磁盘 `initd`，也不格式化或修复介质。该阶段沿用[根盘启动 ADR](INITRAMFS_BOOT_ADR.md) 确定的模块和磁盘布局。

### 2.2 启动策略与 Process 所有权

采用单一 `services.toml` 描述服务、依赖、发布项、就绪 URI、namespace grants、重启规则与 session 配置。打包端和启动端都校验配置；未知字段、重复标识、无效依赖图、协议不匹配或超出资源上限均拒绝。

`vfsd` 是策略准备者和受限启动代理：

- 在真实系统根中打开 system ELF，验证并物化密封映像；固定每个 profile 的 argv/env、root/cwd、stdio、依赖和 URI 权限。
- 通过内核 `BootLaunchControl` 提交 early/system profiles。内核把 system profile 集合原子绑定到本次 `initd` Process，并核对调用者实例和 profile 授权。
- 通过 `ManagedServiceLauncher` 为获准的 profile 准备 deferred Process，并把 Process handle 交给 `initd`。准备过程检查依赖对应的 publication ID，避免依赖在检查和启动之间被替换。

`initd` 是最终启动者和生命周期监督者。它自己调用 `Process.start`，观察 Process 与 ServiceDirectory 的事件，按依赖图调度服务，执行停止、终止、回收和重启策略，并管理 ttyd、console frontend、shell 与可选 hook 的会话顺序。因而，vfsd 不替 initd 运行常规服务，也不拥有常规服务的监督循环；vfsd 提供的是受策略约束的准备能力。

内核保留最后的强制执行边界：profile 绑定映像身份和授权；准备及 `Process.start` 校验依赖发布仍然有效；子进程只能取得 profile 指定的 directory view、bootstrap 和 stdio。绑定到单个受管 daemon 的权限不能通过 fork 或跨映像 exec 扩散。服务需要内核资源时，通过明确发布的 URI 取得，不为单个服务增加 bootstrap 特例。

### 2.3 依赖就绪与生命周期

依赖由精确 URI 和协议身份描述。就绪必须由本次服务 Process 实例发布匹配类型和协议的 endpoint；initd 根据 publication ID、owner PID 和 Process instance 核对发布归属。观察与预期 ID 连接共同避免查询/订阅竞态和通知后重绑竞态。URI 本身只是 locator，ServiceDirectory view 和返回的 capability 才决定权限。

进程退出、依赖撤销或 publication ID 变化时，initd 先按反向依赖顺序停止依赖者，再关闭旧绑定。重启只在旧实例已终止并回收后发生；退避时间在服务稳定运行到配置时长后复位。每次准备和启动使用一个绝对 deadline，超时不能遗留仍运行但已失去监督的实例。

### 2.4 交互会话和可选 hook

`initd` 建立自己的 terminal session。ttyd 发布 terminal manager 并就绪后，initd 通过受限代理取得 console slave 和作业控制 capability，为 shell 准备 deferred Process，设置进程组及前台 terminal，然后调用 `Process.start`。shell 与 hook 只取得配置授权的 namespace；普通 terminal client 不获得 console master 权限。

`/etc/init.sh` 是可选 hook：仅在脚本和 `/bin/sh` 都可用时最多执行一次；缺少任一项、hook profile 无法安全准备或脚本失败，不应使必需 system service 策略或正常启动失败。hook 完成、失败或超时后继续 shell 监督。hook 和测试 smoke 不进入正常 init 启动路径；测试只由显式提供的 opt-in 脚本触发。

### 2.5 权限边界

`vfsd` 因早期启动和策略提交而保有相应的启动管理权限；该权限只面向已准入的模块与配置，不成为通用任意映像 spawn 接口。`initd` 只取得观察依赖、读取 configset、调用受限 launcher 以及监督已准备 Process 所需的能力。每个受管服务的 namespace 是独立、精确且受 profile 限制的视图；shell/hook 也使用各自的有限授权。

early service 的 ServiceDirectory grants 由 `services.toml` 对应服务的 `namespace` 和 `provides` 声明；受管 early service 是否可调用 `process_spawn` 也由该服务的 `allow_process_spawn` 明确配置。内核只用 early role 绑定已准入的启动映像及一次性启动槽，不按服务名选择权限。`vfsd` 起步时只拿到读取 configset 和解析 `BootLaunchControl` 的最小引导视图；校验配置后，内核依据 `[boot.namespace]` 建立它的正式目录视图，再按各 early service 的声明准备独立视图。派生视图只能收窄已有 typed grants。

## 3. 考虑过的方案

- **由 initd 直接加载任意路径并获得通用启动管理权。** 拒绝。initd 的策略执行职责不需要任意文件、设备 capability 或全局目录管理权；这会让其成为更宽的权限来源，也绕开内核按映像绑定权限的检查。
- **由 vfsd 负责启动、就绪和监督所有服务。** 拒绝。vfsd 确实掌握磁盘映像和 early 启动权限，但把依赖图、重启退避、进程组和会话生命周期放进文件系统服务，会混合 VFS 与 supervisor 的职责，并使文件系统故障处理和服务管理互相耦合。
- **由内核实现完整 service manager。** 拒绝。内核只执行映像、身份、capability 与事务边界；配置解析、依赖调度、重启和 session policy 留在用户态，避免把策略语言和恢复策略固化进内核。
- **引入独立的启动 broker / service manager。** 暂不采用。现有 `vfsd` 已持有文件准备所需的根路由和内核启动管理视图；当前用精确 profile 和 `ManagedServiceLauncher` 将授权范围限制到 initd。若以后拆分，应移交 profile-bound 的窄 capability，而不是通用 spawn 权限。

## 4. 后果

该边界让 `initd` 能完整监督其启动的进程和终端会话，同时不能自行选择未批准的映像或扩大服务权限。vfsd 负责它能验证的真实文件、启动 profile 和 early 依赖；内核对映像、调用者、profile、发布身份及 capability 做强制校验。

代价是启动需要 configset、profile 提交、受限 launcher 和 publication identity 等额外协议。vfsd 仍处在启动信任链中，且 launcher 的可用性影响 system profile 准备；initd 则必须在请求失败、超时、依赖换代和结果丢失时正确回收 deferred Process。此设计不承诺孤儿接管、自动 initd 重启或有序关机，这些属于后续生命周期决策。

Linux/std 轨道用于验证共享配置、协议、监督状态机和进程边界，不等同于 NaOS capability 安全边界。Linux UDS 适配器接受规范的 `service` 与 `system` URI，并在本地 socket 树中隔离映射两个 namespace；本地路径不属于 URI 协议或能力身份。

## 5. 验证范围

实现与验收按以下边界验证；本节描述验证面，不代表所有后续测试已通过：

- 全量 Debug/Release 构建、Rust workspace 测试和主机协议/配置测试。
- BIOS 磁盘、ISO 与 UEFI 启动到交互 shell；根盘失败路径不得修改介质。
- capability 负向测试：未授权目录不能取得启动管理权；服务不能领取其他 profile、偷换映像或通过 fork/exec 扩散绑定权限。
- ServiceDirectory 查询/订阅、发布替换、owner 退出、取消、deadline、配额释放及 `ESTALE` 路径；Process 启动失败、终止和回收后才允许重试。
- 可控时钟覆盖 restart/backoff、稳定期复位和依赖换代；QEMU 会话覆盖 stdio、前台作业、hook 跳过/失败/超时及图形 console 降级。

代码入口：[配置解析器](../naos/src/usr/rust/initd-config/src/lib.rs)、[initd supervisor](../naos/src/usr/rust/initd/src/supervisor.rs)、[vfsd profile 与 launcher](../naos/src/usr/rust/vfsd/src/managed.rs)、[ManagedServiceLauncher IDL](../idl/system/managed_service_launcher.naidl)、[BootLaunchControl IDL](../idl/system/boot_launch_control.naidl)。
