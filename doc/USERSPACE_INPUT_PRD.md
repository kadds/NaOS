# PRD：NaOS 用户态输入子系统重构（`inputd`、Linux evdev 与多 Seat/多端支持）

- 状态：Draft / Review Ready（架构与协议细节已收敛，待确认后进入 M1 实施）
- 日期：2026-12-27
- 适用范围：NaOS x86-64 内核 PS/2 (8042) 驱动、VirtIO-Input 驱动、用户态输入汇聚服务 `inputd`、NaoIDL 输入/显示协议、`consoled` 与未来图形合成器（`compositor`）
- 关联文档：
  - [总体架构](ARCHITECTURE.md)
  - [NaOS 用户态 VirtIO 驱动与 P0 交付](USERSPACE_VIRTIO_ADR.md)
  - [原生对象与能力边界](OBJECT_CALL_ADR.md)
  - [用户态 TTY / PTY 架构](TTY_PTY_USERSPACE_ADR.md)

---

## 1. 背景与目标

### 1.1 当前现状与核心痛点

当前 NaOS 的输入链路处于早期内核 PS/2 实现与 P0 用户态 VirtIO-Input 并存的分裂状态，存在以下根本性问题：

1. **缺乏统一输入汇聚层**：内核 PS/2（`naos://service/input`）与用户态 VirtIO-Input（`naos://system/pci/input`）各自暴露 `InputEventSource`，消费端 `consoled` 被迫硬编码同时订阅两套源，且只 `open(index = 0)`，无法支持多键盘、鼠标或平板设备。
2. **职责混杂**：内核 `terminal.cc` 将显示切换事件 `NA_INPUT_EVENT_KIND_FRAMEBUFFER_ENABLE / DISABLE` 塞进键盘 `KeyEvent` 流；终端切换快捷键 `Ctrl+F1 / Ctrl+F12` 硬编码在内核 `input_task`，导致 VirtIO 键盘无法切终端。
3. **协议模型过窄**：`KeyEvent { key_code, modifiers, kind }` 仅能表达键盘按键，无时间戳、无设备 ID、无能力位图、无鼠标/绝对指针/滚轮/触摸、无帧同步（`SYN_REPORT`）、无 LED 下行通道。PS/2 鼠标只在内核更新已废弃的 `cursor::set_cursor()`，用户态完全不可见；VirtIO-Input 直接丢弃所有非 `EV_KEY` 事件。
4. **私有键码三处复制且脆弱**：`input::key` 本质是 PS/2 Set 1 扫描码加 `0x50` 偏移的拼凑产物，在内核 `key.hpp`、`consoled/key_input.hpp`、`virtio_input.rs` 中手工维护了三份，缺少 Meta/Super 等标准键位。
5. **修饰键与 Repeat 语义冲突、易卡键**：内核先发事件后置位 `key_down_state`，VirtIO 先更新修饰键再发事件；PS/2 长按重复发 `PRESS` 而 VirtIO 发 `REPEAT`；`consoled` 将两路源混入同一份 `console_pressed[256]`，跨源或溢出时容易卡键。
6. **无焦点/Seat 模型与高频传输瓶颈**：驱动层做广播（`virtio_input.rs` 拍脑袋限 8 个订阅者，存在后台窃听与广播放大问题）；单事件单 IPC 无法支撑高频鼠标/触控板。
7. **内核 8042 驱动存在明显 Bug**：端口自检传参错误（`test_device_8042(0xAB/0xA9)` 实为端口索引 `0/1`）、鼠标中断缺 `buffer_lock`、鼠标 tasklet 持锁回调死锁隐患、`cleanup()` 释放未设置的 `user_data` 等。

### 1.2 核心设计原则与目标

**非兼容原则（Clean Break）**：本设计**不保留旧版 `InputEventSource` 协议、私有 `input::key` 键码、`NA_INPUT_EVENT_KIND_*` 常量或兼容层**；冲突与冗余的历史代码全部直接删除，一步到位。

核心目标：

1. **引入用户态 `inputd` 汇聚服务**：统一管理所有物理/虚拟输入源（内核 PS/2、VirtIO-Input、未来 USB HID），对外提供多客户端 Focus / Seat 路由与热插拔通知。
2. **保留内核 PS/2 用于 Kernel Debug**：PS/2 8042 驱动留在内核（修复全部已知 Bug），保留底层 `Ctrl+Alt+F12`（切入）/ `Ctrl+Alt+F1`（切回）内核调试终端逃生舱，同时将 PS/2 键盘与鼠标事件以标准 evdev 格式上报给 `inputd`。
3. **全面统一为 Linux evdev 编码与语义**：事件类型、键码/按钮/轴编码完全对齐 Linux `input-event-codes.h`，从驱动到消费端零私有码表翻译。
4. **彻底根治修饰键、Repeat 与卡键问题**：驱动层只产生纯粹物理事件；`inputd` 按设备独立追踪状态、处理断连/溢出合成释放、统一同步硬件 LED；逻辑修饰键与布局映射下沉至公共用户态 Keymap 库。
5. **同时支持 `BATCHED_CHANNEL` 与 `MEMORY_RING` 双传输模式**：同一套 24 字节定长 `na_input_event_t` 布局，驱动侧与客户端侧各自独立协商传输模式，兼顾低频简洁性与高频鼠标/合成器零拷贝吞吐。
6. **面向多 Term 与未来图形合成器（`compositor`）**：将显示权切换事件从输入协议剥离至 `Framebuffer` 协议，并在用户态由 Seat 协调多 VT（多个 `consoled` + `compositor`）的输入焦点与显示权联动切换。

---

## 2. 范围、非目标与废弃清理清单

### 2.1 本期覆盖范围（In Scope）

