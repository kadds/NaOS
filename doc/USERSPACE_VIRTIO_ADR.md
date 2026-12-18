# ADR：NaOS 用户态 VirtIO 驱动与 P0 交付

- 状态：Accepted（P0 已实施并验收）
- 日期：2026-12-17
- 负责人：NaOS kernel / userland 维护者
- 关联：[总体架构](ARCHITECTURE.md)、[P0 验证记录](USERSPACE_VIRTIO_VALIDATION.md)
- 本文基线：NaOS x86-64 用户态 VirtIO 驱动 P0；设备验收证据以验证记录为准。

## 0. 决策结论

1. blk、rng、net、console 和 input 使用同一套固定版本的 `virtio-drivers` VirtQueue；NaOS 所需的
   非阻塞提交、预映射 DMA 和完成项校验维护在该上游源码补丁中。删除手写 split queue，不保留运行时
   后端切换或第二套 ring 实现。
2. I/O 由异步服务接口提交。每个 PCI function 由独立驱动进程管理；队列状态由单一任务拥有，任务等待
   请求、中断、DMA fault 和期限。取消只结束调用方等待，不提前释放已交给设备的资源。
3. PCI、DMA domain、中断和 BAR 权限仍由内核提供并经 `pcied` 按 function 授权。客户端只取得经协议
   与代际校验的受限 endpoint，不获得 PCI、IRQ、DMA 或私有目录权限。
4. 根盘 blk 是正常启动的必需设备；rng、net、console、input 为可选服务。可选设备缺失或启动失败不能
   阻止根盘启动；驱动退出时撤销其服务登记并使旧 endpoint 失效。
5. P0 交付上述五类设备和共享基础能力。新的 VirtIO 设备类别须另行确定消费者、服务合同、权限和测试
   拓扑，不由本 ADR 预留 binding、IDL、启动项或枚举值。

## 1. 背景与决策范围

当前生产环境由 [virtioblkd](../naos/src/usr/rust/pcied/src/virtio_blk.rs) 使用手写 split queue 提供根盘。
需要在保持现有根盘启动的同时，让获授权的客户端能收发网络帧、读写控制台、订阅键盘事件和读取熵。
各设备独立授权；非根盘驱动故障不能中断其他设备服务。启动边界见[总体架构](ARCHITECTURE.md)。

本 ADR 采纳的 P0 包含共享基础能力和 blk、net、console、input、rng 五类驱动。五类功能均需验收；正常启动
只要求根盘 blk。其他设备允许缺席，缺席或初始化失败时系统仍须挂载根盘并进入 shell。

| 期次 | 范围 | 交付边界 |
| --- | --- | --- |
| P0 · 已采纳 | 共享异步框架、根盘 blk 迁移、net、console、input、rng | 本 ADR 的服务边界和故障隔离决策；验收结果见验证记录 |
| 后续议题 | vsock、fs、snd、GPU 2D、virtio-iommu、Venus | 不属于本 ADR；需各自确定使用方、服务合同、信任边界和验证方式 |

P0 沿用现有内核 IOMMU 后端，不依赖 virtio-iommu。后续议题不因本 ADR 获得 binding、IDL、预留枚举、
启动项或测试依赖。

### 1.1 共享异步 I/O 决策

服务层用 `async` 接口等待结果，设备任务通过 Tokio 同时等待新请求、MSI-X、DMA fault 和期限。VirtQueue
提交、通知及取出完成项均为同步、非阻塞操作：提交返回 token，任务在设备完成后按 token 唤醒调用方。
DMA 映射和撤销在队列提交路径之外异步执行，不另设阻塞 I/O 路径。

