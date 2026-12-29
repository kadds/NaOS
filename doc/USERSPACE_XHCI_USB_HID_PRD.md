# NaOS 用户态 xHCI USB 控制器与 USB HID（键鼠）驱动 PRD

## 1. 背景与目标

NaOS 目前已经完成用户态输入子系统重构（[`USERSPACE_INPUT_ADR.md`](USERSPACE_INPUT_ADR.md)）与用户态 PCIe/IOMMU 安全底座（[`USERSPACE_ACPI_PCI_ADR.md`](USERSPACE_ACPI_PCI_ADR.md)）：

- **统一输入服务与原始设备契约**：`inputd`（[naos/src/usr/rust/inputd](file:///home/fox/code/naos/naos/src/usr/rust/inputd)）负责多 VT 焦点管理、键盘布局映射与会话分发，通过 [InputDevice](file:///home/fox/code/naos/idl/system/input_device.naidl) 协议接入原始 Linux evdev 事件流与 `set_leds` 回写，当前已支持内核 PS/2 与用户态 `virtio-inputd`。
- **用户态 PCIe 驱动隔离模型**：`pcied` 通过 `PciFunction::grant_driver` 向驱动进程授予受限 BAR 映射、IOMMU `PciDmaDomain` 与 MSI/MSI-X `InterruptSource`，并在 [`USERSPACE_NVME_STORAGE_PRD.md`](USERSPACE_NVME_STORAGE_PRD.md) Phase 1 中补齐按标准 PCI Class Code 匹配驱动的能力。
- **当前缺口**：
  - 缺少 USB 主机控制器驱动（xHCI）与基础 USB 协议栈；
  - 在非 VirtIO 环境或真实 x86-64 物理机上无法使用 USB 键盘、鼠标、数位板（及后续 USB 存储/网卡等外设），也无法支持键鼠热插拔。

### 与现有文档的边界划分

- **PCI Class Code 通用绑定底座**：依赖 [`USERSPACE_NVME_STORAGE_PRD.md`](USERSPACE_NVME_STORAGE_PRD.md) Phase 1 在 `pcied` 中交付的 `DriverCompatibleId::PciClass` 匹配能力（xHCI 为 `0x0c / 0x03 / 0x30`）。
- **输入事件分发、Keymap 与终端渲染**：由 [`USERSPACE_INPUT_ADR.md`](USERSPACE_INPUT_ADR.md) 定义；本 PRD 仅负责将 USB HID 设备抽象为标准 `InputDevice`（Linux evdev 事件）并接入 `inputd`，不修改 `consoled` 或 `InputSession` 契约。

### 核心目标

1. **交付纯 Rust 用户态 xHCI 主机控制器与轻量 USB 核心栈（`xhcid`）**：完整运行在受 IOMMU 保护的用户态进程中，支持 xHCI 初始化、Ring 管理、Root Hub 端口探测、USB Control/Interrupt 传输与设备热插拔。
2. **交付 USB HID 键盘、鼠标与绝对坐标数位板驱动**：支持 HID Boot Protocol（键盘 + 鼠标）与精简 HID Report Descriptor 解析（`usb-tablet` 绝对坐标），准确翻译为 Linux evdev 事件并支持键盘 LED 回写。
3. **无痛接入 `inputd` 与热插拔闭环**：支持 QEMU monitor 动态 `device_add` / `device_del` 拔插 USB 键鼠，`inputd` 自动感知设备上线/下线，断连时自动释放残留按键防止卡键。
4. **为后续 USB 外设预留清晰分层**：将 xHCI HAL、USB Core（枚举/URB/Hub）与 Class Driver（HID）清晰解耦，为未来扩展 USB Mass Storage（U 盘）提供现成总线底座。

---

## 2. 产品需求（PRD）

### 2.1 分期范围与验收标准

| 阶段 | 优先级 | 功能范围 | 验收标准 |
| :--- | :--- | :--- | :--- |
| **Phase 1** | **P0** | **xHCI 控制器初始化、Root Hub 枚举与 Control Transfer**<br>- 在 `pcied` 注册 xHCI 驱动绑定（`PciClass { 0x0c, 0x03, Some(0x30) }`，`BAR0` + DMA + IRQ）<br>- 新增纯 Rust crate `naos/src/usr/rust/xhcid`（平台无关 `xhci-core` / `usb-core` 与 NaOS 适配层分离）<br>- 实现 xHCI 寄存器探测、`HCRST` 复位、DCBAA、Scratchpad Buffer Array、Command Ring、Event Ring（ERST）与 Interrupter 0 中断收割<br>- 实现 Root Hub 端口探测、Port Reset、`Enable Slot`、`Address Device` 与 EP0 Control Transfer（读取 Device / Configuration / Interface / Endpoint / String 描述符与 `SET_CONFIGURATION`）<br>- `util/run.py` 新增 `--usb-hid` 选项（挂接 `qemu-xhci` + `usb-kbd` + `usb-mouse` 及 Q35 SSDT BAR0 窗口） | 1. Linux `cargo test --locked --workspace` 通过 TRB Ring 环绕/Cycle Bit、Context 布局、USB 描述符解析与枚举状态机单测；<br>2. NaOS QEMU（Q35 + `intel-iommu,intremap=on` + `-device qemu-xhci` + `-device usb-kbd` + `-device usb-mouse`）下 `xhcid` 成功枚举出全部挂载设备并打印 VID/PID/Class/端点信息，全程零 IOMMU DMA fault。 |
| **Phase 2（MVP 可交互）** | **P0** | **USB HID Boot Protocol 键鼠驱动与 `inputd` 接入**<br>- 实现 `Configure Endpoint` 建立 Interrupt IN 端点并持续挂起 TRB 收取报告<br>- 实现 HID Boot Protocol 初始化（`SET_PROTOCOL(Boot)`、`SET_IDLE(0)`）<br>- 实现 Boot Keyboard（8 字节报告：Modifier + 6KRO + HID Usage Page `0x07` → Linux evdev keycode 差分上报）与 `SET_REPORT` LED 回写（Caps/Num/Scroll Lock）<br>- 实现 Boot Mouse（相对位移 `REL_X`/`REL_Y`/`REL_WHEEL` + `BTN_LEFT`/`BTN_RIGHT`/`BTN_MIDDLE`）<br>- 通过设备接入 broker（`naos://system/usb/input`）发布标准 `InputDevice`，扩展 `inputd` 同步发现并消费 USB 输入设备 | 1. Linux 单测覆盖 6KRO 按下/组合键/抬起/Phantom Rollover (`0x01`) 忽略、HID→evdev 键码映射、鼠标增量与按键事件编码；<br>2. NaOS QEMU 下禁用 `virtio-keyboard`、仅挂 `usb-kbd` + `usb-mouse` 时，通过 QEMU monitor `sendkey` 输入命令能在 `consoled` / Shell 中正常回显执行，CapsLock 触发 `set_leds` 且无报错；`inputd` 设备列表准确列出 USB 键鼠。 |
| **Phase 3** | **P1** | **热插拔、`usb-tablet`（Report Descriptor）与 USB Hub**<br>- 处理 xHCI `Port Status Change Event`，支持运行时热插拔（上线重新枚举并通知 `inputd`；下线自动补发残留按键 release、`Disable Slot` 并回收 DMA Context/Ring）<br>- 实现精简 HID Report Descriptor 解析器，支持 QEMU `-device usb-tablet` 上报 `EV_ABS`（`ABS_X`/`ABS_Y` + 坐标范围）<br>- 实现基础 USB 2.0/3.0 Hub Class 驱动（1 级 Hub 枚举与子端口状态轮询） | 1. Linux 单测覆盖设备拔出时残留按键自动抬起、Slot/DMA 回收与 Report Descriptor 解析；<br>2. NaOS QEMU 下通过 monitor 执行 `device_del` / `device_add usb-kbd` 后，旧设备干净注销不卡键，新插入键盘立即可用；`-device usb-tablet` 与 `-device usb-hub` 下挂键鼠均能正常工作。 |
| **Phase 4（可选演进）** | **P2** | **USB Mass Storage（BOT U 盘）**<br>- 在 `usb-core` 之上实现 Bulk IN/OUT 传输与 USB Mass Storage Bulk-Only Transport（CBW/CSW）+ SCSI 精简命令集（`INQUIRY`/`READ CAPACITY(10)`/`READ(10)`/`WRITE(10)`/`SYNCHRONIZE CACHE`）<br>- 发布 `BlockDevice` 接入 `ext4d` / `exfatd` | NaOS QEMU 下挂载 `-device usb-storage` 镜像，支持挂载与读写校验。 |

### 2.2 非目标（Out of Scope）

- 不实现老旧的 UHCI / OHCI / EHCI USB 1.x/2.0 历史控制器（现代 QEMU 与主流 x86-64 真机统一由 xHCI 向下兼容 USB 1.1/2.0/3.x）。
- 不实现 Isochronous（等时）传输（音频/摄像头等场景留待后续独立 PRD）。
- 不实现完整无限复杂度的 HID 游戏手柄/力反馈/触控笔协议（Phase 3 聚焦键盘、鼠标、绝对坐标数位板）。
- 不在内核态实现任何 USB 或 HID 逻辑。

### 2.3 非功能性需求

- **IOMMU 严格隔离（Fail-Closed）**：DCBAA、Scratchpad、Device/Input Context、所有 TRB Ring 及传输数据缓冲全部由 `PciDmaDomain` 映射，按方向设置读写权限；任何 DMA fault 记录诊断并隔离受影响 Slot。
- **有界资源与防泄漏**：最大 Slot 数（默认封顶 32）、每端点 Transfer Ring 深度（默认 64 TRB）、每控制器 Event Ring 深度（默认 256 TRB）及最大 HID 设备数（默认 16）均有明确上限；设备热拔除时必须释放全部关联 DMA 缓冲、Ring 与 `InputDevice` 句柄。
- **异步中断驱动**：所有命令完成与 Interrupt IN 报告均通过 xHCI Event Ring + `InterruptSource` 异步唤醒驱动，禁止忙等轮询。
- **断连防卡键保证**：USB 键盘热拔除或传输连续错误时，驱动在关闭 `InputDevice` 流之前必须向 `inputd` 发送所有仍处于 pressed 状态的键的 `value=0` 抬起事件及 `EV_SYN`。

---

## 3. 总体架构与分层设计

```mermaid
flowchart TB
    subgraph Kernel["NaOS Kernel (机制层)"]
        PciFunc["PciFunction / PciDmaDomain / InterruptSource (MSI-X)"]
    end

    subgraph Pcied["pcied (设备绑定与隔离代理)"]
        Bind["PCI Class 0c:03:30 绑定"]
        Broker["naos://system/usb/input (InputDevice Broker)"]
    end

    subgraph Xhcid["xhcid (/bin/drive/xhcid, 受隔离用户态进程)"]
        direction TB
        Hal["xhci_hal (BAR0 寄存器 / DCBAA / Command & Event Ring)"]
        UsbCore["usb_core (Port 状态机 / Slot 管理 / EP0 Control / Interrupt URB / Hub)"]
        Hid["usb_hid (Boot Kbd & Mouse / Report Descriptor / LED / evdev 映射)"]
        Ep["InputDevice 服务端 (Ring/Channel Stream)"]
        Hal <--> UsbCore <--> Hid --> Ep
    end

    subgraph InputStack["输入与显示栈 (零改动复用)"]
        Inputd["inputd (多源 InputDevice 发现 + Keymap + Seat/VT)"]
        Consoled["consoled / 未来窗口合成器"]
    end

    Bind -->|"grant_driver (BAR0 + DMA + IRQ)"| Xhcid
    Hal <-->|"MMIO / IOMMU DMA / MSI-X"| PciFunc
    Ep -->|"私有目录发布"| Broker
    Broker -->|"list + open (generation, slot)"| Inputd
    Inputd -->|"InputSession (evdev / KeyEvent)"| Consoled
```

---

## 4. 关键技术与交付细节

### 4.1 `xhcid` Crate 结构设计

新增工作区成员：`naos/src/usr/rust/xhcid/`

```text
naos/src/usr/rust/xhcid/
├── Cargo.toml
└── src/
    ├── lib.rs              # 公共导出与错误定义
    ├── main.rs             # /bin/drive/xhcid 入口，连接私有 ServiceDirectory
    ├── xhci/
    │   ├── regs.rs         # Cap / Op / Runtime / Doorbell 寄存器与 MmioAccess trait
    │   ├── trb.rs          # 16B TRB 结构、Producer/Consumer Ring 与 Cycle Bit 管理
    │   ├── context.rs      # Slot / Endpoint / Input Context（兼容 CSZ=32B 与 64B）
    │   └── controller.rs   # 复位、DCBAA/Scratchpad、Command/Event/Transfer 调度
    ├── usb/
    │   ├── descriptor.rs   # Device / Config / Interface / Endpoint / HID 描述符解析
    │   ├── core.rs         # 端口枚举、Slot 生命周期、URB 抽象与热插拔状态机
    │   └── hub.rs          # Phase 3: USB Hub Class 枚举与端口事件处理
    ├── hid/
    │   ├── usage_map.rs    # HID Usage Page 0x07 -> Linux evdev KEY_* 完整查表
    │   ├── boot.rs         # Boot Keyboard (8B + LED) & Boot Mouse (3-4B) 解析器
    │   └── report.rs       # Phase 3: 精简 HID Report Descriptor 解析（usb-tablet EV_ABS）
    ├── input_service.rs    # InputDevice NaoIDL 实现（evdev 帧流 + set_leds + 断连防卡键）
    └── tests/              # Linux 宿主机单测（Ring/Context/描述符/HID/热插拔）
```

### 4.2 xHCI 控制器初始化与运行关键点

1. **寄存器基址与能力读取（BAR0）**：
   - 通过 `PciFunction::open_bar(0)` 映射 BAR0，读取：
     - `CAPLENGTH`（`0x00`）→ Operational Registers 基址 `op_base = bar0 + CAPLENGTH`；
     - `HCSPARAMS1`（`MaxSlots`、`MaxIntrs`、`MaxPorts`）、`HCSPARAMS2`（`MaxScratchpadBufs`）、`HCCPARAMS1`（`CSZ` 决定 Context 为 32B 还是 64B、`AC64` 64 位寻址、`xECP` 扩展能力链表偏移）；
     - `DBOFF` → Doorbell Array 基址；`RTSOFF` → Runtime Registers 基址。
   - **真机兼容预留（Legacy Support）**：遍历 `xECP` 扩展能力链表，若发现 `USBLEGSUP (ID=1)` 且 `BIOS Owned Semaphore` 置位，则置位 `OS Owned Semaphore` 并限时等待 BIOS 移交控制权（QEMU `qemu-xhci` 无需交接但保留此标准路径以确保真机可用）。
2. **安全停止与复位**：
   - 清除 `USBCMD.RS`，等待 `USBSTS.HCH == 1`；
   - 置位 `USBCMD.HCRST`，等待 `USBCMD.HCRST == 0` 且 `USBSTS.CNR == 0`。
3. **核心 DMA 数据结构分配（基于 `PciDmaDomain`）**：
   - **DCBAA**：64B 对齐，大小 `(MaxSlots + 1) * 8` 字节，清零；写入 `DCBAAP`；
   - **Scratchpad Buffer Array**：若 `MaxScratchpadBufs > 0`，分配对应数量 4 KiB DMA 页并将 IOVA 数组地址写入 `DCBAA[0]`；
   - **Command Ring**：64B 对齐，64 个 16B TRB（含末尾 `Link TRB` 带 `TC=1`），`PCS=1`，写入 `CRCR`；
   - **Event Ring + ERST**：256 个 16B TRB + 1 项 `ERST` 表，`CCS=1`，依次写入 Interrupter 0 的 `ERSTSZ`、`ERDP`、`ERSTBA`；
   - 写入 `CONFIG.MaxSlotsEn = min(MaxSlots, 32)`。
4. **启动与中断循环**：
   - 调用 `PciFunction::route_interrupt()` 绑定 MSI/MSI-X `InterruptSource`；
   - 置位 Interrupter 0 `IMAN.IE = 1`（`IMOD` 设合理防抖如 `4000` ≈ 1ms），置位 `USBCMD.INTE = 1` 与 `USBCMD.RS = 1`，等待 `USBSTS.HCH == 0`；
   - 每次 `InterruptSource` 唤醒后：
     1. 清除 `USBSTS.EINT` 与 `IMAN.IP`；
     2. 循环读取 Event Ring 中 `cycle_bit == CCS` 的所有事件（`Command Completion`、`Transfer Event`、`Port Status Change`）；
     3. 写回新的 `ERDP | EHB(1<<3)` 完成本轮确认。

### 4.3 USB 设备枚举与传输状态机

每个已连接端口（`PORTSC.CCS == 1`）按以下状态机推进：
1. **端口复位**：USB 2.0 端口写 `PORTSC.PR = 1` 并等待 `PRC`（Port Reset Change）事件；USB 3.0 端口通常已自动进入 `U0`（`PED == 1`）；读取端口速度（Low/Full/High/Super Speed）以确定 EP0 `MaxPacketSize`（8/64/512）。
2. **分配 Slot 与地址**：
   - 向 Command Ring 投递 `Enable Slot` TRB → 获取 `slot_id`；
   - 分配 `Device Context` 并登记至 `DCBAA[slot_id]`；
   - 构造 `Input Context`（配置 `Slot Context` 的 `Root Hub Port Number`、`Speed`、`Context Entries=1`，及 `EP0 Context` 的 Control 类型、EP0 Transfer Ring IOVA）→ 投递 `Address Device (BSR=0)`。
3. **描述符读取与配置**：
   - 通过 EP0 Control Transfer（`Setup Stage` + `Data Stage` + `Status Stage` 三个 TRB）依次读取：
     - `GET_DESCRIPTOR(Device)`（先读前 8 字节修正 Full-Speed `bMaxPacketSize0`，再读完整 18 字节）；
     - `GET_DESCRIPTOR(Configuration)`（先读 9 字节拿 `wTotalLength`，再读完整配置树，解析 Interface / Endpoint / HID 描述符）；
   - 识别 HID Interface（`bInterfaceClass == 0x03`）：
     - Boot Keyboard：`bInterfaceSubClass == 0x01`, `bInterfaceProtocol == 0x01`；
     - Boot Mouse：`bInterfaceSubClass == 0x01`, `bInterfaceProtocol == 0x02`；
     - 通用 HID（如 `usb-tablet`）：`bInterfaceClass == 0x03`，读取 `GET_DESCRIPTOR(HID Report)` 供 Phase 3 解析器处理。
   - 发送 `SET_CONFIGURATION(bConfigurationValue)`。
4. **建立 Interrupt IN 端点**：
   - 构造 `Input Context` 添加对应的 Interrupt IN 端点（配置 `EP Type = Interrupt IN (7)`、`MaxPacketSize`、`Interval`、`Average TRB Length` 与端点 Transfer Ring）；
   - 投递 `Configure Endpoint` 命令；
   - 向该端点持续投递 `Normal TRB`（带 `IOC=1`、`ISP=1`）并敲响对应 `Doorbell[slot_id]`，每次收到 `Transfer Event` 解析报告后立即重新补充 TRB。

### 4.4 USB HID 到 Linux evdev 映射与防卡键

- **Boot Keyboard（8 字节报告 `[mod, reserved, k0, k1, k2, k3, k4, k5]`）**：
  - 若 `k0..k5` 全部为 `0x01`（ErrorRollOver / Phantom State），整帧丢弃不误触发抬起；
  - 对比上一帧 `prev_mod` 与当前 `mod`（bit 0..7 对应 `KEY_LEFTCTRL`、`KEY_LEFTSHIFT`、`KEY_LEFTALT`、`KEY_LEFTMETA`、`KEY_RIGHTCTRL`、`KEY_RIGHTSHIFT`、`KEY_RIGHTALT`、`KEY_RIGHTMETA`），差分发送 `EV_KEY`；
  - 对比上一帧与当前 `k0..k5` 集合：消失的键发 `value=0`，新增的键发 `value=1`；帧尾发送 `EV_SYN (SYN_REPORT)`；
  - `InputDevice::set_leds(led_mask)` 收到 `LED_NUML`/`LED_CAPSL`/`LED_SCROLLL` 变化时，经 EP0 异步发送 HID `SET_REPORT`（Output Report, 1 字节位图 `bit0=Num, bit1=Caps, bit2=Scroll`）。
- **Boot Mouse（3 或 4 字节报告 `[buttons, dx, dy, (wheel)]`）**：
  - `buttons` bit 0/1/2 → `BTN_LEFT`/`BTN_RIGHT`/`BTN_MIDDLE` 差分事件；
  - `dx` (`i8`) → `EV_REL / REL_X`，`dy` (`i8`) → `EV_REL / REL_Y`，`wheel` (`i8`, 若存在) → `EV_REL / REL_WHEEL`；帧尾发送 `EV_SYN`。
- **Phase 3 `usb-tablet`（精简 HID Report Descriptor 解析）**：
  - 解析 `Usage Page (Generic Desktop / Button)`、`Usage (X / Y / Wheel)`、`Logical Minimum / Maximum`、`Report Size / Count` 与 `Input (Data, Var, Abs/Rel)`；
  - 上报 `EV_ABS`（`ABS_X`/`ABS_Y`），并在 `InputDeviceInfo` 中填充正确的 `abs_x_max` / `abs_y_max` 供上层合成器映射屏幕坐标。

### 4.5 与 `pcied` / `inputd` 的动态热插拔接入契约

- **`pcied` 侧**：
  - 参考 [optional.rs](file:///home/fox/code/naos/naos/src/usr/rust/pcied/src/service/optional.rs) 中 `virtio-inputd` 发布 `naos://system/pci/input` 的模式，将 `xhcid` 管理的动态 HID 设备列表通过 `naos://system/usb/input`（复用相同的 `slot + generation + online` 枚举/打开模型，避免重复造协议）暴露给 `inputd`；
  - 当 USB 设备热插拔时，`xhcid` 递增 `generation` 并更新 `slots` 状态（上线新增 slot，下线将 `online=0` 并关闭对应 `InputDevice` stream）。
- **`inputd` 侧（[service.rs](file:///home/fox/code/naos/naos/src/usr/rust/inputd/src/service.rs#L633-L690)）**：
  - 将现有的 `run_virtio_input_discovery` 泛化为 `run_input_broker_discovery(broker_uri)`，同时监听 `naos://system/pci/input` 与 `naos://system/usb/input`；
  - 当某个 `InputDevice` stream 关闭时，`inputd` 从 `SharedState` 移除该设备并释放其焦点/状态，确保同槽位重新插入新设备后能够无缝重新打开。

### 4.6 QEMU 测试配置与构建集成

- **`util/run.py` 扩展**：
  - 新增 `--usb-hid`：在 Q35 拓扑下附加 `-device qemu-xhci,id=naos-xhci,addr=08.0`、`-device usb-kbd,bus=naos-xhci.0`、`-device usb-mouse,bus=naos-xhci.0`，并自动在 Q35 SSDT 中生成 `addr=08.0` 的 BAR0 `_CRS` 窗口；
  - 新增 `--usb-tablet`（附加 `-device usb-tablet,bus=naos-xhci.0`）与 `--usb-hub`（附加 `-device usb-hub` + 下挂键鼠）供 Phase 3 验证；
  - 支持 `--no-virtio-input` 与 `--usb-hid` 组合，确保测试真正走通纯 USB 输入路径而非被 `virtio-keyboard` 掩盖。
- **CMake 与安装**：
  - 注册 `xhcid` 至 `Cargo.toml` 与 `naos/src/usr/rust/CMakeLists.txt`，安装至 `/bin/drive/xhcid`。

---

## 5. 交付物清单

| 交付项 | 路径 / 产物 | 说明 |
| :--- | :--- | :--- |
| xHCI + USB + HID 驱动 crate | `naos/src/usr/rust/xhcid/` | xHCI HAL、USB Core、HID Boot/Report 解析与 `InputDevice` 服务 |
| `pcied` 接入与 Broker | `naos/src/usr/rust/pcied/src/service/optional.rs` | 注册 `0c:03:30` 驱动绑定并发布 `naos://system/usb/input` |
| `inputd` 多 Broker 发现 | `naos/src/usr/rust/inputd/src/service.rs` | 泛化输入发现循环，支持热插拔设备注销与重连 |
| QEMU 启动与 SSDT 支持 | `util/run.py` | `--usb-hid`、`--usb-tablet`、`--usb-hub`、`--no-virtio-input` 及 BAR0 `_CRS` |
| 自动化测试套件 | `naos/src/usr/rust/xhcid/src/tests/` + `tests/usb_hid_smoke.py` | Linux 单测 + QEMU monitor 注入与热插拔验收脚本 |

---

## 6. 测试与验收策略

1. **阶段一：Linux 宿主机预检（`cargo test --locked --workspace`）**
   - `xhci::trb`：覆盖 Producer/Consumer Ring 环绕、Link TRB Toggle Cycle、满队列背压；
   - `xhci::context`：覆盖 32B 与 64B `CSZ` 两种 Context 步长布局；
   - `usb::descriptor`：覆盖合法与畸形（截断/越界 `bLength=0`）描述符的安全拒绝；
   - `hid::boot` & `hid::report`：覆盖 6KRO 组合键、ErrorRollOver 忽略、HID Usage → evdev 映射、鼠标移动/滚轮、数位板绝对坐标与断连防卡键补发 release。
2. **阶段二：NaOS 工具链构建与 QEMU 端到端验收**
   - 使用 `util/run.py --build-dir build-debug q --iso -n --usb-hid --no-virtio-input --monitor <sock>` 启动；
   - 通过 `util/vcon.py` 检查 `kernel_out.log` 中 `xhcid` 枚举结果与零 IOMMU fault；
   - 通过 QEMU monitor 发送 `sendkey` / `mouse_move` / `mouse_button`，在 NaOS 内验证 `inputd` 事件计数与 `consoled` 按键回显；
   - Phase 3 通过 monitor 执行 `device_del`（在按键按下状态下模拟拔出）验证无卡键与 DMA/Slot 回收，再执行 `device_add usb-kbd` 验证热插拔恢复可用。

---

## 7. 风险与缓解措施

| 风险项 | 影响 | 缓解措施 |
| :--- | :--- | :--- |
| **32B vs 64B Context Size (`HCCPARAMS1.CSZ`) 误判** | 设备枚举或 `Address Device` 直接报 Parameter Error | 严格在运行期根据 `HCCPARAMS1.CSZ` 计算 Context 步长，并在 Linux 单测中同时覆盖 `CSZ=0` 与 `CSZ=1`。 |
| **DMA 对齐与 64 KiB 边界约束** | xHCI 规范要求 Ring/DCBAA/TRB 缓冲不得跨 64 KiB 边界且需 64B 对齐 | 在 `dma.rs` 中统一按 4 KiB 页分配所有 Ring/Context/小包缓冲，天然满足 64B 对齐且永不跨 64 KiB 边界。 |
| **热拔出瞬间传输中止与竞态** | 访问已释放 Slot 引发 DMA fault 或 UAF | 端口下线时先执行 `Stop Endpoint` / `Disable Slot` 并等待 Command Completion 后再归还 DMA 缓冲与 Slot ID；未完成 URB 统一以 `ENODEV` 取消。 |
| **中断风暴或漏清 `EHB`/`IMAN.IP`** | 中断只触发一次后续卡死，或持续空中断 | 严格按规范顺序：先清 `USBSTS.EINT` / `IMAN.IP`，排空 Event Ring，最后写 `ERDP | EHB`；在 QEMU 连续按键与热插拔压测中验证中断计数稳定。 |