| 模块 | 覆盖内容 | 优先级 |
| :--- | :--- | :--- |
| 统一事件 ABI 与 NaoIDL | `na_input_event_t`（24B）、`InputDevice`、`InputSeat`、`InputSession`、`InputAdmin`；`Framebuffer` 协议升级（显示权通知）；`VirtioDeviceAccess` 增加设备枚举 `list` | P0 |
| 双传输模式 | 共享内存 SPSC Ring（基于 `MemoryObject` + `naos/libipc` 原子环形缓冲）+ Batched Channel 帧传输 | P0 |
| 内核 PS/2 8042 修复与改造 | 修复 8042 全部 Bug；PS/2 Set 1 → Linux evdev 静态查表；PS/2 鼠标 → `EV_REL` + `BTN_*` + `SYN_REPORT`；内核 `InputDevice` 暴露于 `naos://kernel/input/ps2`；保留 `Ctrl+Alt+F12/F1` debug 切换 | P0 |
| VirtIO-Input 升级 | 支持键盘、鼠标、绝对平板（`EV_KEY` / `EV_REL` / `EV_ABS` / `EV_SYN`）；支持多 VirtIO-Input 设备并发；原生透传 evdev 事件；实现 `statusq` LED 写入 | P0 |
| 用户态 `inputd` 服务 | Rust 服务；汇聚 PS/2 + VirtIO-Input + 动态注册设备；Per-Device 按键追踪与卡键自愈；LED 同步；Seat/Focus 多会话路由；`Ctrl+Alt+F1..F11` 多 VT 切换协调 | P0 |
| Keymap 共享库与 `consoled` | 抽离公共 `naos-keymap`（修饰键聚合、US 布局、死键、NumLock）；`consoled` 改为仅连接 `inputd` + 监听 `Framebuffer` 显示权事件，并支持**鼠标滚轮（`REL_WHEEL`）驱动 scrollback 回滚与终端鼠标上报** | P0 |
| 诊断工具与自动化测试 | 原生 Rust `/bin/evtest`（受限 `MONITOR` 权限）；Linux 单元测试（状态机、防卡键、Ring 并发）+ QEMU 端到端键盘/鼠标/切屏验收 | P1 |

### 2.2 明确非目标（Non-Goals）

- **完整图形合成器（`compositor`）实现**：本期只交付合成器所需的输入协议、多设备指针/绝对坐标、高吞吐 `MEMORY_RING` 与多 Seat 焦点/显存切换原语，不包含窗口合成器本身。
- **USB HID / 蓝牙 / I2C-HID 驱动**：后续新增驱动只需实现 `InputDevice` 协议并向 `inputd` 注册即可无缝接入。
- **复杂国际输入法（IME）与完整 XKB 编译器**：本期 `naos-keymap` 覆盖标准 US 布局、完整修饰键与基础死键，后续可扩展键表文件加载。
- **力反馈（`EV_FF`）与多点触控协议 B（`ABS_MT_*`）手势识别**：事件编码天然兼容 `EV_ABS`，但手势库属于未来合成器/客户端层。

### 2.3 需直接删除的旧代码与废弃定义

| 废弃对象 | 所在路径 | 处理方式 |
| :--- | :--- | :--- |
| 旧协议 `InputEventSource` | `idl/system/input_event_source.naidl` | **直接删除**，替换为新协议族 |
| 旧 ABI 常量 `NA_INPUT_EVENT_KIND_*` | `naos/include/naos/abi.h` | **直接删除**，替换为标准 `NA_EV_*` / `NA_KEY_*` |
| 私有键码枚举 `input::key` | `naos/includes/kernel/input/key.hpp` | **直接删除** |
| `consoled` 重复键码表 `console_key` | `naos/src/usr/consoled/key_input.hpp` | **直接删除**，改为基于 evdev + 公共 keymap |
| 内核旧 `input_event_source` | `naos/includes/kernel/input_event_source.hpp` / `naos/src/kernel/input_event_source.cc` | **重构/替换**为内核 `InputDevice`（PS/2 专用） |
| 内核 `publish_framebuffer_event` | `naos/src/kernel/terminal.cc` | **删除**，迁移至 `Framebuffer` 内核对象直接通知 |
| 内核鼠标光标绘制耦合 | `naos/src/kernel/task/builtin/input_task.cc` 中 `cursor::set_cursor()` | **删除**，鼠标事件经 `InputDevice` 上报用户态 |
| `consoled` 直连双输入源逻辑 | `naos/src/usr/consoled/main.cc` 中 `subscribe_input` / `subscribe_virtio_input` | **删除**，统一只连 `naos://system/input` |

---

## 3. 总体架构与信任边界

```text
┌─────────────────────────────────────────────────────────────────────────────┐
│ 客户端层 (多 Term / 未来合成器 / 调试工具)                                    │
│  ┌──────────────────┐   ┌────────────────────┐   ┌───────────────────────┐  │
│  │ consoled (VT1..) │   │ compositor (VTn)   │   │ evtest (MONITOR 权限) │  │
│  └────────┬─────────┘   └─────────┬──────────┘   └──────────┬────────────┘  │
│           │  InputSeat / InputSession                       │               │
│           │  (BATCHED_CHANNEL 或 MEMORY_RING)               │               │
└───────────┼───────────────────────┼─────────────────────────┼───────────────┘
            └───────────────────────┼─────────────────────────┘
                                    ▼  naos://system/input (客户端面)
                                       naos://system/input/admin (管理/注册面)
┌─────────────────────────────────────────────────────────────────────────────┐
│ inputd (独立 Rust 用户态系统服务，early/system 阶段由 initd 监管)             │
│  ┌──────────────────────┐ ┌────────────────────────┐ ┌───────────────────┐  │
│  │ Device Manager       │ │ Per-Device State &     │ │ Seat & VT Router  │  │
│  │ • 发现 PS/2 & VirtIO │ │   Modifier/LED Sync    │ │ • Active Session  │  │
│  │ • 动态注册 & 热插拔   │ │ • 防卡键合成释放        │ │ • FocusEnter/Leave│  │
│  │ • 能力与轴范围缓存    │ │ • 硬件 LED 回写同步     │ │ • Display 联动切换 │  │
│  └──────────┬───────────┘ └────────────────────────┘ └─────────┬─────────┘  │
└─────────────┼──────────────────────────────────────────────────┼────────────┘
              │ InputDevice (严格单消费者)                        │ Framebuffer
    ┌─────────┴──────────────────────┐                           │ (显示权协调)
    ▼                                ▼                           ▼
┌─────────────────────────┐  ┌─────────────────────────┐  ┌──────────────────┐
│ 内核 PS/2 InputDevice    │  │ virtio-inputd (pcied)   │  │ 内核 Framebuffer │
│ naos://kernel/input/ps2 │  │ naos://system/pci/input │  │ naos://service/  │
│ • 8042 键盘 + 鼠标       │  │ • 支持 0..N 多实例       │  │   framebuffer    │
│ • 保留 Ctrl+Alt+F12/F1  │  │ • 键盘/鼠标/平板原生evdev│  │ • 内核↔用户两态  │
└─────────────────────────┘  └─────────────────────────┘  └──────────────────┘
```

### 3.1 服务 URI 与权限边界

遵循 `AGENTS.md` 中的最小权限与 ServiceDirectory 规范：