采用 [rcore-os/virtio-drivers 0.13.0](https://docs.rs/crate/virtio-drivers/0.13.0) 作为 guest 侧实现，固定
上游源码及补丁版本。五类驱动共用其中的 VirtQueue 和设备协议模块；NaOS 所需的非阻塞入口和校验直接在
该源码树中实现。blk 迁移删除手写 `virtio_queue.rs`、`SplitQueueLayout`、描述符拼链、索引推进及回收逻辑。
不保留旧后端、运行时切换或第二套 ring 测试实现；回退按整套迁移处理。

NaOS 负责经授权的 PCI 访问、DMA 映射、异步唤醒和服务语义。一个 PCI function 对应一个隔离的驱动进程。
共享驱动代码编入对应可执行文件；设备数据收发和完成处理不经 `pcied` 转发。P0 限定 x86-64、modern PCI、
split ring 和现有 IOMMU 后端。

## 2. P0 服务边界

下表定义 P0 的设备行为。ID 为 [VirtIO device ID](https://raw.githubusercontent.com/torvalds/linux/master/include/uapi/linux/virtio_ids.h)，
与 PCI device ID 分开。模块覆盖按 [0.13.0 发布清单](https://docs.rs/crate/virtio-drivers/0.13.0) 和源码核对。
已有 IDL 服务保持兼容；新增服务使用受限的类型化接口。

| 设备 · ID | 队列与上游复用 | 采用的服务行为 |
| --- | --- | --- |
| blk · 2 | requestq 0，复用 `device::blk` | 提供 BlockDeviceFactory、LBA lease、readv、只读、flush、FUA 和统计。批量读、写与 flush 必须验证状态和长度；根盘跨启动持久。 |
| rng · 4 | requestq 0，复用 `device::rng` 的协议编码 | 只提交可写段，支持短完成、限流和取消。作为带来源标识的熵输入；校验返回长度，异常长度终止请求。 |
| net · 1 | RX 0、TX 1，复用 [VirtIONetRaw](https://docs.rs/virtio-drivers/0.13.0/virtio_drivers/device/net/struct.VirtIONetRaw.html) 的分步收发和头部处理 | 提供二层帧接口，RX 补充、TX 回收、校验包长。关闭 MQ、合并接收和 offload；协议栈独立。 |
| console · 3 | port 0 的 RX 0、TX 1，复用 `device::console` 的协议处理 | 通过双向 Stream 提供单端口字节流，按接收缓冲容量施加背压；保留现有启动串口。 |
| input · 18 | eventq 0、statusq 1，复用 `device::input` 查询及事件类型 | 支持键盘，将按下、重复、释放和修饰键翻译为 [InputEventSource](../idl/system/input_event_source.naidl) 事件。 |

P0 的 net 交付二层帧收发，console 交付单端口字节流，input 交付键盘事件，rng 交付原始熵输入。
完整 TCP/IP 栈、多端口 console、鼠标和触摸、系统随机数生成器不属于 P0。

## 3. 实施约束与验收标准

以下约束定义 P0 的实现及验收边界；当前结果见[P0 验证记录](USERSPACE_VIRTIO_VALIDATION.md)。

1. **共享基础能力。** 固定上游源码，覆盖 PCI、DMA、异步会话与驱动授权。队列回归必须包含逆序完成与异常 ID 探针，非法高位 id 必须被拒绝。
   加入 16 位索引回绕、未知或重复链头、used 超量、长度越界、方向错误、池满、映射中途失败和取消后迟到完成。
   测试使用非恒等 IOVA，确保没有 CPU 地址落入描述符。
2. **根盘驱动。** `virtioblkd` 使用共享队列实现并删除旧队列路径。外部仍只接收一个并发 RPC，内部一次批读最多
   `min(16, N / 3)` 个三段请求，读池总上限 512 KiB，每段最多 128 个 512 B 扇区。
   保留 4 到 256 的 2 次幂深度选择，64 项足以容纳 16 条链。读成功校验数据长度加一个状态字节，
   写与 flush 校验一个状态字节。FUA 在写完成后再提交 flush，两个阶段都成功才回复。
   保留 10 秒块请求超时和故障注入，核对错误回复、IRQ 释放及 catalog 撤销。
3. **rng 和 net。** rng 验证无设备配置和短完成，net 验证同一 function 的两条队列共享中断、持续 RX 与有界 TX。
   分别通过受限服务端点验证数据交付，并覆盖客户端取消和队列耗尽后的恢复。
4. **console 和 input。** 宿主与 guest 双向传输已知字节序列，验证慢读者下的背压和恢复。
   注入键盘按下、重复、释放和组合键，校验订阅者收到的事件序列，确认空闲等待期间不会丢失首次输入。
5. **五类设备同机验收。** 在同一 Q35 配置下从 blk 挂载根盘，并发执行读盘、帧收发、字符回环、键盘事件订阅和熵读取。
   逐类验证非根盘驱动异常退出后登记撤销、旧端点失效，其余驱动继续服务。另测仅有根盘的正常启动。
   五类设备各自通过第 2 节的服务边界验收且同机测试通过后，P0 才完成。

每个新增 PCI 设备都要准备匹配 BAR 布局的固件证明、镜像打包、私有授权、退出撤销和负向测试。
仅增加 QEMU 设备参数不足以获得 BAR 权限。五类驱动都必须通过同一套 VirtQueue 与异步会话完成 I/O。

### 3.1 验证要求

Rust 工作区回归使用 `cargo test --locked --workspace`；通过后使用仓库固定的 NaOS Rust fork 构建完整默认目标。
按 [现有 CTest 注册条件](../tests/CMakeLists.txt) 分别执行常规和故障构建的
`q35_virtio_block_msix_io_boot` 与 `q35_virtio_block_terminal_dma_fault_boot`。
使用 [专用 smoke wrapper](../tests/virtio_block_boot_smoke.py) 经 `util/run.py` 后台启动 QEMU，
检查各构建目录的 `kernel_out.log`、中断重映射记录和持久化结果。另测普通 BIOS / UEFI 根盘启动。
测试写入仅限显式测试介质或 opt-in 持久化标记，正常启动不格式化磁盘。测试入口放在 opt-in `/etc/init.sh`，
诊断同时写 native log 和 stdout。

### 3.2 验收证据与状态

P0.1 至 P0.5 的构建配置、测试命令、结果、QEMU 配置、串口日志和客户端断言均记录在
[验证文档](USERSPACE_VIRTIO_VALIDATION.md)。模拟测试和设备测试分别记录。该记录显示五类设备及同机、故障隔离验收均通过。

以下附录记录技术依据和采纳的实现决策；服务范围以第 1 至 2 节为准。

## 4. 影响与取舍

- 所有设备共享一套队列所有权和完成校验逻辑，减少 NaOS 自行维护的 ring 代码；代价是升级上游时须重放并审查
  NaOS 补丁，且上游 crate 需要保持固定版本。
- 每 function 独立进程和 DMA domain 限制故障与设备权限范围；代价是每类设备都要有明确的私有授权、服务合同和
  生命周期清理逻辑。
- 使用 split ring、单路设备中断和有限 feature 集合，保持现有 x86-64/IOMMU 适配边界；packed ring、间接描述符、
  EVENT_IDX、IN_ORDER、多队列和 virtio-iommu 不在本次支持范围内。
- 不采用手写队列或阻塞式 HAL 等待路径，避免重复的描述符所有权实现及不可控的阻塞；不向驱动授予通用 PCI 或物理
  地址访问权，所有设备资源仍须经 capability 授权。

## 附录 A · 上游实现与补丁决策

以 MIT 许可的 [0.13.0 发布源码](https://github.com/rcore-os/virtio-drivers/tree/c5d3ea74d5896036c4760d6199c1a1cc1257b659) 为基线，
workspace 统一依赖并锁定带补丁源码；关闭默认 feature，启用 `alloc`。源码与许可证位于
`naos/third_party/virtio-drivers`，由根 Cargo manifest 和锁文件选定，并纳入 CMake Rust 输入指纹。
升级时先运行上游测试，再运行 NaOS 回归。[virtio-queue 的 QueueT](https://docs.rs/virtio-queue/latest/virtio_queue/trait.QueueT.html)
用于宿主模拟设备消费可用链及写入 used 项。

| 已核对的上游行为 | 接入决策 |
| --- | --- |
| [VirtQueue](https://docs.rs/virtio-drivers/0.13.0/src/virtio_drivers/queue.rs.html) 已有分离的 modern DMA 区、描述符影子表、空闲链、发布屏障、token 和通知抑制 | 直接复用。队列深度是 const generic，按设备上限和页预算分派到有限的 2 次幂实例。 |
| [Hal](https://docs.rs/virtio-drivers/0.13.0/virtio_drivers/trait.Hal.html) 是静态同步接口，`share` 仅返回地址，`Dma::drop` 同步释放 | 提供预映射内存入口。所有可能失败的映射在提交前异步完成，禁止在 HAL 中嵌套 Tokio、等待 RPC 或把 VA 当作 IOVA。 |
| [Transport](https://docs.rs/virtio-drivers/0.13.0/virtio_drivers/transport/trait.Transport.html) 的 `queue_set`、`notify` 无错误返回，内置 PCI 实现使用 `PciRoot` | 分离队列构造与硬件启用。保留 NaOS 受限 PCI 操作和错误返回，驱动进程不取得 ECAM、裸物理地址或通用 PCI 写权限。 |
| [VirtIOBlk](https://docs.rs/virtio-drivers/0.13.0/src/virtio_drivers/device/blk.rs.html) 固定 16 项，支持非阻塞读写，flush 为同步路径，支持掩码未选 `ACCESS_PLATFORM` | 复用请求、响应和操作编码。补充可配置深度、外部协商结果、非阻塞 flush 和批量提交后统一通知。 |
| `peek_used` 与 `pop_used` 将设备的 32 位 id 收窄到 16 位 | 在 crate 内先校验完整 id、pending 数和长度，再回收。外层不读 ring，也不依赖截断后的 token 检测错误。 |

**验证记录。** 在独立临时目录用发布包运行 `cargo test --locked --lib --no-default-features --features alloc`，54 项通过。
另外用上游 FakeHal 和模拟 modern transport 做了两项探针，关闭 indirect 和 EVENT_IDX。
64 项队列提交 16 条三段链后剩 16 项，按相反顺序完成后恢复 64 项。
向只有 token 0 在途的队列写入 `used.id = 0x0001_0000`，原版 `peek_used` 返回 0，`pop_used(0, …)` 成功。
后者是需要修正的行为。探针只覆盖宿主上的队列语义，未覆盖真实 DMA 或 NaOS 启动。

### A.1 上游补丁决策

补丁保留上游调用方并覆盖以下三类能力：

1. **预映射内存。** `queue::mapped::MappedQueue` 使用外部已清零、对齐且方向正确的 ring 内存，并提供队列布局需求。
   ring 映射由 session 持有，直至队列静止。mapped submit 与上游队列共用描述符、索引、屏障和回收规则；
   外部映射所有者负责释放 ring 内存。
2. **校验完成项。** crate 一次读取 used 项快照。先以 16 位回绕差检查新增完成数不超过未完成链数，
   再检查原始 `u32 id < N`、该 id 是活动链头、`len` 不超过所有可写段总长。
   交给设备模块验证精确长度和状态后才提交回收。检查和回收使用同一快照，防止二次读取设备字段。
   异常返回可匹配错误，保留资源直至停机。禁止从设备提供的 next 指针重建所有权。
3. **设备模块。** 各设备模块以 submit / complete 形式提供非阻塞请求路径，沿用其协议编码和完成解码。
   等待、中断确认及期限处理位于 crate 外；NaOS 不调用会自旋等待的 `add_notify_wait_pop`，也不走 PCI
   transport 析构中的无限等待路径。

## 附录 B · NaOS 适配层决策

```mermaid
flowchart TD
    platformd -->|设备资源证明| pcied
    pcied -->|私有 ServiceDirectory 和单个 function 授权| provider
    client[客户端] <-->|类型化服务| provider
    subgraph child["每个 PCI function 一个驱动进程"]
        provider["virtioblkd / virtionetd / …"]
        provider --> device["virtio-drivers · 设备协议"]
        device --> queue["virtio-drivers · VirtQueue"]
        provider --> session["virtio_session · PCI、DMA、中断与生命周期"]
        session -->|预映射内存和完成调度| queue
    end
    session --> kernel["PciFunction / PciDmaDomain / InterruptSource / PciDmaFaultSource"]
```

共享适配实现位于 `pcied` Rust crate 的 `virtio_session`, `virtio_pool`, `virtio_pci`,
`virtio_dma` 和 `virtio_transport` 模块，并由设备驱动二进制共同使用。该边界复用 servicekit 与
naos-idl，不引入独立的 `naos-virtio` 包。根盘服务继续使用 `virtioblkd`、既有 boot token、URI 和 IDL；
各可选设备由独立 driver binary 运行。

| 模块 | 来源和职责 |
| --- | --- |
| PCI transport | [virtio_pci.rs](../naos/src/usr/rust/pcied/src/virtio_pci.rs) 与 [virtio_transport.rs](../naos/src/usr/rust/pcied/src/virtio_transport.rs) 负责有界 capability 扫描、已授权 BAR 映射、volatile 访问、设备状态和每队列 notify 地址；采用上游常量与配置类型。 |
| DMA | [virtio_dma.rs](../naos/src/usr/rust/pcied/src/virtio_dma.rs) 负责 domain 所有权、按页 map/unmap 与部分失败回滚；按方向管理 IOVA 区间和配额。 |
| session / pool | [virtio_session.rs](../naos/src/usr/rust/pcied/src/virtio_session.rs) 与 [virtio_pool.rs](../naos/src/usr/rust/pcied/src/virtio_pool.rs) 负责初始化、单写者提交、中断与 fault 等待、期限、错误归并、异步关停及在途租约。ring 状态留在 `virtio-drivers`。 |
| 各 provider | 验证调用权限、参数和业务状态，处理协议完成与客户端背压；VirtIO 协议实现优先复用上游对应模块。 |

### B.1 发现、授权和启动

- [service.rs](../naos/src/usr/rust/pcied/src/service.rs) 使用静态 binding，逐项指定 PCI ID、镜像来源、允许的 BAR 用途、
  功能权限、私有 listener 合同和发布策略。[driver_binding.rs](../naos/src/usr/rust/pcied/src/driver_binding.rs)
  拒绝歧义 binding，并按 deferred prepare → grant → start 管理启动。支持的 blk ID `1af4:1001`、`1af4:1042`
  必须暴露 modern capability；未知设备保持未绑定。
- `pcied` 预解析并计算最小 BAR mask。child 通过私有目录解析 `naos://service/pci/function`，
  再核对身份、代际、capability 范围与权限。MSI-X table/PBA 归内核。common、notify 必需，device config 按类型校验，
  RNG 允许缺失或零长的 device config，绝不映射空区域。块设备要求能读取完整 capacity。共享内存 capability 单独授权。
- 根盘继续由 `pdrv-vblk` 早期装载。其余四类驱动沿用按镜像分组的启动模块机制，按配置打包，在根盘发布后独立启动。
  不能从尚未挂载的根盘读取根盘驱动。各类驱动独立处理准备失败，避免非根盘设备影响根盘启动。
- 每个 child 只在私有目录发布约定服务。管理端验证协议 UUID、scope、revision、features、rights 和设备代际后转交收窄的 endpoint。
  保留 block catalog，其他类按消费者需要定义类型化接口。退出撤销登记，旧代际请求失败。客户端不获得 PCI、IRQ、DMA 或私有目录权限。

### B.2 初始化与运行

遵循 [VIRTIO 1.4 的设备初始化与 PCI transport 规则](https://docs.oasis-open.org/virtio/virtio/v1.4/cs01/virtio-v1.4-cs01.html)。

1. 限时 reset 并等待状态归零，置 ACKNOWLEDGE、DRIVER。读取 offered，要求 `VERSION_1 | ACCESS_PLATFORM`，
   按模块选择可选位，保留现有 x86-64 对 `ORDER_PLATFORM` 的处理并验证屏障。写入后检查 FEATURES_OK 回读。
   首版关闭 packed、indirect、EVENT_IDX、IN_ORDER 和 NOTIFICATION_DATA。配置快照跨 `config_generation` 变化时有界重试。
2. 创建独立 domain 和 fault source，取得 [PciFunction](../idl/system/pci_function.naidl) 当前提供的单路中断。
   注册 servicekit readiness。为每条队列分别选择编号、读取上限、分配内存，设置地址和 MSI-X table entry 0，校验回读后启用。
   每队列缓存检查过乘法、对齐和 BAR 边界的 notify 偏移。需要配置变化的设备将 config vector 也指向 0，唤醒时复查配置。
3. 准备好接收缓冲，绑定 InterruptSource，开启 bus mastering，置 DRIVER_OK 并检查状态，再通知预填队列和发布服务。
   不让上游构造函数提前置 DRIVER_OK。post-RX 的设备在空闲时也持续监听 IRQ 和 fault。
4. 每个 function 一个 Tokio 任务独占队列和传输寄存器。请求通过有界通道到达，按批提交，每批每队列最多一次 kick。
   唤醒后检查故障及代际，轮转排空共享 vector 下的队列，按 [InterruptSource](../idl/system/interrupt_source.naidl) 的 sequence 确认，
   睡眠前再次检查 used 和 pending。达到处理预算则主动重新调度，避免 RX 流量饿死 TX 或控制队列。使用 Tokio 的通用 readiness。
5. 请求取消只撤销等待者。已发布的链由任务持有至完成或设备静止。超时、DMA fault、非法完成或 NEEDS_RESET
   均停止接单，失败回复在途请求，置 FAILED、关闭 BME、限时 reset、注销并释放 IRQ，按内核静止保证回收映射并关闭 domain。
   若静止或 unmap 结果不确定，禁止回用页与 IOVA，交由内核关闭或隔离 domain。初始化中途失败也执行相应清理。
   终止故障使 child 非零退出，触发 catalog 撤销。首版不自动重试写请求。

### B.3 缓冲区所有权和容量

```text
空闲 → 预留并填充 → 发布给设备 → 校验完成 → 交付或丢弃 → 空闲
                         └── 终止故障 → 静止确认或隔离
```

- `DmaPool` 异步准备服务端自有 MemoryObject，映射、触页，按 [PciDmaDomain](../idl/system/pci_dma_domain.naidl) 逐页授权。
  提交时只移动不可复制的租约，检查所属 domain、区间、方向、对齐及总长度。descriptor/avail 和 TX 供设备读，
  used ring 沿用现有设备读写权限，RX 和状态供设备写。客户端对象直接映射复制，不通过 IPC 填充，也不默认授权设备访问客户端页。
- 提交前预留上下文和全批容量。队列满或池耗尽时，设备任务暂停取新请求，继续处理完成、故障和超时。
  上游调用方异步等待有界通道容量。发布后到记录 token 之间无 await。
  以 `(session_generation, queue_id, head)` 关联请求和租约。禁止在途缓冲创建 CPU 可访问切片。只交付校验后的有效字节。
  代际用于隔离旧会话，设备不会回传本地代际，复位后必须确认旧 DMA 已停止。
- 当前 [每个 domain 最多 240 条映射](../naos/includes/kernel/pci/dma_mapping_ledger.hpp)。按 4 KiB 一页，
  blk 深度 256 时 descriptor/avail 占 2 页、used 1 页、header/status 各 1 页、读池 128 页、写池 16 页，共 **149 页**。
  其他四类驱动分别计入各自 domain 的页预算，初始化时检查 ring 与收发池总页数，超限时缩小队列或拒绝启动该实例。
