# NaOS 用户态 NVMe 存储驱动与通用 PCI Class 绑定底座 PRD

## 1. 背景与目标

NaOS 目前已经具备完整的用户态 PCIe 与存储服务体系：

- **用户态 PCIe 拓扑与安全授权**：`platformd` 负责解析 ACPI 拓扑与 `_CRS` 窗口并签发设备资源证明，`pcied`（[naos/src/usr/rust/pcied](file:///home/fox/code/naos/naos/src/usr/rust/pcied)）枚举 PCIe 设备，通过 [PciFunction](file:///home/fox/code/naos/idl/system/pci_function.naidl) 的 `grant_driver` 向独立驱动进程授予受限的私有 `ServiceDirectory`（仅包含配置空间只读访问、IOMMU DMA Domain、MSI/MSI-X `InterruptSource` 与按 `bar_mask` 裁剪的 BAR 映射权限）。
- **统一块设备契约与文件系统栈**：`pcied` 通过 [BlockFactoryCatalog](file:///home/fox/code/naos/naos/src/usr/rust/pcied/src/block_catalog.rs) 聚合块驱动并发布 `naos://service/pci/block-device-factory`；上层 `ext4d`、`exfatd` 与 `vfsd` 均通过 `BlockDevice` / `BlockDeviceFactory` 消费块存储，数据面采用用户态映射的 `MemoryObject`。
- **当前缺口**：
  1. `pcied` 当前的 [DriverCompatibleId](file:///home/fox/code/naos/naos/src/usr/rust/pcied/src/driver_binding.rs#L9-L13) 仅支持精确 `(vendor_id, device_id)` 匹配，无法按标准 PCI Class Code 绑定通用硬件类驱动（如 NVMe、AHCI、xHCI）。
  2. 存储驱动目前仅有 `virtioblkd`（VirtIO-Blk），缺少标准 PCIe 实机存储驱动（NVMe / AHCI），无法在非 VirtIO 环境或真实 x86-64 物理机上挂载或启动根文件系统。

### 与现有文档的边界划分

- **PCIe / ACPI / IOMMU 安全边界与授权模型**：由 [`USERSPACE_ACPI_PCI_ADR.md`](USERSPACE_ACPI_PCI_ADR.md) 定义，本 PRD 严格复用其 `PciFunction` / `PciDmaDomain` / `InterruptSource` 契约，不破坏 fail-closed 原则。
- **块设备与 VFS 协议契约**：由 [`VFS_BLOCK_DEVICE_ADR.md`](VFS_BLOCK_DEVICE_ADR.md) 与 [`USERSPACE_EXT4_ADR.md`](USERSPACE_EXT4_ADR.md) 定义，`nvmed` 实现既有 `BlockDeviceFactory` / `BlockDevice` 协议，不修改文件系统契约。
- **xHCI / USB 驱动**：由 [`USERSPACE_XHCI_USB_HID_PRD.md`](USERSPACE_XHCI_USB_HID_PRD.md) 定义，并直接复用本 PRD Phase 1 交付的 `pcied` PCI Class 匹配底座。

### 核心目标

1. **补齐 `pcied` 的通用 PCI Class Code 绑定能力**：支持按 `(class_code, subclass, prog_if)` 匹配标准 PCIe 类驱动，建立“精确 VID/DID 优先、Class Code 兜底”的确定性绑定规则。
2. **交付纯 Rust 用户态 NVMe 驱动（`nvmed`）**：支持 NVMe 1.4+ 控制器初始化、Admin/I/O 队列、PRP 传输、MSI/MSI-X 中断与 VT-d IOMMU DMA，实现 `BlockDeviceFactory` / `BlockDevice` 协议，使 `ext4d` / `exfatd` 零改动挂载 NVMe 磁盘。
3. **打通 NVMe 根盘启动闭环**：支持 QEMU Q35 + VT-d 下既可挂载 NVMe 数据盘，也可将根文件系统从 `virtio-blk` 切换至 `nvme` 完整启动系统。
4. **为 AHCI 预留一致演进路径**：通过 Class Code 绑定与 `BlockFactoryCatalog` 复用，使后续可选 AHCI 驱动（`01:06:01`）遵循完全相同的接入模型。

---

## 2. 产品需求（PRD）

### 2.1 分期范围与验收标准

| 阶段 | 优先级 | 功能范围 | 验收标准 |
| :--- | :--- | :--- | :--- |
| **Phase 1（MVP）** | **P0** | **`pcied` PCI Class 匹配底座 + `nvmed` 数据盘基础读写**<br>- 扩展 `pcied` 支持读取 PCI Config `0x08`（`class_code`/`subclass`/`prog_if`）及 `DriverCompatibleId::PciClass`<br>- 新增纯 Rust crate `naos/src/usr/rust/nvmed`（核心协议层 `nvme-core` 与 NaOS 适配层分离）<br>- 实现 NVMe 控制器 Reset/Enable、Admin Queue（ASQ/ACQ）、`Identify Controller`/`Identify Active Namespaces`/`Identify Namespace`、创建 1 组 I/O SQ/CQ<br>- 实现同步/单队列异步 `Read` / `Write` / `Flush` 与 PRP1 / PRP2 / PRP List 构造<br>- 发布 `BlockDeviceFactory` / `BlockDevice` 并由 `pcied` 注册至 `BlockFactoryCatalog`<br>- `util/run.py` 新增 `--nvme-disk` 选项及 Q35 SSDT BAR0 窗口声明 | 1. Linux `cargo test --locked --workspace` 通过 `pcied` Class 匹配规则与 `nvme-core` 寄存器/队列/PRP/Identify/RW 模拟单测；<br>2. NaOS QEMU（Q35 + `intel-iommu,intremap=on` + `-device nvme`）下 `pcied` 自动拉起 `nvmed` 并无 IOMMU DMA fault；<br>3. 在 NaOS 内通过 `fsctl` / `ext4d` 挂载 NVMe 数据盘，完成文件读写、大文件（>= 4 MiB）SHA-256 校验与卸载，重启后数据完整落盘。 |
| **Phase 2** | **P0** | **并发异步 I/O、Flush/Trim、错误恢复与观测**<br>- 支持 I/O 队列高并发在途请求（Tag/CID 分配池，默认队列深度 >= 64）与批量 Completion 收割（Phase Tag 校验）<br>- 实现 `Dataset Management (Deallocate / Trim)` 与 `Write Zeroes`（若控制器支持）<br>- 实现命令超时取消、NVMe 状态码（`SCT`/`SC`）完整映射、控制器致命错误（`CSTS.CFS`）检测与安全 Reset 恢复<br>- 支持多 Namespace 枚举（同一控制器下多个 `nvme-ns` 暴露为独立块设备）<br>- 输出关键诊断指标（IOPS/队列深度/超时/重置计数）至标准日志流 | 1. Linux 单测覆盖 CID 耗尽背压、乱序完成、多 Namespace、命令超时与 Controller Reset 状态机；<br>2. NaOS QEMU 下挂载含 2 个 Namespace 的 NVMe 控制器并发读写，连续压测无内存泄漏、无句柄泄漏、无中断丢失。 |
| **Phase 3** | **P1** | **NVMe 根文件系统启动闭环**<br>- 将 `nvmed` 纳入 Multiboot early boot module（`pdrv-nvme`），与 `pdrv-vblk` 并存<br>- `pcied` 支持同时聚合 VirtIO-Blk 与 NVMe 块工厂，`ext4d`/`rootfsd` 按配置/卷标解析根设备<br>- `util/run.py` 新增 `--root-bus nvme`（默认保持 `virtio` 不变） | `python3 util/run.py --build-dir build-debug q --iso -n --root-bus nvme` 完整启动至 `gettyd`/`vcon` 就绪，`/bin/ps`、`/bin/fsctl`、文件读写与 `poweroff` 全流程通过。 |
| **Phase 4（可选演进）** | **P2** | **AHCI（SATA）兼容驱动（`ahcid`）**<br>- 基于同一套 `pcied` PCI Class 匹配（`01:06:01`）与 BAR5（ABAR）映射实现 ICH9 AHCI 驱动<br>- 支持端口探测、FIS/Command List/PRDT 与 LBA48 DMA Read/Write/Flush<br>- 接入 `BlockFactoryCatalog` | NaOS QEMU Q35 内置 `ich9-ahci` + `-device ide-hd` 挂载 ext4 数据盘读写校验通过。 |

### 2.2 非目标（Out of Scope）

- 不在内核态实现任何 NVMe 或 AHCI 驱动代码，不引入内核态块设备路径。
- 不实现 NVMe-oF（TCP/RDMA Fabrics）、ZNS（Zoned Namespaces）、SR-IOV 或 TCG Opal 硬件加密。
- 不在正常启动路径中自动格式化或静默修复未格式化磁盘（严格遵守 NaOS 既有磁盘安全策略）。
- 不依赖第三方 C 代码或 Linux 专属头文件。

### 2.3 非功能性需求

- **IOMMU 严格隔离（Fail-Closed）**：所有 ASQ/ACQ、I/O SQ/CQ、PRP List 与数据缓冲均通过 `PciDmaDomain` 分配并建立最小权限映射（只读/只写按传输方向区分）；若 IOMMU 未就绪则拒绝初始化。
- **内存与队列有界**：SQ/CQ 深度、在途命令上限、PRP List 池大小与单次传输最大字节数（受限于控制器 `MDTS` 与服务 admission 上限）均设明确编译期/启动期上界。
- **中断驱动、禁止忙等空转**：初始化阶段等待 `CSTS.RDY` 与 Admin 命令可采用有上限的退避等待；进入稳态 I/O 后必须通过 `InterruptSource` 接入 Tokio/Mio 异步事件循环，严禁 CPU 轮询死循环。
- **双阶段测试友好**：NVMe 协议与队列状态机不直接绑定 NaOS syscall，可在 Linux 宿主机通过虚拟 MMIO/DMA 后端完整跑通 `cargo test --locked --workspace`。

---

## 3. 总体架构与模块边界

```mermaid
flowchart TB
    subgraph Kernel["NaOS Kernel (仅提供机制，无存储驱动)"]
        Vtd["VT-d IOMMU + Interrupt Remapping"]
        PciFunc["PciFunction / PciDmaDomain / InterruptSource"]
    end

    subgraph Platform["平台与设备管理层"]
        Platformd["platformd (ACPI MCFG / _CRS 证明)"]
        Pcied["pcied (PCIe 枚举 + Class Code 匹配 + BlockFactoryCatalog)"]
    end

    subgraph Drivers["受隔离用户态块驱动进程"]
        Nvmed["nvmed (/bin/drive/nvmed, Class 01:08:02)"]
        Vblk["virtioblkd (/bin/drive/virtioblkd, VID 1af4)"]
        Ahcid["ahcid (Phase 4 可选, Class 01:06:01)"]
    end

    subgraph FsStack["文件系统与 VFS"]
        FsWorker["ext4d / exfatd"]
        Vfsd["vfsd"]
    end

    Platformd -->|"拓扑 & _CRS 证明"| Pcied
    Pcied -->|"grant_driver (BAR0 + DMA + IRQ)"| Nvmed
    Pcied -->|"grant_driver"| Vblk
    Pcied -.->|"grant_driver (BAR5)"| Ahcid
    Nvmed <-->|"MMIO BAR0 / IOMMU DMA / MSI-X"| PciFunc
    PciFunc <--> Vtd

    Nvmed -->|"私有目录发布 BlockDeviceFactory"| Pcied
    Pcied -->|"naos://service/pci/block-device-factory"| FsWorker
    FsWorker <-->|"MemoryObject 数据面"| Nvmed
    FsWorker --> Vfsd
```

---

## 4. 关键技术与交付细节

### 4.1 `pcied` 通用 PCI Class Code 绑定改造

涉及文件：[driver_binding.rs](file:///home/fox/code/naos/naos/src/usr/rust/pcied/src/driver_binding.rs)、[service.rs](file:///home/fox/code/naos/naos/src/usr/rust/pcied/src/service.rs)、[topology.rs](file:///home/fox/code/naos/naos/src/usr/rust/pcied/src/topology.rs)。

1. **枚举配置空间补充 Class Code**：
   - 在 `pcied` 扫描 PCI function 时，读取配置空间偏移 `0x08`（Class Code / Subclass / Prog IF / Revision ID），保存至 `PciFunctionNode`：
     ```rust
     pub struct PciClassCode {
         pub class_code: u8,
         pub subclass: u8,
         pub prog_if: u8,
     }
     ```
2. **扩展 `DriverCompatibleId`**：
   ```rust
   pub(crate) enum DriverCompatibleId {
       Text(&'static str),
       Integer(u64),
       Pci { vendor_id: u16, device_id: u16 },
       PciClass { class_code: u8, subclass: u8, prog_if: Option<u8> },
   }
   ```
   - `prog_if: Some(0x02)` 精确匹配 NVMe（`01:08:02`）与 xHCI（`0c:03:30`）；`None` 可用于不限 Prog IF 的通用类匹配。
   - **确定性优先级**：`Platform ACPI Primary/Secondary` → `Exact Pci(vendor_id, device_id)` → `PciClass(exact prog_if)` → `PciClass(any prog_if)`。同一优先级命中多个驱动时按既有规则返回 `AmbiguousCompatibleIdentifier`（fail-closed）。
3. **NVMe 驱动目录项与最小权限配置**：
   - `compatible_id`: `PciClass { class_code: 0x01, subclass: 0x08, prog_if: Some(0x02) }`
   - `image_uri`: `"naos://service/boot/module/pdrv-nvme"`（Phase 3 根盘启动时）或文件系统路径 `"/bin/drive/nvmed"`（Phase 1 非根盘启动时，需在 `pcied` 中支持从已挂载 rootfs 或 boot module 加载非关键驱动）
   - `profile_rights`: `READ_CONFIG | DMA_DOMAIN | ROUTE_INTERRUPT`
   - `profile_bar_mask`: `1 << 0`（仅开放 BAR0，NVMe 规范要求 MLBAR/MUBAR 位于 BAR0/1 的 64-bit MMIO 空间）

### 4.2 `nvmed` Crate 结构设计

新增工作区成员：`naos/src/usr/rust/nvmed/`

```text
naos/src/usr/rust/nvmed/
├── Cargo.toml
└── src/
    ├── lib.rs              # 公共导出与错误类型
    ├── main.rs             # /bin/drive/nvmed 入口，连接私有 ServiceDirectory
    ├── regs.rs             # NVMe BAR0 寄存器布局与安全 MMIO 访问 trait (MmioAccess)
    ├── queue.rs            # 64B SQE / 16B CQE 编码、Ring 索引、Phase Tag 与 Doorbell
    ├── prp.rs              # 4 KiB 对齐 PRP1 / PRP2 / PRP List 构造与 DMA 映射校验
    ├── controller.rs       # 控制器状态机（Reset/Enable/Identify/Create IOQ/CFS Reset）
    ├── dma.rs              # 基于 PciDmaDomain 的 DMA 缓冲区池与 PRP List 池
    ├── block_service.rs    # BlockDeviceFactory & BlockDevice NaoIDL 服务实现
    └── tests/              # Linux 宿主机虚拟 NVMe 控制器全流程单测
```

### 4.3 NVMe 控制器初始化与队列状态机

1. **BAR0 与能力探测**：
   - 通过 `PciFunction::open_bar(0)` 映射 BAR0，读取 `CAP`（`0x00`）与 `VS`（`0x08`）；
   - 校验：
     - `CAP.CSS` 包含 NVM Command Set（bit 0）；
     - `CAP.MPSMIN <= 0`（支持 4 KiB 页）且 `CAP.MPSMAX >= 0`；
     - 记录 `MQES`（最大队列项数 - 1）、`TO`（超时单位 500 ms）、`DSTRD`（Doorbell 步长 `4 << DSTRD` 字节）。
2. **安全复位与启用**：
   - 若 `CC.EN == 1`，写 `CC.EN = 0` 并按 `CAP.TO` 上限等待 `CSTS.RDY == 0`；
   - 分配 4 KiB 对齐的 ASQ（默认 64 项 = 4 KiB）与 ACQ（默认 64 项 = 1 KiB）DMA 缓冲；
   - 写 `AQA`、`ASQ`、`ACQ` 物理/IOVA 地址；
   - 写 `CC`：`EN=1`, `CSS=0`, `MPS=0`（4 KiB）, `AMS=0`（Round Robin）, `SHN=0`, `IOSQES=6`（64B）, `IOCQES=4`（16B）；
   - 等待 `CSTS.RDY == 1`（超时返回明确错误并记录 `CSTS.CFS`）。
3. **中断路由与 Identify**：
   - 调用 `PciFunction::route_interrupt()` 获取单一 MSI/MSI-X `InterruptSource`（绑定至 Vector 0，Admin CQ 与 I/O CQ 共享 Vector 0，兼容内核现有单向量路由契约）；
   - 提交 `Identify Controller (CNS=0x01)`：提取 `VID`/`SN`/`MN`/`FR`、`MDTS`（计算最大单次传输字节数，若为 0 则默认封顶 256 KiB）与 `ONCS`（检测是否支持 `DSM/Deallocate`、`Write Zeroes`）；
   - 提交 `Identify Active Namespace ID List (CNS=0x02)`，对每个活跃 NSID 提交 `Identify Namespace (CNS=0x00)`：提取 `NSZE`（总块数）、`FLBAS` 对应的 LBA 块大小（支持 512B 与 4096B）、只读标志。
4. **创建 I/O 队列**：
   - 分配 I/O CQ（深度 `min(128, MQES + 1)`）与 I/O SQ（同深度）DMA 缓冲；
   - 依次提交 `Create I/O Completion Queue (Opcode 0x05, PC=1, IEN=1, IV=0)` 与 `Create I/O Submission Queue (Opcode 0x01, PC=1, CQID=1)`。

### 4.4 数据面、PRP 构造与 `BlockDevice` 对接

- **PRP 构造规则（4 KiB 页）**：
  - 传输长度 <= 1 页（或未跨第二页）：仅填 `PRP1 = iova`，`PRP2 = 0`；
  - 跨越 2 页：`PRP1 = page0_iova`，`PRP2 = page1_iova`；
  - 跨越 >= 3 页：`PRP1 = page0_iova`，`PRP2 = prp_list_iova`，从预分配的 PRP List 池取 1 页写入 `page1_iova .. pageN_iova`（最多覆盖 512 页 = 2 MiB，受 `MDTS` 与 admission 上限双向约束）。
- **`BlockDevice` 数据面策略**：
  - 复用 NaOS 规范：调用方通过 `MemoryObject` 传递读写缓冲区，驱动映射 `MemoryObject` 后与 IOMMU 预注册的 DMA 缓冲池进行对齐拷贝（遵守 `MemoryObject` 用户态直接拷贝规范，不走 IPC payload 传数据；未来若支持将用户态 `MemoryObject` 直接 pin 进 `PciDmaDomain`，可在 `dma.rs` 无缝升级为零拷贝）。
  - 单次请求若超过 `MDTS`，在 `block_service.rs` 内自动按 `MDTS` 对齐切片并顺序/并发提交，对上层文件系统透明。
- **命令与状态码映射**：
  - `Read (0x02)`、`Write (0x01)`、`Flush (0x00)`、`Dataset Management / Deallocate (0x09)`；
  - `SCT=0, SC=0` → `Ok`；
  - `LBA Out of Range (0x80)` / `Invalid Field (0x02)` → `EINVAL`；
  - `Write Fault` / `Unrecovered Read Error` / Media Error → `EIO`；
  - `Namespace Not Ready` → `EAGAIN` / 重试退避；
  - `Read Only` → `EROFS`。

### 4.5 ACPI `_CRS`、QEMU 启动参数与构建集成

1. **QEMU 参数与 SSDT（[util/run.py](file:///home/fox/code/naos/util/run.py)）**：
   - 新增 CLI 参数：
     - `--nvme-disk PATH`：挂载额外 NVMe 数据盘（`-drive file=...,format=raw,if=none,id=naos-nvme0` + `-device nvme,serial=naos-nvme0,drive=naos-nvme0,addr=07.0`）；
     - `--nvme-multi-ns`（测试用）：挂载带 2 个 `nvme-ns` 的控制器；
     - `--root-bus virtio|nvme`（Phase 3）：选择系统根盘挂在 `virtio-blk-pci` 还是 `nvme`。
   - **Q35 SSDT BAR0 窗口生成**：NaOS 的 `PciFunction::open_bar` 要求设备 BAR 经 `platformd` 的 `_CRS` 证明校验，因此需在 `util/run.py` 的 Q35 SSDT 生成逻辑中为 NVMe 设备地址（如 `addr=07.0` 或根盘槽位）声明对应的 MMIO `_CRS` 资源窗口，确保与物理机 ACPI 路径完全一致。
2. **CMake 与镜像集成**：
   - 在 `naos/src/usr/rust/CMakeLists.txt` 与顶层 `Cargo.toml` 注册 `nvmed`；
   - 安装可执行文件至 `/bin/drive/nvmed`；
   - Phase 3 在 GRUB ISO/磁盘引导配置中将 `nvmed` 作为 Multiboot module `pdrv-nvme` 打包。

---

## 5. 交付物清单

| 交付项 | 路径 / 产物 | 说明 |
| :--- | :--- | :--- |
| PCI Class 绑定改造 | `naos/src/usr/rust/pcied/src/driver_binding.rs`, `service.rs`, `topology.rs` | 支持 `PciClass` 匹配与确定性优先级 |
| NVMe 驱动 crate | `naos/src/usr/rust/nvmed/` | 纯 Rust `nvme-core` + NaOS `BlockDevice` 服务 |
| 用户态可执行文件 | `/bin/drive/nvmed`（及 Phase 3 `pdrv-nvme` 模块） | 独立隔离驱动进程 |
| QEMU 启动与 SSDT 支持 | `util/run.py` | `--nvme-disk`、`--root-bus nvme` 及 BAR0 `_CRS` SSDT |
| 自动化测试套件 | `naos/src/usr/rust/nvmed/src/tests/` + `tests/nvme_smoke.py` | Linux 宿主机单测 + QEMU `vcon.py` 端到端验收脚本 |

---

## 6. 测试与验收策略

1. **阶段一：Linux 宿主机预检（`cargo test --locked --workspace`）**
   - `pcied` 单测：验证 `Exact Pci` > `PciClass(exact prog_if)` > `PciClass(any)` 优先级、歧义拒绝、非法 BAR mask 拒绝；
   - `nvmed` 虚拟控制器单测：通过内存模拟 `MmioAccess` + 虚拟 NVMe 控制器（含 ASQ/ACQ、I/O SQ/CQ、PRP List 校验、模拟盘镜像），覆盖：
     - 控制器 Reset/Enable/Identify/Create IOQ 状态机；
     - 512B 与 4096B LBA 块大小、跨页/多页 PRP List、超过 `MDTS` 自动切片；
     - 并发 64 请求乱序完成、Phase Tag 翻转、队列满背压；
     - 命令超时、`CSTS.CFS` 致命错误与控制器重启恢复。
2. **阶段二：NaOS 工具链构建与 QEMU 端到端验收**
   - Phase 1/2：启动 `util/run.py --build-dir build-debug q --iso -n --nvme-disk <img_path>`，通过 `util/vcon.py` 执行：
     - 校验 `kernel_out.log` 中 `pcied` 按 `01:08:02` 绑定 `nvmed` 且无 IOMMU DMA fault；
     - 挂载 ext4/exfat 文件系统，写入/读取/校验 4 MiB 随机文件 SHA-256、并发读写压测并卸载重挂校验持久性；
   - Phase 3：使用 `--root-bus nvme` 启动系统并运行既有基础 smoke，验证根盘从 NVMe 启动与正常关机。

---

## 7. 风险与缓解措施

| 风险项 | 影响 | 缓解措施 |
| :--- | :--- | :--- |
| **BAR0 64-bit 地址与 `_CRS` 证明不匹配** | `open_bar(0)` 被内核 fail-closed 拒绝 | 在 `util/run.py` 的 Q35 SSDT 生成器中严格对齐 QEMU 分配的 BAR0 窗口；真机侧依赖固件 ACPI `_CRS` 并记录详细不匹配诊断日志。 |
| **单中断向量下中断合并/丢事件** | 高并发 I/O 时出现挂起 | 每次 `InterruptSource` 唤醒后必须循环 drain CQ 直到 Phase Tag 翻转再写 CQ Head Doorbell，遵循“先更新 Head 再等待下一次中断”的边沿安全模式。 |
| **64 位 BAR0 寄存器非原子 32 位访问** | 读取 `CAP` 或写 `ASQ`/`ACQ` 产生撕裂 | 按 NVMe 规范实现 `read_u64`/`write_u64`（低 32 位先、高 32 位后，或对齐 64-bit MMIO 访问）并封装在 `regs.rs` 中统一审计。 |
| **不同硬件 `MDTS` 与 4K/512B 块大小差异** | 大块读写越界或对齐错误 | 启动期动态读取 `Identify Controller` 的 `MDTS` 与 `Identify Namespace` 的 `LBAF`，对所有请求做显式边界检查和自动切片。 |