| URI | 协议 | 提供方 | 授权对象与权限说明 |
| :--- | :--- | :--- | :--- |
| `naos://kernel/input/ps2` | `InputDevice` | 内核（KernelView） | **仅授权给 `inputd`**；单消费者独占，普通进程不可访问 |
| `naos://system/pci/input` | `VirtioDeviceAccess` | `pcied` | **仅授权给 `inputd`**；枚举并打开所有 `virtio-inputd` 的 `InputDevice` |
| `naos://system/input` | `InputSeat` | `inputd` | 面向显示前端（`consoled`、`compositor` 等）与受权工具；普通会话只收焦点事件，旁路监听须显式授予 `INPUT_RIGHT_MONITOR` |
| `naos://system/input/admin` | `InputAdmin` | `inputd` | 仅授权给特权驱动（动态设备注册）与会话/VT 管理员（焦点切换、全局观测） |
| `naos://service/framebuffer` | `Framebuffer` | 内核（KernelView） | 授权给需要显示权的前端（`consoled`、`compositor`）及可选的显示协调者；受 `NA_DISPLAY_RIGHT_WRITER` 保护 |

### 3.2 为什么底层驱动严格单消费者、上层用 Seat 路由？

- **底层驱动（PS/2、VirtIO-Input）**：`open_stream` 严格 `max_streams = 1`，仅服务 `inputd`。彻底消除无意义的多订阅者广播开销与后台窃听面。
- **上层 `inputd`**：支持任意合理数量的并发 `InputSession`（默认上限 64，可配置），但**同一时刻仅 `active_session` 接收普通输入事件**；其余后台会话处于 `Unfocused` 状态，不消耗事件复制与唤醒开销。只有拥有 `INPUT_RIGHT_MONITOR` 能力的调试会话（如 `evtest`）才会额外接收只读事件镜像。

### 3.3 容错与可选设备行为

- PS/2 与 VirtIO-Input 均为**独立可选源**：无 8042（如纯现代虚拟化/无 legacy PS/2 配置）或无 VirtIO-Input 时，`inputd` 均正常启动；任意单个驱动进程崩溃退出后，`inputd` 立即对该设备执行断连清理（合成释放该设备所有按下键 + 广播 `DeviceRemoved`），其余设备继续工作，待驱动重启后自动重新接入。

---

## 4. 核心数据模型：Linux evdev 统一编码

### 4.1 定长事件结构 `na_input_event_t`（24 字节）

驱动侧、共享内存 Ring、Batched Channel、客户端侧**全部共用同一 24 字节自然对齐二进制布局**（小端序，C/C++/Rust `#[repr(C)]` 零转换）：

```c
// naos/include/naos/input.h (同步导出至 Rust naos-sys / naos-input-abi)
typedef struct na_input_event {
    uint64_t timestamp_ns; // CLOCK_MONOTONIC 纳秒时间戳（由硬件中断/驱动采集）
    uint32_t device_id;    // 驱动侧填 0；inputd 汇聚时填分配的稳定非零设备 ID
    uint16_t type;         // 标准 Linux evdev EV_* (0x00=SYN, 0x01=KEY, 0x02=REL, 0x03=ABS, 0x11=LED)
    uint16_t code;         // 标准 Linux evdev code (KEY_*, BTN_*, REL_*, ABS_*, SYN_*, LED_*)
    int32_t  value;        // 语义值：KEY(0=up,1=down,2=repeat) / REL delta / ABS coord / SYN value
    uint32_t flags;        // 位标志（见下方 NA_INPUT_EVENT_FLAG_*）
} na_input_event_t;        // sizeof == 24, alignof == 8
```

标志位定义（`flags`）：
- `NA_INPUT_EVENT_FLAG_SYNTHETIC = (1u << 0)`：由 `inputd` 合成的事件（如设备断连/`SYN_DROPPED`/失焦时自动补发的按键释放事件），客户端可据此区分物理释放与状态自愈。

### 4.2 标准 Linux evdev 编码常量子集

直接对齐 Linux UAPI `include/uapi/linux/input-event-codes.h`，不自造任何私有码：

| 事件类型 `type` | 常用 `code` | `value` 语义 |
| :--- | :--- | :--- |
| `EV_SYN (0x00)` | `SYN_REPORT (0)`、`SYN_DROPPED (3)` | `0`；`SYN_REPORT` 标志一组原子事件结束；`SYN_DROPPED` 标志此前发生溢出丢包 |
| `EV_KEY (0x01)` | 键盘 `KEY_ESC (1)` .. `KEY_MICMUTE (248)`（含 `KEY_LEFTMETA (125)`、`KEY_RIGHTMETA (126)`）；鼠标按钮 `BTN_LEFT (0x110)`、`BTN_RIGHT (0x111)`、`BTN_MIDDLE (0x112)`、`BTN_SIDE (0x113)`、`BTN_EXTRA (0x114)` | `0` = Release、`1` = Press、`2` = Repeat |
| `EV_REL (0x02)` | `REL_X (0x00)`、`REL_Y (0x01)`、`REL_WHEEL (0x08)`、`REL_HWHEEL (0x06)` | 有符号相对位移；**坐标系对齐 Linux evdev**：`REL_X > 0` 向右，`REL_Y > 0` 向下（注意：PS/2 鼠标原生 Y 轴向上，8042 驱动上报时必须取反 `movement_y = -raw_y`） |
| `EV_ABS (0x03)` | `ABS_X (0x00)`、`ABS_Y (0x01)`、`ABS_PRESSURE (0x18)` | 绝对坐标值，范围由 `InputDeviceInfo.abs_axes` 给出（如 QEMU `virtio-tablet` 为 `[0, 32767]`） |
| `EV_LED (0x11)` | `LED_NUML (0x00)`、`LED_CAPSL (0x01)`、`LED_SCROLLL (0x02)` | `0` = 灭，`1` = 亮 |

### 4.3 PS/2 Set 1 → Linux evdev 映射规范

内核 8042 驱动使用两张固定 128 项静态只读查表完成解码（完全消除私有枚举和 `0x50` 偏移特判）：
- `ps2_set1_to_evdev[128]`：标准 1 字节扫描码直接映射到 Linux evdev `KEY_*`（如 `0x01 → KEY_ESC(1)`、`0x1E → KEY_A(30)`、`0x57 → KEY_F11(87)`、`0x58 → KEY_F12(88)`）。
- `ps2_set1_e0_to_evdev[128]`：`0xE0` 扩展扫描码映射（如 `0xE0 0x1C → KEY_KPENTER(96)`、`0xE0 0x1D → KEY_RIGHTCTRL(97)`、`0xE0 0x38 → KEY_RIGHTALT(100)`、`0xE0 0x47 → KEY_HOME(102)`、`0xE0 0x48 → KEY_UP(103)`、`0xE0 0x4B → KEY_LEFT(105)`、`0xE0 0x4D → KEY_RIGHT(106)`、`0xE0 0x50 → KEY_DOWN(108)`、`0xE0 0x5B → KEY_LEFTMETA(125)`、`0xE0 0x5C → KEY_RIGHTMETA(126)`、`0xE0 0x5D → KEY_COMPOSE(127)`）。
- `0xE1 0x1D 0x45` 序列 → `KEY_PAUSE (119)`；`0xE0 0x2A 0xE0 0x37` → `KEY_SYSRQ (99)`。
- 每次按键上报 `[EV_KEY, EV_SYN(SYN_REPORT)]`；每次 PS/2 鼠标包上报变化的 `[REL_X?, REL_Y?, REL_WHEEL?, BTN_*?, EV_SYN(SYN_REPORT)]`。

---

## 5. 双传输模式详细设计

为同时满足简单客户端的低开发成本与高频鼠标/合成器的低延迟高吞吐，`InputDevice.open_stream` 与 `InputSession.open_event_stream` 均支持在建链时协商以下两种传输模式：

```text
NA_INPUT_TRANSPORT_BATCHED_CHANNEL = 1
NA_INPUT_TRANSPORT_MEMORY_RING     = 2
```

### 5.1 模式 A：`BATCHED_CHANNEL`（批量帧通道）

- **连接产物**：服务端返回一条 raw channel 的 `receiver` 句柄（单向：生产者写、消费者读）。
- **消息帧格式**：每条 channel 消息是一个带 8 字节头的批量帧，后接 `count` 个连续的 `na_input_event_t`（不再逐事件做 Canonical 字段编解码，直接定长紧凑布局）：
  ```c
  typedef struct na_input_batch_header {
      uint32_t magic;    // 0x4E494231 ('NIB1')
      uint16_t kind;     // 0 = EVENT_BATCH, 1 = CONTROL_EVENT
      uint16_t count;    // 当 kind==0 时为 na_input_event_t 数量 (1..64)
  } na_input_batch_header_t; // 8 bytes
  // 紧跟 count * sizeof(na_input_event_t) 字节，最大 8 + 64*24 = 1544 字节
  ```
- **打包策略**：
  - 驱动/服务端将同一帧内直到 `SYN_REPORT` 的所有事件打包为一条消息发送（单次鼠标移动 3~4 条事件 = 1 次 IPC）。
  - 通道容量配置为 `max_messages = requested_frames + 1`（默认上限 128 帧），保留最后 1 个槽位专门用于写入 `SYN_DROPPED` 溢出标记，避免队列满时丢包静默不可见。
- **适用场景**：内核 PS/2 驱动、低频键盘、`consoled`、简易 CLI 工具。

### 5.2 模式 B：`MEMORY_RING`（共享内存 SPSC Ring + 轻量唤醒通道）

遵循 `AGENTS.md` 规范：共享内存通过 `MemoryObject` 直接 `mmap` 到进程地址空间，绝不通过 `MemoryObject.read/write` IPC 拷贝事件。

- **连接产物**：
  1. `ring_memory`：`MemoryObject` capability（生产者映射为可读写，消费者映射为可读写以更新 `read_seq` 和 `notify_armed`；或采用严格双缓存行隔离）。
  2. `control_channel`：轻量 raw channel（用于控制事件通知 + Ring 空→非空唤醒信号）。
- **共享内存二进制布局（页对齐，最小 1 页 4 KiB，最大 64 KiB）**：
  ```c
  // Cacheline 0 (Offset 0..63): 仅元数据与生产者写入字段
  typedef struct na_input_ring_header {
      uint32_t magic;           // 0x4E495231 ('NIR1')
      uint16_t version;         // 1
      uint16_t entry_size;      // 24 (sizeof(na_input_event_t))
      uint32_t capacity;        // 槽位数量，必须为 2 的幂（如 128, 256, 512, 1024）
      uint32_t mask;            // capacity - 1
      _Atomic uint64_t write_seq;       // 生产者单调递增写入序号 (Release 写, Acquire 读)
      _Atomic uint64_t dropped_events;  // 溢出累计丢弃事件数 (Relaxed/Release)
      uint8_t  pad0[32];

      // Cacheline 1 (Offset 64..127): 消费者写入字段（独立缓存行防 false sharing）
      _Atomic uint64_t read_seq;        // 消费者单调递增已读序号 (Release 写, Acquire 读)
      _Atomic uint32_t notify_armed;    // 消费者置 1 表示进入休眠等待唤醒；生产者唤醒前 CAS 清 0
      uint32_t pad1;
      uint8_t  pad2[48];
  } na_input_ring_header_t;     // 固定 128 字节

  // Offset 128 起：na_input_event_t slots[capacity];
  // 1 页 (4096B) 可容纳 capacity = 128 (128 + 128*24 = 3200B <= 4096B)
  // 4 页 (16384B) 可容纳 capacity = 512 (128 + 512*24 = 12416B <= 16384B)
  ```
- **无锁 SPSC 并发与防丢失唤醒协议**：
  - **生产者写入**：
    1. 读 `r = atomic_load_acquire(&hdr->read_seq)`；若 `w - r >= capacity`，递增 `dropped_events` 并标记 `overrun_pending = true`（待有空位时先写一条 `EV_SYN / SYN_DROPPED`）。
    2. 写入 `slots[w & mask] = event`，再执行 `atomic_store_release(&hdr->write_seq, w + 1)`。
    3. 一帧写完（遇到 `SYN_REPORT` 或批尾）后，检查 `atomic_exchange_acq_rel(&hdr->notify_armed, 0) == 1`：仅当为 1 时，向 `control_channel` 发送一条 8 字节 `Wake` 控制帧（`kind = CONTROL_EVENT`, `control_kind = WAKE`）。
  - **消费者排空与休眠**：
    1. 读 `w = atomic_load_acquire(&hdr->write_seq)`；循环读取 `slots[r & mask]` 直到 `r == w`，更新 `atomic_store_release(&hdr->read_seq, r)`。
    2. 准备进入 `epoll` / Tokio 休眠前：先 `atomic_store_release(&hdr->notify_armed, 1)`，**再二次检查** `atomic_load_acquire(&hdr->write_seq) != r`；若已有新数据则清 0 继续读，否则安全阻塞等待 `control_channel` 可读。
  - **零拷贝与低 syscall 收益**：高频 1000Hz 鼠标移动期间，只要消费者处于活跃消费循环中，`notify_armed == 0`，生产者**零 syscall**直接写共享内存；仅空闲恢复时触发 1 次 channel 唤醒。

### 5.3 控制面事件帧（`InputControlEvent`）

在 `InputSession` 上（无论是 `BATCHED_CHANNEL` 的 `kind = CONTROL_EVENT` 帧，还是 `MEMORY_RING` 的 `control_channel`），统一使用 Canonical 编码的 `InputControlEvent` 传递低频状态通知：

- `WAKE (0)`：仅 `MEMORY_RING` 使用，唤醒消费者排空 Ring。
- `DEVICE_ADDED (1)`：新输入设备接入（附带 `device_id`；客户端可按需调用 `get_device_info(device_id)`）。
- `DEVICE_REMOVED (2)`：设备拔出/驱动退出（附带 `device_id`；`inputd` 会先补发该设备所有按下键的合成释放事件，再发 `DEVICE_REMOVED`）。
- `FOCUS_ENTER (3)`：本会话获得输入焦点（附带 `seat_generation`、`led_mask` 及当前仍按下的键码列表 `pressed_keys`）。
- `FOCUS_LEAVE (4)`：本会话失去输入焦点（附带 `seat_generation`；客户端收到后应清空本地逻辑按住状态）。
- `DISPLAY_SUSPEND (5)`：Seat 通知本前端暂停显示并释放 `Framebuffer` 写权（附带 `switch_token`，释放完成后调用 `ack_display_suspend(switch_token)`）。
- `DISPLAY_RESUME (6)`：Seat 通知本前端重新获取 `Framebuffer` 写权并重绘（附带 `switch_token`）。

---

## 6. NaoIDL 协议详细定义

> Scope 编号延续当前 `idl/system/` 最大值 `69`（`NetAdmin`），分配 `70 ~ 73`，不复用已废弃的 `15`。

### 6.1 驱动侧协议：`idl/system/input_device.naidl`（`@scope(70)`）

由内核 PS/2 驱动、`virtio-inputd` 及未来 USB HID 驱动实现，仅授权给 `inputd`。

```idl
library naos.system;

struct InputAbsAxisInfo {
    u16 code @id(1);          // ABS_X, ABS_Y, ...
    u16 reserved @id(2);
    i32 minimum @id(3);
    i32 maximum @id(4);
    i32 fuzz @id(5);
    i32 flat @id(6);
    i32 resolution @id(7);
};

struct InputDeviceInfo {
    u32 bus_type @id(1);          // 1=PS2, 2=VIRTIO, 3=USB, 4=VIRTUAL
    u16 vendor_id @id(2);
    u16 product_id @id(3);
    u16 version @id(4);
    u16 reserved @id(5);
    string<128> name @id(6);
    u64 ev_bits @id(7);           // 支持的 EV_* 位图 (bit 1=EV_KEY, 2=EV_REL, 3=EV_ABS, 17=EV_LED)
    bytes<96> key_bits @id(8);    // KEY_0..KEY_767 位图
    u32 rel_bits @id(9);          // REL_* 位图
    u64 abs_bits @id(10);         // ABS_* 位图
    u32 led_bits @id(11);         // LED_* 位图
    vector<InputAbsAxisInfo, 16> abs_axes @id(12);
};

// 严格单消费者原始输入设备协议（由内核 PS/2、virtio-inputd 等实现）
protocol InputDevice @uuid("c1a48e20-5f3b-4d91-9e6a-2b7d4c8f1070") @revision(1) @features(0) @scope(70) @uapi_name("INPUT_DEVICE") @scope_name("INPUT_DEVICE") {
    method get_info @id(1) @errors(EIO) -> {
        InputDeviceInfo info @id(1);
    };

    // transport_mode: 1 = BATCHED_CHANNEL, 2 = MEMORY_RING
    // capacity: BATCHED_CHANNEL 时为 max_frames (1..128)；MEMORY_RING 时为 ring 槽位数 (2的幂, 64..2048)
    // 返回：
    //   - BATCHED_CHANNEL: stream_channel 承载事件帧，ring_memory 不返回 (actual_resources == 1)
    //   - MEMORY_RING:     stream_channel 为唤醒通道，ring_memory 为共享内存 Ring (actual_resources == 2)
    method open_stream @id(2) @errors(EINVAL, EBUSY, ENOMEM, EIO) {
        u32 transport_mode @id(1);
        u32 capacity @id(2);
    } -> {
        u32 negotiated_mode @id(1);
        u32 negotiated_capacity @id(2);
        handle<resource, transfer, move> stream_channel @id(3);
        optional<handle<memory_object, memory_object_read + memory_object_write + memory_object_map + transfer, move>> ring_memory @id(4);
    };

    // 下行同步硬件 LED 状态（bit 0=NUML, bit 1=CAPSL, bit 2=SCROLLL）
    method set_leds @id(3) @errors(ENOTSUP, EIO) {
        u32 led_mask @id(1);
    } -> {
    };
};
```

### 6.2 客户端入口协议：`idl/system/input_seat.naidl`（`@scope(71)`）

由 `inputd` 发布于 `naos://system/input`。

```idl
library naos.system;

// 会话角色：
//   1 = CONSOLE_VT  (文本终端前端，参与 VT 切换与显示权联动)
//   2 = COMPOSITOR  (图形合成器，参与 VT 切换与显示权联动)
//   3 = MONITOR     (只读旁路监控，如 evtest，需要 INPUT_RIGHT_MONITOR 权限)
protocol InputSeat @uuid("d2b59f31-6a4c-4e02-8f7b-3c8e5d9a2071") @revision(1) @features(0) @scope(71) @uapi_name("INPUT_SEAT") @scope_name("INPUT_SEAT") {
    method open_session @id(1) @errors(EINVAL, EACCES, ENOMEM, EBUSY) {
        u32 role @id(1);
        u32 preferred_vt @id(2);     // 0 表示自动分配；1..11 表示指定 VT 槽位
        string<64> client_name @id(3);
    } -> {
        u32 session_id @id(1);
        u32 assigned_vt @id(2);      // MONITOR 角色返回 0
        handle<input_session, transfer, move> session @id(3);
    };
};
```

### 6.3 客户端会话协议：`idl/system/input_session.naidl`（`@scope(72)`）

每个客户端持有一个独立的 `InputSession` capability，关闭句柄即自动注销会话并清理焦点/VT 槽位。

```idl
library naos.system;

struct InputDeviceSummary {
    u32 device_id @id(1);
    u32 bus_type @id(2);
    u64 ev_bits @id(3);
    string<128> name @id(4);
};

struct InputSessionState {
    u32 session_id @id(1);
    u32 assigned_vt @id(2);
    u32 focused @id(3);           // 1 = 当前活跃焦点
    u32 display_active @id(4);    // 1 = 当前持有显示权
    u32 led_mask @id(5);          // 当前全局锁定键 LED 状态
    u64 seat_generation @id(6);
};

protocol InputSession @uuid("e3c6a042-7b5d-4f13-9a8c-4d9f6e0b3072") @revision(1) @features(0) @scope(72) @uapi_name("INPUT_SESSION") @scope_name("INPUT_SESSION") {
    // 协商并打开输入事件流（支持 BATCHED_CHANNEL 或 MEMORY_RING）
    // ev_mask: 可选的 EV_* 过滤位图；0 表示接收全部事件类型（默认全量）。
    //          例如纯文本前端可按需过滤，或接收 EV_KEY + EV_REL 以支持鼠标滚轮与终端鼠标。
    method open_event_stream @id(1) @errors(EINVAL, EBUSY, ENOMEM) {
        u32 transport_mode @id(1);
        u32 capacity @id(2);
        u64 ev_mask @id(3);
    } -> {
        u32 negotiated_mode @id(1);
        u32 negotiated_capacity @id(2);
        handle<resource, transfer, move> control_channel @id(3);
        optional<handle<memory_object, memory_object_read + memory_object_write + memory_object_map + transfer, move>> ring_memory @id(4);
    };

    method list_devices @id(2) @errors(EIO) -> {
        vector<InputDeviceSummary, 32> devices @id(1);
    };

    method get_device_info @id(3) @errors(ENOENT, EIO) {
        u32 device_id @id(1);
    } -> {
        InputDeviceInfo info @id(1);
    };

    method get_state @id(4) @errors(EIO) -> {
        InputSessionState state @id(1);
    };

    // 响应 DISPLAY_SUSPEND 控制事件：前端在 unmap 并释放 Framebuffer 句柄后调用，
    // 通知 Seat 可以安全地将显示权交给下一个 VT。
    method ack_display_suspend @id(5) @errors(EINVAL) {
        u64 switch_token @id(1);
    } -> {
    };

    // 前端主动请求切换到指定 VT（例如合成器或终端响应用户操作）
    method request_vt_switch @id(6) @errors(EINVAL, ENOENT, EACCES) {
        u32 target_vt @id(1);
    } -> {
    };
};
```

### 6.4 管理与动态注册协议：`idl/system/input_admin.naidl`（`@scope(73)`）

由 `inputd` 发布于 `naos://system/input/admin`，仅授予特权驱动与系统管理员。

```idl
library naos.system;

struct InputSessionSummary {
    u32 session_id @id(1);
    u32 role @id(2);
    u32 assigned_vt @id(3);
    u32 focused @id(4);
    u32 display_active @id(5);
    string<64> client_name @id(6);
};

protocol InputAdmin @uuid("f4d7b153-8c6e-4024-ab9d-5ea07f1c4073") @revision(1) @features(0) @scope(73) @uapi_name("INPUT_ADMIN") @scope_name("INPUT_ADMIN") {
    // 动态注册一个外部 InputDevice（例如未来 USB HID 驱动或测试虚拟设备）
    method register_device @id(1) @rights(input_admin) @errors(EINVAL, ENOMEM, EIO) {
        handle<input_device, transfer, move> device @id(1);
    } -> {
        u32 device_id @id(1);
    };

    method switch_vt @id(2) @rights(input_admin) @errors(EINVAL, ENOENT) {
        u32 target_vt @id(1);
    } -> {
    };

    method list_sessions @id(3) @rights(input_admin) -> {
        vector<InputSessionSummary, 64> sessions @id(1);
    };
};
```

### 6.5 `Framebuffer` 协议升级：`idl/system/framebuffer.naidl`

直接升级 `Framebuffer`（不保留旧的 `InputEventSource` 侧信道），让显示权控制归位：

```idl
library naos.system;

struct FramebufferInfo {
    u64 width @id(1);
    u64 height @id(2);
    u64 pitch @id(3);
    u64 bpp @id(4);
    u64 type @id(5);
    u64 smem_bytes @id(6);
};

// DisplayEvent 通过 watch_ownership 返回的 raw channel 发送：
//   kind = 1: KERNEL_PREEMPT (内核切入 debug console，用户态必须尽快释放 framebuffer 写权)
//   kind = 2: KERNEL_RESTORE (内核退出 debug console，用户态可重新获取 framebuffer 写权)
struct FramebufferOwnershipEvent {
    u64 generation @id(1);
    u32 kind @id(2);
    u32 reserved @id(3);
};

protocol Framebuffer @uuid("2fd638b9-eea9-450a-83f3-7895497fe0f1") @revision(2) @features(0) @scope(23) @uapi_name("FRAMEBUFFER") @scope_name("FRAMEBUFFER") {
    // 获取当前物理显存 MemoryObject（内核仍保持单写者语义：同一时刻仅一个用户态前端持有写权，
    // 关闭该 MemoryObject 句柄即归还写权；若内核处于 debug console 态则返回 EBUSY）。
    method get @id(1) @rights(display_writer) @errors(EBUSY, EIO) -> {
        FramebufferInfo info @id(1);
        handle<memory_object, memory_object_read + memory_object_write + memory_object_map + transfer, move> framebuffer @id(2);
    };

    // 订阅内核↔用户态显示权抢占/恢复事件（供 inputd 的 Seat 协调器或单前端直接监听）。
    method subscribe_ownership @id(2) @rights(display_writer) @errors(EBUSY, ENOMEM) -> {
        u64 current_generation @id(1);
        u32 user_enabled @id(2);
        handle<resource, transfer, move> events @id(3);
    };
};
```

### 6.6 `VirtioDeviceAccess` 补齐多实例枚举：`idl/system/virtio_device_access.naidl`

当前 `VirtioDeviceAccess` 只有 `open(index)`，无法知道设备数量与各槽位状态。新增 `list` 方法：

```idl
struct VirtioDeviceSlot {
    u32 index @id(1);
    u32 online @id(2);
};

protocol VirtioDeviceAccess @uuid("a8b0be2f-68f8-4b2b-95ab-05533bd6ef10") @revision(2) @features(0) @scope(55) @uapi_name("VIRTIO_DEVICE_ACCESS") @scope_name("VIRTIO_DEVICE_ACCESS") {
    method open @id(1) @errors(ENODEV, EIO, EACCES) {
        u32 index @id(1);
    } -> {
        u64 generation @id(1);
        handle<resource, transfer, move> endpoint @id(2);
    };

    method list @id(2) -> {
        u64 generation @id(1);
        vector<VirtioDeviceSlot, 32> slots @id(2);
    };
};
```

---

## 7. 修饰键、Repeat、LED 与防卡键状态机

### 7.1 职责彻底分层

1. **驱动层（内核 PS/2、`virtio-inputd`）**：
   - **严禁计算 `modifiers`、严禁处理 CapsLock/NumLock/Keymap**。
   - **PS/2 Repeat 归一化**：8042 驱动在解码层维护一张 256-bit 的硬件按键位图：
     - 收到 Make code 且位图为 0 → 置 1，发 `EV_KEY(code, value = 1)`；
     - 收到 Make code 且位图为 1 → 发 `EV_KEY(code, value = 2)`（与 VirtIO `REPEAT` 语义完全对齐）；
     - 收到 Break code → 清 0，发 `EV_KEY(code, value = 0)`；
     - 缓冲区溢出时清零硬件扫描状态，并向 `inputd` 发送 `EV_SYN(SYN_DROPPED)`。
2. **汇聚层（`inputd`）**：
   - **Per-Device 按键位图**：每个 `device_id` 独立维护 `pressed: BitSet<768>`。
   - **跨设备引用计数**：维护全局 `key_refcount: [u8; 768]`，仅在某键从 `0 → 1` 时视为逻辑按下、从 `1 → 0` 时视为逻辑释放；设备 A 与设备 B 同时按住 `KEY_LEFTSHIFT` 时，释放设备 A 不会误释放 Shift。
   - **断连 / 溢出自愈（杜绝卡键）**：
     - 收到某设备的 `SYN_DROPPED` 或设备断连时，`inputd` 遍历该设备的 `pressed` 位图，为所有置位键生成 `EV_KEY(device_id, code, value = 0, flags = SYNTHETIC)` + `EV_SYN(SYN_REPORT)`，清空该设备位图并扣减引用计数。
   - **全局 Lock 键与 LED 下行同步**：
     - 仅在 `EV_KEY` 且 `value == 1`（**严格忽略 `value == 2` Repeat**）时翻转 `LED_CAPSL` / `LED_NUML` / `LED_SCROLLL`；
     - 每次 LED 掩码变化时，异步向所有支持 `EV_LED` 的在线 `InputDevice` 调用 `set_leds(led_mask)`（内核 8042 发 `0xED` 命令，VirtIO-Input 通过 `statusq` 写 `EV_LED` 事件）。
3. **消费层（共享库 `naos-keymap`）**：
   - 将原 `consoled/main.cc` 中的 US 字符表、修饰键逻辑、死键组合、NumLock 小键盘导航抽离为独立库（Rust + C ABI 或纯 C++ 头文件/Rust crate，供 `consoled` 和未来 `compositor` 复用）。
   - **左右修饰键独立追踪**：分别记录 `left_shift / right_shift`、`left_ctrl / right_ctrl`、`left_alt / right_alt`、`left_meta / right_meta`；仅当左右均释放时对应逻辑修饰位才清零。
   - **焦点同步**：收到 `FocusEnter` 时根据附带的 `pressed_keys` 和 `led_mask` 初始化本地状态；收到 `FocusLeave` 时清空所有本地按住状态。

---

## 8. 多 Term / Compositor 与内核 Debug 联动切换

### 8.1 VT 编号规划

- **VT 1 ~ VT 11**：用户态显示前端槽位（例如 VT1 = `consoled` 主终端，VT2 = 备用 `consoled`，VT3 = 未来 `compositor`）。
- **VT 12（内核态）**：内核 Debug Console（保留在内核中，通过 PS/2 `Ctrl+Alt+F12` 切入、`Ctrl+Alt+F1` 切回；严格要求同时按住 Ctrl + Alt，避免误触应用自身的 `Ctrl+F12` / `Ctrl+F1`）。

### 8.2 用户态多 VT 切换时序（`Ctrl+Alt+F1..F11`）

当用户在任意键盘（PS/2 或 VirtIO）按下 `Ctrl+Alt+Fn`（`n ∈ [1..11]`）且目标 VT 存在已注册会话时：

1. `inputd` 拦截该组合键（不下发给前端），生成递增的 `switch_token`。
2. **挂起旧会话**：向旧活跃会话发送 `FOCUS_LEAVE` + `DISPLAY_SUSPEND(switch_token)`，启动 250ms 定时器。
3. 旧前端收到 `DISPLAY_SUSPEND` 后，停止渲染、unmap 并关闭持有的 `Framebuffer` `MemoryObject` 句柄（内核立即释放 `framebuffer_user_writer`），随后调用 `ack_display_suspend(switch_token)`。
4. **激活新会话**：收到 `ack_display_suspend`（或 250ms 超时）后，`inputd` 将 `active_session` 切到目标 VT，向新会话发送 `DISPLAY_RESUME(switch_token)` + `FOCUS_ENTER(pressed_keys, led_mask)`。
5. 新前端收到 `DISPLAY_RESUME` 后，调用 `Framebuffer.get()` 重新映射显存并触发全屏重绘。

### 8.3 内核 Debug Console 抢占与恢复（PS/2 `Ctrl+Alt+F12` / `Ctrl+Alt+F1`）

- `inputd` 启动时订阅 `Framebuffer.subscribe_ownership()`：
  - **切入内核 Debug（`Ctrl+Alt+F12`）**：内核 8042/input 路径触发 `switch_term(kernel_console_index)` → 内核立即通过 `Framebuffer` 推送 `KERNEL_PREEMPT`（并暂停转发 PS/2 输入，发一个 `SYN_DROPPED` 释放内核侧状态）→ `inputd` 收到 `KERNEL_PREEMPT` 后向当前活跃的用户态 VT 发送 `FOCUS_LEAVE` + `DISPLAY_SUSPEND` → 前端释放显存（或 250ms 后内核强制收回），内核控制台接管屏幕。
  - **切回用户态（`Ctrl+Alt+F1`）**：内核推送 `KERNEL_RESTORE` → `inputd` 收到后自动向此前活跃的那个用户态 VT（无论是 VT1 的 `consoled` 还是 VT3 的 `compositor`）发送 `DISPLAY_RESUME` + `FOCUS_ENTER`，恢复显示与输入。

---

## 9. 内核 8042 驱动修复清单

在阶段 1 一并修复 [8042.cc](file:///home/fox/code/naos/naos/src/kernel/arch/dev/serial/8042.cc) 中的现存缺陷：

1. **修复端口自检传参错误**（`8042.cc:332-343`）：`test_device_8042(0xAB)` / `test_device_8042(0xA9)` 改为 `test_device_8042(0)` / `test_device_8042(1)`。
2. **修复鼠标中断缓冲区并发竞争**（`8042.cc:711`）：`mouse_device::on_interrupt` 写 `buffer` 时加上 `buffer_lock` 保护，并引入 `buffer_overflow` 标记在溢出时丢弃残包重同步（对齐键盘路径）。
3. **修复鼠标 tasklet 持锁回调死锁风险**（`8042.cc:722-731`）：先在 `io_list_lock` 内移出待完成请求，解锁后再调用 `io::completion()`。
4. **修复 `cleanup()` 错误释放内存**（`8042.cc:510, 819`）：删除对未设置的 `dev->get_user_data()` 的 `Delete`。
5. **修复键盘 tasklet 吞吐瓶颈**：`kb_device::run_tasklet` 改为循环排空环形缓冲，直至无待处理请求或缓冲为空。
6. **移除无用的双线程阻塞 IO 轮询**（可选优化，推荐实施）：内核 PS/2 键盘与鼠标 tasklet 解码出 `na_input_event_t` 帧后，可直接推送给内核 `ps2_input_device`（带自旋锁保护的发送队列/ring），消除原 `input_task` 为 8042 维护的两条常驻实时线程及 `io::request_t` 往返开销；PS/2 `Ctrl+Alt+F12 / Ctrl+Alt+F1` 紧急拦截直接在键盘解码出口完成。

---

## 10. 实施里程碑与验收标准

### M1：协议定义、内核 8042 修复与 `Framebuffer` 显示权剥离
- 新增 `naos/include/naos/input.h`（`na_input_event_t`、Linux evdev 常量、Batch/Ring 头部定义）。
- 新增 `idl/system/input_device.naidl`、`input_seat.naidl`、`input_session.naidl`、`input_admin.naidl`；升级 `framebuffer.naidl` 与 `virtio_device_access.naidl`；**删除 `input_event_source.naidl` 与 `NA_INPUT_EVENT_KIND_*`**。
- 修复内核 8042 全部 Bug，切到 Linux evdev 映射与 PS/2 鼠标事件上报，发布内核 `naos://kernel/input/ps2`（同时支持 `BATCHED_CHANNEL` 与 `MEMORY_RING`）。
- 升级内核 `Framebuffer` 实现 `subscribe_ownership`，移除 `terminal.cc` 中对输入通道的依赖。

### M2：VirtIO-Input 多设备与全事件升级
- `pcied` 的 [optional.rs](file:///home/fox/code/naos/naos/src/usr/rust/pcied/src/service/optional.rs) 实现 `VirtioDeviceAccess.list()`。
- `virtio_input.rs` 切换实现 `InputDevice` 协议：
  - 接受任意支持 `EV_KEY` / `EV_REL` / `EV_ABS` 的 VirtIO-Input 设备（键盘、鼠标、绝对平板）；
  - 查询 `ID_NAME`、`ID_DEVIDS`、`EV_BITS`、`ABS_INFO` 填充 `InputDeviceInfo`；
  - 直接透传原生 evdev 事件（含时间戳与 `SYN_REPORT`），删除 `KeyTranslator` 与 `evdev_to_naos_key`；
  - 实现 `BATCHED_CHANNEL` 与 `MEMORY_RING` 双模式以及 `statusq` LED 写入。

### M3：用户态 `inputd` 服务与 `consoled` 迁移
- 新增 Rust 服务 `naos/src/usr/rust/inputd`（接入 `initd-config/services.toml`）：
  - 汇聚 `naos://kernel/input/ps2` + `naos://system/pci/input` 全部实例 + `InputAdmin.register_device`；
  - 实现 Per-Device 按键追踪、跨设备引用计数、`SYN_DROPPED`/断连防卡键合成释放、全局 LED 同步；
  - 实现多会话 Seat/Focus 路由、多 VT（`Ctrl+Alt+F1..F11`）显示权联动、以及内核 `Framebuffer` `KERNEL_PREEMPT/RESTORE` 协同。
- 抽离共享 keymap 逻辑，重构 `consoled` 为仅连 `naos://system/input`（删除 `key_input.hpp` 与双输入源硬编码），并接入 `EV_REL / REL_WHEEL`：
  - **主屏回滚**：`REL_WHEEL`（正向向上、负向向下，默认每格 3 行）驱动 `consoled` 已有的 `scrollback_store` 视口上下滚动；按键输入时自动回到最新底部；
  - **TUI 鼠标上报**：当 `libvterm` 处于应用请求鼠标模式（如 `naos-top` / 全屏 TUI）时，通过 `vterm_mouse_button` 将滚轮转发为鼠标 button 4/5 事件。

### M4：诊断工具与端到端验收
- 提供 `/bin/evtest`（通过 `MONITOR` 会话实时打印多设备 evdev 事件，支持选择 `BATCHED_CHANNEL` 或 `MEMORY_RING` 验证）。
- **Linux 预检测试**（`cargo test --locked --workspace`）：
  - `MEMORY_RING` 无锁 SPSC 并发压测、绕回、溢出 `SYN_DROPPED` 与防丢失唤醒单测；
  - `inputd` 状态机单测：多键盘同按 Shift 不早释、设备断连/溢出自动合成释放、Repeat 不翻转 CapsLock、Focus 切换与显示权超时收回。
- **NaOS QEMU 端到端验收**：
  - 同时挂载 PS/2（键盘+鼠标）+ `virtio-keyboard-pci` + `virtio-mouse-pci` + `virtio-tablet-pci`；
  - 验证键盘输入、组合键（含 `Ctrl+C` / 方向键 / Meta / CapsLock LED 同步）、鼠标相对位移与绝对平板坐标、`evtest` 输出；
  - 验证 `Ctrl+Alt+F12` / `Ctrl+Alt+F1` 内核 debug 切屏恢复无卡键，以及多 `consoled` VT 切换（`Ctrl+Alt+F1 / F2`）显存与焦点联动正常；
  - 验证杀掉单个 `virtio-inputd` 进程后无卡键且其余设备继续正常服务。
