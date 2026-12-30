# ADR：NaOS 用户态图形子系统与现代 2D 显示栈

- 状态：Accepted（已实施 — Phase 1–2：2D 显示后端、用户态合成器与鼠标指针；Phase 3–6 / 3D Venus 留作后续演进）
- 日期：2026-12-30
- 适用范围：NaOS x86-64 内核 PAT Write-Combining 映射原语、用户态 2D 显示驱动（`pcied`/`virtio-gpu` 2D 与 `SimpleFB` 回退）、用户态 2D 窗口合成器（`displayd`）、NaoIDL 显示与窗口协议（`DisplayDevice` / `DisplayCompositor` / `DisplaySurface`）及鼠标指针合成/硬件光标支持

> **实施摘要（2026-12-30）**：
> - **内核最小增量**：在 `naos/src/kernel/arch/paging_bootstrap_ops.cc` 初始化 x86-64 `IA32_PAT`（PA4 = Write-Combining），并在 `abi.h`、`naos-sys`、`mm/vm` 与 `syscall/data_plane.cc` 实现 `NA_MEMORY_MAP_WRITE_COMBINING`（仅允许物理设备/帧缓冲映射）。
> - **NaoIDL 协议**：落地 `idl/system/fragments/display_types.naidl`、`idl/system/display_device.naidl`（`@scope(90)`）、`idl/system/display_compositor.naidl`（`@scope(91)`）与 `idl/system/display_surface.naidl`（`@scope(92)`），并在 `initd-config` 注册。
> - **VirtIO-GPU 2D 驱动**：在 `naos/src/usr/rust/pcied/src/virtio_gpu.rs` 实现现代 VirtIO-GPU（`0x1AF4:0x1050`）2D 扫描输出（`controlq`）与硬件光标（`cursorq`），通过 `naos://system/pci/gpu` 发布。
> - **合成器与鼠标指针（`displayd`）**：新增 `naos/src/usr/rust/displayd`（安装为 `/bin/sys/displayd`，发布 `naos://system/display`），支持 VirtIO-GPU 2D（硬件光标）与 SimpleFB（PAT WC + VT2 懒获取/释放 + 软件箭头光标）自动切换、Z-order 场景图、脏矩形去重合并、ARGB8888 Alpha 混合、窗口标题栏拖动与剪贴板，以及 `inputd` VT2 鼠标/键盘与 `DISPLAY_SUSPEND`/`DISPLAY_RESUME` 协同；附带 `/bin/display-smoke` 验收与演示程序。
> - **QEMU 启动参数**：`util/run.py` 新增 `--gpu <simplefb|virtio-2d|virtio-vga>`。
> - **未实施范围**：3D / Venus（Vulkan）、`SyncFence`、`GpuDevice` 及 Phase 3–6 外部生态兼容不在本次交付范围内。
- 关联文档：
  - [总体架构](ARCHITECTURE.md)
  - [用户态输入子系统重构 ADR](USERSPACE_INPUT_ADR.md)
  - [用户态 VirtIO 驱动与 P0 交付 ADR](USERSPACE_VIRTIO_ADR.md)
  - [用户态 ACPI / PCIe 与 IOMMU ADR](USERSPACE_ACPI_PCI_ADR.md)
  - [MemoryObject 跨进程共享 ADR](MEMORY_OBJECT_SHARING_ADR.md)
  - [原生对象与能力边界 ADR](OBJECT_CALL_ADR.md)
  - [Rust Userspace 生态与标准库补全 PRD](RUST_USERSPACE_ECOSYSTEM_PRD.md)

---

## 1. 背景与目标

### 1.1 现有底座盘点

NaOS 目前已经具备建设现代用户态图形子系统所需的绝大多数底层基础设施：

1. **统一输入与 Seat/VT 协调已落地**：[`USERSPACE_INPUT_ADR.md`](USERSPACE_INPUT_ADR.md) 已交付 `inputd`（[`naos/src/usr/rust/inputd`](../naos/src/usr/rust/inputd)），支持内核 PS/2 与用户态 VirtIO-Input（及规划中的 USB HID）汇聚、标准 Linux evdev 事件编码、`MEMORY_RING` 高频零拷贝指针/键盘流，以及 [`InputSeat`](../idl/system/input_seat.naidl) / [`InputSession`](../idl/system/input_session.naidl) 的多 VT 焦点与显示权交接（`ack_display_suspend` / `request_vt_switch`）。
2. **基础线性帧缓冲与显示权抢占已就绪**：内核 [`framebuffer_service.cc`](../naos/src/kernel/dev/framebuffer_service.cc) 通过 [`Framebuffer`](../idl/system/framebuffer.naidl)（`naos://service/framebuffer`）向单写者暴露 `MemoryObject` 与 `subscribe_ownership`（内核调试终端 ↔ 用户态两态切换）。
3. **用户态 PCIe / IOMMU / VirtIO 驱动框架成熟**：`pcied` 已通过 `PciFunction::grant_driver` 提供受 IOMMU 保护的 BAR 映射、DMA 域与 MSI-X 中断，并已落地 `virtio-blk` / `virtio-net` / `virtio-console` / `virtio-input`。
4. **跨进程零拷贝数据面与 Rust 用户态生态就绪**：`MemoryObject` 已支持 `NA_MEMORY_MAP_SHARED` 物理页共享，配合 `naos/libipc`、`servicekit`、NaoIDL、`udsd`、`ld-naos`/`dlopen` 及 `rust-naos` 原生 `std`/Tokio，足以支撑高性能用户态图形服务。

### 1.2 当前核心缺口

- **显示层仍停留在静态裸帧缓冲**：缺少模式设置（分辨率/刷新率切换）、VSync 帧同步、脏矩形局部刷新、硬件光标与多显示器抽象；内核 `NA_MEMORY_MAP_*` 尚无 Write-Combining（WC）缓存属性，软件直写 MMIO 显存带宽受限。
- **缺少合成器与原生窗口系统**：当前仅支持独占全屏的 `consoled`，无法支持多图形进程共存、离屏缓冲零拷贝合成、窗口管理、鼠标指针合成与剪贴板交互。
- **缺少 2D 渲染、字体排版与 GUI 基础栈**：没有统一的客户端图形 SDK、矢量/文本排版能力与桌面 Shell。
- **缺少硬件 GPU 加速与显式同步通路**：尚未实现 `virtio-gpu`（2D / `RESOURCE_BLOB` / Venus Vulkan）、跨进程 GPU Buffer 句柄与显式 Fence 同步。

### 1.3 与现有文档的边界划分

- **输入与键位映射**：复用 [`USERSPACE_INPUT_ADR.md`](USERSPACE_INPUT_ADR.md) 的 `InputSeat` / `InputSession` 与 `naos-keymap`；本 PRD 不修改内核 PS/2 或 `inputd` 的底层事件编码，仅由合成器作为独立 VT 会话接入。
- **内核就绪模型**：所有 VSync、Fence 与窗口事件通知严格遵守 `epoll`-only 边界，不新增内核 `wait_many` 或 `select` 类系统调用。
- **能力与服务发现**：所有显示设备、合成器、截屏与 GPU 接口均通过 `ServiceDirectory` URI 发布与按最小权限授权，不新增服务专属 bootstrap 能力。

### 1.4 核心设计原则与演进策略

> **架构一步到位（面向现代零拷贝与 Venus/Vulkan），工程分步交付（2D 先行，零返工）。**

1. **跳过老旧 VirGL，硬件加速直奔 Venus（Vulkan）**：VirtIO 规范中 Vulkan 运行在 `virtio-gpu` 的 `VIRTIO_GPU_CAPSET_VENUS` 上下文内（而非独立设备）。驱动与合成器协议从第一天起按现代 `RESOURCE_BLOB` + 显式 Fence + 零拷贝 Buffer Handle 抽象设计；但工程上**先交付 `virtio-gpu` 2D + 软件合成器**快速跑通完整桌面与窗口系统，再增量打开 PCI Shared Memory BAR、`CONTEXT_INIT` 与 Mesa Venus ICD 移植，避免前期被 Mesa 移植阻塞而长期看不到画面。
2. **永远保留无 GPU 回退路径**：`SimpleFB`（包装 `naos://service/framebuffer`）与软件合成器是无头 CI、无 GPU 宿主机及 UEFI GOP 真机引导的永久降级保障。
3. **纯用户态图形栈**：驱动（`virtio-gpud`）、合成器（`displayd`）、渲染与桌面全部运行在受能力与 IOMMU 隔离的用户态进程中，内核只提供最小内存映射属性、物理设备授权与同步原语。

---

## 2. 产品需求与分期规划（PRD）

### 2.1 分期范围与验收标准

| 阶段 | 优先级 | 范围与核心交付项 | 验收标准 |
| :--- | :--- | :--- | :--- |
| **Phase 1**<br>显示后端抽象与 `virtio-gpu` 2D | **P0** | - **内核最小增量**：在 [`abi.h`](../naos/include/naos/abi.h) 与 VM 层新增 `NA_MEMORY_MAP_WRITE_COMBINING`（PAT WC 缓存属性）<br>- **统一显示协议（NaoIDL）**：定义 `DisplayDevice`、`DisplayOutput`（输出枚举、模式设置、双缓冲/Flip、Damage Rect、VSync 帧信号、硬件光标）<br>- **SimpleFB 适配后端**：包装 `naos://service/framebuffer`，提供 WC 映射、定时器 VSync 节拍与局部刷写<br>- **`virtio-gpud` 2D 驱动**：在 `pcied` 注册 `virtio-gpu-pci` / `virtio-vga`（`0x1AF4:0x1050`），实现 `controlq`/`cursorq`、Fence 完成通知、`GET_DISPLAY_INFO`、`RESOURCE_CREATE_2D`、`ATTACH_BACKING`、`TRANSFER_TO_HOST_2D`、`SET_SCANOUT`、`RESOURCE_FLUSH`、`UPDATE_CURSOR` 及可选 `RESOURCE_BLOB`/`SET_SCANOUT_BLOB`<br>- **`util/run.py` 支持**：新增 `--gpu <simplefb\|virtio-2d\|virtio-vga\|virtio-venus>` 与 Q35 SSDT BAR 窗口配置 | 1. Linux `cargo test --locked --workspace` 通过 VirtIO-GPU 命令编解码、Fence 状态机、资源池与模式表单测；<br>2. NaOS QEMU（Q35 + IOMMU + `virtio-vga` / `virtio-gpu-pci`）下零 DMA fault 启动，`display-smoke` 能在动态切换分辨率（如 `1024x768` → `1280x720`）后稳定以 60Hz 绘制测试图案并移动硬件光标；<br>3. SimpleFB 回退路径在同一套 `DisplayDevice` 协议下通过相同验收。 |
| **Phase 2（MVP 图形系统）**<br>用户态合成器与原生窗口协议 | **P0** | - **原生窗口协议（NaoIDL）**：发布 `naos://system/display`，定义 `DisplayCompositor`、`Surface`、`Toplevel`、`Popup`、`Cursor`、`WindowInput`、`DataExchange`（剪贴板/拖拽）<br>- **零拷贝缓冲生命周期**：客户端通过共享 `MemoryObject` 提交像素缓冲，实现 **Attach + Damage + Commit + Frame Callback + Release** 双/三缓冲闭环<br>- **合成器服务 `displayd`（Rust）**：作为独立 VT（如 VT2）接入 `inputd`（消费 `MEMORY_RING` 鼠标/键盘事件），实现场景图、Z-order、脏矩形合并与裁剪、Alpha 混合、窗口移动/缩放/焦点路由、软件/硬件光标及 `Ctrl+Alt+F1/F2` 与 `consoled` 的显示权平滑交接<br>- **渲染器解耦**：内部抽象 `CompositorBackend` Trait，Phase 2 交付纯 CPU `SoftwareRenderer` | 1. Linux 单测覆盖场景图 Z-order、Damage 矩形合并/裁剪、双缓冲 Release 时序、焦点与指针命中测试（Hit-Test）；<br>2. NaOS QEMU 下同时启动多个独立图形客户端进程（测试绘制程序 + 基础图形窗口），支持鼠标拖动窗口、半透明叠加、键盘焦点切换、滚轮与剪贴板读写；<br>3. `Ctrl+Alt+F1` ↔ `Ctrl+Alt+F2` 往返切换 10 次以上无花屏、无卡键，`Ctrl+Alt+F12` 内核调试终端仍正常接管。 |
| **Phase 3（可用桌面）**<br>2D 图形、字体排版与基础桌面 Shell | **P1** | - **客户端图形 SDK（`naos-gfx`）**：封装窗口协议、共享 `MemoryObject` Buffer Pool、Tokio/`epoll` 事件循环与 `naos-keymap` 键盘翻译<br>- **2D 矢量与字体栈**：集成纯 CPU 2D 光栅化（`tiny-skia` / `vello_cpu`）与字体发现/文本排版（`cosmic-text` / `swash`，支持 UTF-8、CJK、抗锯齿与基础 HiDPI 缩放）<br>- **桌面 Shell（`naos-shell`）**：顶栏/任务栏、应用启动器、窗口装饰（SSD 或 CSD 约定）、壁纸与基础锁屏<br>- **首批原生 GUI 应用**：图形终端（对接 `ttyd`）、图形版系统监控（复用 `naos-obs`）、基础文件管理器 | 1. Linux 单测覆盖 Buffer Pool 复用与回收、HiDPI 坐标换算与基础排版布局；<br>2. NaOS QEMU 图形模式下可直接启动 `naos-shell`，打开图形终端运行 `/bin/sh` 与常用命令，中英文文本渲染清晰无乱码，窗口缩放/关闭流畅无内存泄漏。 |
| **Phase 4**<br>显式同步原语与 Venus（Vulkan）硬件加速 | **P1** | - **显式同步原语**：引入 `SyncFence` / `SyncTimeline`（跨进程 Capability，以标准 `epoll` 就绪事件通知，不新增 `wait_many`），打通客户端 ↔ 合成器 ↔ GPU 的零拷贝同步<br>- **`virtio-gpud` 升级 Venus**：在 `pcied` 与 `virtio-gpud` 中补齐 64-bit PCI Shared Memory BAR（`VIRTIO_PCI_CAP_SHARED_MEMORY_CFG`）映射、`VIRTIO_GPU_F_RESOURCE_BLOB`、`VIRTIO_GPU_F_CONTEXT_INIT`（`VIRTIO_GPU_CAPSET_VENUS`）与 `SUBMIT_3D`，对外发布受限 GPU 服务 `naos://system/gpu`<br>- **跨进程 GPU Buffer**：扩展缓冲句柄支持 GPU Blob 零拷贝导入合成器<br>- **合成器硬件加速升级**：新增 `VulkanRenderer` 后端与全屏 **Direct Scanout（全屏直通）** | 1. Linux 单测覆盖 `SyncFence`/Timeline 状态机与 `virtio-gpu` Blob/Context 命令编码；<br>2. NaOS QEMU（`virtio-gpu-gl-pci,blob=true,venus=true`）下成功初始化 Venus 上下文并提交基础计算/渲染命令，Fence 同步无竞态；<br>3. `displayd` 在 Vulkan 后端下高分辨率多窗口合成帧率稳定，CPU 占用较软件合成显著下降；无 Venus 环境自动无感回退至 Phase 2 软件后端。 |
| **Phase 5**<br>标准图形 API 与外部生态兼容 | **P2** | - **Rust 图形生态后端**：为 `winit` + `softbuffer` / `wgpu` 提供 NaOS 后端，解锁 `egui` / `iced` / `slint` 等 Rust GUI 框架<br>- **Mesa 移植（Vulkan / GLES）**：交叉编译移植 Mesa（优先 `virtio-vulkan` Venus ICD 与 `llvmpipe` 软渲染，以及可选 Zink OpenGL-over-Vulkan），提供标准 Vulkan / EGL / OpenGL ES 动态库（依赖 `ld-naos`/`dlopen`）<br>- **C/C++ 与协议桥接（按需）**：移植 SDL3（或 SDL2）NaOS 后端；可选基于 `udsd` 实现轻量 `wayland-bridge` 将标准 Wayland 客户端协议翻译为 `naos://system/display` | 1. 至少 1 个基于 `winit`+`softbuffer`/`wgpu` 的第三方 Rust GUI 示例在 NaOS 图形桌面正常运行；<br>2. Vulkan 基础三角形/Cube 示例通过 Mesa Venus（或 `llvmpipe`）在 NaOS 上正确渲染并上屏。 |
| **Phase 6**<br>安全硬化、高级特性与真机 GPU 扩展 | **P2** | - **安全隔离与容错**：严格实施最小权限（截屏/录屏独立受限 URI `naos://system/display/capture`）、无响应客户端检测与回收、GPU Hang 重置、合成器崩溃重启恢复<br>- **高级桌面特性**：多显示器（Multi-head）与热插拔、混合 DPI 与分数缩放、IME 输入法协议、零拷贝视频播放、无障碍接口<br>- **真机显卡驱动**：基于 `pcied` + IOMMU 框架，逐步扩展真机模式设置与 GPU 驱动（如 Intel i915/Xe 或 AMD） | 1. 普通客户端无法窃取其他窗口像素或全局输入；杀死客户端进程后合成器自动回收其全部 Surface 与显存，无泄漏；<br>2. 多显示器/热插拔与分数缩放场景通过专项验证。 |

### 2.2 非目标（Out of Scope）

- **不实现历史 VirGL 3D 驱动栈**：硬件 3D 路线直接面向 **Venus（Vulkan）**，避免同时维护两套复杂 3D 虚拟化协议（OpenGL 需求后续通过 Zink 或软件光栅满足）。
- **不在内核实现任何窗口管理、2D 渲染、字体排版或 GPU 命令解析**：内核仅负责物理资源/IOMMU 授权、`MemoryObject` 映射属性（WC）及同步原语。
- **不直接把 Linux DRM/KMS `ioctl` 或 X11 作为 NaOS 原生 ABI**：所有原生系统协议均使用 NaoIDL + Capability 模型定义（外部生态兼容放在用户态库或桥接层）。
- **不在 Phase 1–3 强绑定真实物理显卡专有驱动**：前期以 `virtio-gpu` + `SimpleFB`（UEFI GOP / Multiboot2）覆盖全部虚拟化与真机基础显示需求。

### 2.3 非功能性需求

- **IOMMU 严格隔离（Fail-Closed）**：`virtio-gpud` 的 Virtqueue、命令/响应缓冲、2D/Blob 扫描缓冲全部通过 `PciDmaDomain` 映射，按最小方向授权；任何 DMA Fault 必须记录诊断并安全隔离设备。
- **有界资源与显存配额**：单客户端最大 Surface 数量、单 Surface 最大尺寸/缓冲个数（默认上限 4 个缓冲/Surface）、共享内存总配额均在 `displayd` 服务端显式限制，防止恶意客户端耗尽物理内存。
- **最小权限与防窃听/防截屏**：普通应用只能获得 `naos://system/display` 的客户端窗口创建权限，无法读取其他客户端 Surface、无法监听非焦点窗口输入；截屏、录屏、全局快捷键仅通过独立受限 URI 授权给系统 Shell 或授权工具。
- **无头 CI 可测性**：Phase 1–3 的核心逻辑（协议、场景图、Damage 裁剪、软件渲染）必须在 Linux 宿主机通过 `cargo test --locked --workspace` 覆盖，且 `displayd` 需支持 Headless/离屏截图验证模式，便于 QEMU `-n` + `vcon.py` 自动化验收。
- **显存映射一致性与无撕裂**：页面翻转（Page Flip）或 `RESOURCE_FLUSH` 必须在客户端完成写入并通过 Commit/Fence 同步后执行，合成器在释放旧缓冲前不得允许客户端覆写正在扫描的帧。

---

## 3. 总体架构与分层设计

```mermaid
flowchart TB
    subgraph Apps["图形应用与生态层 (Phase 3 / 5)"]
        Shell["naos-shell (桌面/任务栏/启动器)"]
        Term["GUI Terminal / 系统工具"]
        Eco["winit / wgpu / Mesa Venus / SDL / wayland-bridge"]
        Sdk["naos-gfx SDK (Buffer Pool + tiny-skia + cosmic-text + naos-keymap)"]
        Shell --> Sdk
        Term --> Sdk
        Eco --> Sdk
    end

    subgraph Compositor["合成器服务: displayd (Phase 2 / 4)"]
        direction TB
        Proto["NaoIDL 窗口服务端 (naos://system/display)"]
        Scene["Scene Graph / WM / Damage Tracking / Focus & Hit-Test"]
        Backend["CompositorBackend Trait"]
        SwRender["SoftwareRenderer (Phase 2)"]
        VkRender["VulkanRenderer + DirectScanout (Phase 4)"]
        Proto <--> Scene <--> Backend
        Backend --> SwRender
        Backend --> VkRender
    end

    subgraph Drivers["显示与 GPU 驱动层 (Phase 1 / 4)"]
        DisplayUri["统一 DisplayDevice 协议 (naos://system/display/device)"]
        VirtioGpu["virtio-gpud (/bin/drive/virtio-gpud, pcied 隔离)"]
        SimpleFb["SimpleFB 适配器 (UEFI GOP / Multiboot2 回退)"]
        GpuSvc["naos://system/gpu (Phase 4: Venus Context & Blob)"]
        DisplayUri --> VirtioGpu
        DisplayUri --> SimpleFb
        GpuSvc --> VirtioGpu
    end

    subgraph Existing["既有底座 (已落地，复用)"]
        Inputd["inputd (naos://system/input, MEMORY_RING + Seat/VT)"]
        Consoled["consoled (VT1 文本终端)"]
    end

    subgraph Kernel["NaOS Kernel (最小机制层)"]
        MemObj["MemoryObject (SHARED + PAT WC) & SyncFence (epoll)"]
        Pci["PciFunction / PciDmaDomain / InterruptSource / SHM BAR"]
        FbKern["Framebuffer Service (naos://service/framebuffer)"]
    end

    Sdk -->|"Surface / Commit + 共享 MemoryObject"| Proto
    Eco -.->|"Phase 4+: Vulkan Venus 命令提交 + SyncFence"| GpuSvc
    Scene <-->|"InputSession (VT2, MEMORY_RING + ack_display_suspend)"| Inputd
    Consoled <-->|"InputSession (VT1)"| Inputd
    Backend -->|"ModeSet / Flip / Flush / Cursor"| DisplayUri
    VirtioGpu <-->|"MMIO / DMA / MSI-X / SHM BAR"| Pci
    SimpleFb -->|"WC 映射 + ownership"| FbKern
    Sdk -.->|"零拷贝物理页共享"| MemObj
    Compositor -.->|"epoll 等待 VSync / Fence / Input"| MemObj
```

---

## 4. 关键技术设计

### 4.1 服务 URI 与权限边界

严格遵循 [`ARCHITECTURE.md`](ARCHITECTURE.md) 与 `services.toml` 命名空间隔离规范：

| URI | 协议（NaoIDL） | 提供方 | 授权对象与权限说明 |
| :--- | :--- | :--- | :--- |
| `naos://service/framebuffer` | `Framebuffer` | 内核（已有） | 仅授权给 `consoled`、`inputd`（ownership）与 `SimpleFB` 驱动适配器 |
| `naos://system/pci/gpu` | `VirtioDeviceAccess` / `DisplayDevice` | `pcied` / `virtio-gpud` | 仅授权给显示管理/合成器（`displayd`），单 Master 独占显示输出 |
| `naos://system/display/device` | `DisplayDevice` | `virtio-gpud` 或 `SimpleFB` | 仅授权给 `displayd`；隐藏底层是 VirtIO 还是线性帧缓冲 |
| `naos://system/display` | `DisplayCompositor` | `displayd` | 授权给图形会话中的普通用户进程（仅限创建自身窗口与接收焦点输入） |
| `naos://system/display/shell` | `DisplayShellControl` | `displayd` | 仅授权给受信桌面壳 `naos-shell`（窗口列表、面板层锚定、锁屏与切换） |
| `naos://system/display/capture` | `DisplayCapture` | `displayd` | 受限截屏/录屏接口，默认不授予普通应用 |
| `naos://system/gpu` | `GpuDevice`（Phase 4） | `virtio-gpud` | 授权给需要 3D 硬件加速的图形进程（独立 Context 隔离，无权操作其他进程资源） |

### 4.2 内核最小增量设计

1. **Write-Combining（WC）页缓存属性（Phase 1）**：
   - 在 x86-64 启动阶段初始化 IA32_PAT MSR，保留标准 `WB`、`WC`、`UC-`、`UC` 槽位；
   - 在 [`abi.h`](../naos/include/naos/abi.h) 新增 `NA_MEMORY_MAP_WRITE_COMBINING`，仅允许映射到具有设备显存属性（如 `Framebuffer` 或 PCI Prefetchable BAR）的 `MemoryObject`，避免普通匿名内存误用。
2. **显式同步对象（Phase 4）**：
   - 新增轻量 `SyncFence`（一次性信号）或 `SyncTimeline`（单调 64-bit 计数）内核对象，支持 `signal` / `query` 及标准 `epoll` 边缘/水平就绪通知；
   - 不新增 `wait_many` 或自定义等待 syscall，客户端与合成器统一挂入 Tokio Mio / `epoll` 事件循环。
3. **64-bit PCI Shared Memory BAR 支持（Phase 4）**：
   - 核验并补齐 `PciFunction::grant_driver` 对大尺寸 64-bit Prefetchable PCI BAR（如 256 MiB–1 GiB 的 VirtIO Shared Memory Region）的映射能力，用于 Venus `MAP_BLOB` 与命令环。

### 4.3 `virtio-gpud` 驱动架构（2D 先行，面向 Venus 零返工）

新增用户态驱动 crate：`naos/src/usr/rust/virtio-gpud/`（安装为 `/bin/drive/virtio-gpud`），由 `pcied` 按 PCI ID `0x1AF4:0x1050`（Modern VirtIO GPU）自动绑定启动：

- **Phase 1（2D + Blob 扫描输出）**：
  - 复用 `pcied` 侧统一的 VirtIO PCI 传输与 IOMMU DMA 抽象，驱动 `controlq`（队列 0）与 `cursorq`（队列 1）；
  - 启动时协商 `VIRTIO_GPU_F_EDID`（可选）与 `VIRTIO_GPU_F_RESOURCE_BLOB`（可选），查询 `GET_DISPLAY_INFO` 建立输出表；
  - 对外实现 `DisplayDevice` / `DisplayOutput` NaoIDL 协议：支持创建 2D/Blob 扫描缓冲、按脏矩形提交 `TRANSFER_TO_HOST_2D` + `RESOURCE_FLUSH`、双缓冲 `SET_SCANOUT` 翻页及硬件光标更新；
  - 基于 VirtIO Fence 标志（`VIRTIO_GPU_FLAG_FENCE`）与 `InterruptSource` 实现异步完成回调，严禁忙等轮询。
- **Phase 4（Venus 3D 增量扩展）**：
  - 无需重写基础扫描与队列层，增量启用 `VIRTIO_GPU_F_VIRGL` + `VIRTIO_GPU_F_CONTEXT_INIT` + `VIRTIO_GPU_F_RESOURCE_BLOB` 与 PCI Shared Memory BAR；
  - 按客户端隔离分配 `ctx_id`（`VIRTIO_GPU_CAPSET_VENUS`），暴露 `naos://system/gpu` 提供 Blob 分配/映射、命令提交（`SUBMIT_3D`）与 `SyncFence` 绑定；
  - 导出 GPU Blob Handle 供 `displayd` 直接纹理导入或 `SET_SCANOUT_BLOB` 全屏直通。

### 4.4 原生窗口与缓冲协议概述（详细 Schema 见第 5 节）

在 `idl/system/` 新增显示与窗口协议族（核心设计借鉴 Wayland 原子提交语义，天然契合 NaOS 能力传递，完整 NaoIDL 草案见第 5 节）：

1. **缓冲与零拷贝数据面（从第一天兼容 CPU 与 GPU）**：
   - 客户端申请普通共享 `MemoryObject`（Phase 2）或 GPU Blob Handle（Phase 4），通过 `Surface.attach_buffer(buffer_handle, width, height, stride, format, modifier, acquire_fence)` 绑定到 Surface；
   - 客户端调用 `Surface.damage(rects[])` 声明脏区域，再调用原子 `Surface.commit()` 提交新状态；
   - 合成器完成合成后，通过事件通道/回调下发 `BufferRelease(buffer_id, release_fence)` 与 `FrameDone(timestamp_ns)`，驱动客户端双/三缓冲无撕裂渲染。
2. **窗口角色与桌面协作**：
   - `Toplevel`：标题、应用 ID、最小/最大尺寸、状态（常规/最大化/全屏/聚焦）、客户端请求移动/缩放、服务端配置建议（`Configure` + `AckConfigure`）；
   - `Popup`：下拉菜单、Tooltip 等瞬态弹窗的相对定位与自动抓取关闭；
   - `LayerSurface`（受限 `naos://system/display/shell`）：供 `naos-shell` 锚定顶栏、任务栏、壁纸与锁屏层。
3. **输入与数据交换**：
   - `displayd` 内部将 `inputd` 的物理设备事件转换为面向焦点 `Surface` 的窗口坐标事件（`PointerEnter/Leave/Motion/Button/Axis`、`KeyEvent`、`FocusChange`）；
   - `DataExchange`：基于 `MemoryObject` 或 `Stream` 能力传递实现剪贴板（Copy/Paste）与基础拖拽（DnD），仅焦点窗口可读写剪贴板。

### 4.5 合成器（`displayd`）与 `inputd` / `consoled` 的 Seat 协同

- **多 VT 布局**：
  - `VT1`：`consoled`（经典字符终端，保持现有启动路径不受影响）；
  - `VT2`：`displayd`（图形合成器会话，开机可按配置默认切换或由 `Ctrl+Alt+F2` 进入）；
  - `VT12`（`Ctrl+Alt+F12`）：内核 PS/2 紧急调试终端逃生舱保持不变。
- **显示权交接状态机**：
  - 切离 `displayd` 时，`inputd` 下发 `DISPLAY_SUSPEND(switch_token)`，`displayd` 停止提交扫描帧、释放 `DisplayDevice` 活跃态并回复 `ack_display_suspend`；
  - 切回 `displayd` 时，`displayd` 重新声明 `DisplayDevice` 活跃态并触发一次全屏重绘，确保画面立即恢复且无残留按键。

### 4.6 可复用 Crate 选型与约束

NaOS 的 Rust 目标为 `x86_64-unknown-naos`（`target_family = ""`），因此外部依赖选型遵循**“优先纯 Rust（无 C/C++ `build.rs`）、不绑定 `cfg(unix)` / `rustix`、可复用仓库既有底座”**的原则：

#### 1）仓库内既有可复用组件
- **`virtio-drivers`（[`naos/third_party/virtio-drivers/src/device/gpu/`](../naos/third_party/virtio-drivers/src/device/gpu/)）**：已内置 `VirtIOGpu`（2D 帧缓冲、Flush、硬件光标）与 `edid.rs` 解析，Phase 1 可直接复用其协议结构与 EDID 逻辑，并基于 `pcied` 的异步 VirtIO 传输层扩展异步 Fence 与 `RESOURCE_BLOB`。
- **内部服务底座**：`servicekit`、`naos-idl`、`naos-memory`、`naos-runtime`、`naos-sys`、`naos-obs`，以及从 `inputd` 抽离的 [`keymap.rs`](../naos/src/usr/rust/inputd/src/keymap.rs)（`naos-keymap`）。

#### 2）外部纯 Rust Crate 选型清单

| 阶段 | 领域 | 推荐 Crate | 用途与选型理由 |
| :--- | :--- | :--- | :--- |
| **Phase 1** | 驱动与像素转换 | `bytemuck` / `zerocopy`、`bitflags` | 安全零拷贝命令结构与 `[u8]` ↔ `[u32]` 像素缓冲转换 |
| **Phase 2** | 合成器核心 | `euclid`（或 `glam`）、`slotmap`、`tiny-skia` | `euclid` 处理逻辑/物理坐标与裁剪矩形；`slotmap` 管理代际 `surface_id`/`buffer_id` 防 ABA；`tiny-skia` 可直接复用其纯 Rust Porter-Duff 混合与 blitter |
| **Phase 3** | 2D 渲染与字体排版 | `tiny-skia`（或 `vello_cpu`）、`cosmic-text` | `cosmic-text` 纯 Rust 打包 `rustybuzz` + `swash` + `fontdb`，完整支持 UTF-8/CJK/换行/BiDi（极简场景可退选 `fontdue`） |
| **Phase 3** | 图像、图标与终端 | `png`、`resvg`、`vte`（或 `alacritty_terminal`） | `resvg` 基于 `tiny-skia` 渲染 SVG 矢量图标与光标；`vte` 提供纯 Rust VT100/ANSI 状态机对接 `ttyd` |
| **Phase 3** | 桌面壳与 UI 框架 | `taffy`、`egui` / `iced` | `taffy` 提供 Flexbox/Grid 布局；`egui` 易于快速点亮系统工具；`iced` 原生支持 `tiny-skia`（CPU）与 `wgpu`（GPU）双后端 |
| **Phase 4–5** | Vulkan 与图形生态 | `ash`、`wgpu` | `ash` 为纯 Rust Vulkan 绑定（用于合成器 `VulkanRenderer`）；`wgpu` 对接 Venus Vulkan 后可解锁跨平台 Rust 图形应用 |

#### 3）明确避坑项（不推荐直接引入）
- **不引入 `smithay`**：强绑定 Linux DRM/KMS、GBM、libinput、udev 与 Unix `SCM_RIGHTS`，与 NaOS 的 NaoIDL + Capability + `inputd` 架构冲突。
- **Phase 1–3 不引入 C/C++ 图形包装库**（如 `cairo-rs`、`freetype-rs`、`skia-safe`）：避免过早承担 C/C++ 交叉编译与 `mlibc` 符号补齐成本，优先用纯 Rust 图形栈交付可用桌面。

---

## 5. NaoIDL 协议草案设计

> 以下协议草案严格遵循 [`idl/SPEC.md`](../idl/SPEC.md) 语法，规划使用 `idl/system/` 中尚未占用的 `@scope(90..96)` 区间（当前最大已用 scope 为 `82`）。Phase 1 落地 `display_types.naidl` 与 `DisplayDevice`，Phase 2 落地 `DisplayCompositor` / `DisplaySurface` / `DisplayShellControl` / `DisplayCapture`，Phase 4 落地 `SyncFence` 与 `GpuDevice`。

### 5.1 协议总览与 Scope 分配

| 文件路径 | 协议名 | Scope | 阶段 | 职责 |
| :--- | :--- | :---: | :---: | :--- |
| `idl/system/fragments/display_types.naidl` | *(类型片段)* | — | Phase 1 | 像素格式、矩形、显示模式、缓冲描述、窗口事件等公共结构 |
| `idl/system/display_device.naidl` | `DisplayDevice` | `90` | Phase 1 | 驱动 ↔ 合成器：输出枚举、模式设置、双缓冲翻页/Flush、硬件光标、VSync |
| `idl/system/display_compositor.naidl` | `DisplayCompositor` | `91` | Phase 2 | 客户端 ↔ 合成器：会话建立、输出/DPI 查询、Surface 创建、共享缓冲导入、剪贴板 |
| `idl/system/display_surface.naidl` | `DisplaySurface` | `92` | Phase 2 | 单个窗口表面：角色绑定、Attach/Damage/Commit、Frame Callback、窗口控制 |
| `idl/system/display_shell_control.naidl` | `DisplayShellControl` | `93` | Phase 3 | 受限 `naos-shell`：LayerSurface（顶栏/壁纸/锁屏）、窗口列表与聚焦控制 |
| `idl/system/display_capture.naidl` | `DisplayCapture` | `94` | Phase 6 | 受限截屏/录屏：按输出或指定窗口抓帧到调用方 `MemoryObject` |
| `idl/system/sync_fence.naidl` | `SyncFence` | `95` | Phase 4 | 显式同步对象（配合 `epoll` 就绪通知，用于 GPU ↔ 合成器零拷贝同步） |
| `idl/system/gpu_device.naidl` | `GpuDevice` | `96` | Phase 4 | 客户端 ↔ `virtio-gpud`：Venus Context、Blob 分配/导出、3D 命令提交 |

---

### 5.2 公共类型片段：`idl/system/fragments/display_types.naidl`

```naidl
library naos.system;

enum PixelFormat @underlying(u32) {
    UNKNOWN @id(0);
    XRGB8888 @id(1);          // 32-bit little-endian BGRX (最通用，与 UEFI GOP / VirtIO-GPU 兼容)
    ARGB8888 @id(2);          // 32-bit little-endian BGRA (带 Alpha，用于透明窗口合成)
    XBGR8888 @id(3);
    ABGR8888 @id(4);
    RGB565 @id(5);
};

struct DisplayRect {
    i32 x @id(1);
    i32 y @id(2);
    u32 width @id(3);
    u32 height @id(4);
};

struct DisplayMode {
    u32 mode_id @id(1);
    u32 width @id(2);
    u32 height @id(3);
    u32 refresh_mhz @id(4);   // 毫赫兹，例如 60000 = 60.000 Hz
    u32 flags @id(5);         // bit0: preferred, bit1: current
};

struct DisplayOutputInfo {
    u32 output_id @id(1);
    u32 connected @id(2);
    u32 current_width @id(3);
    u32 current_height @id(4);
    u32 refresh_mhz @id(5);
    u32 physical_width_mm @id(6);
    u32 physical_height_mm @id(7);
    u32 scale_120 @id(8);     // 120 为 1.0x，180 为 1.5x，240 为 2.0x（天然支持分数缩放）
    u32 capabilities @id(9);  // bit0: hw_cursor, bit1: resource_blob, bit2: modeset, bit3: direct_scanout
    string<64> name @id(10);
};

// 统一缓冲描述：Phase 1-3 为 CPU 共享 MemoryObject（modifier = 0），
// Phase 4 扩展支持 GPU Blob Resource（不破坏线协议）。
struct BufferSpec {
    u32 width @id(1);
    u32 height @id(2);
    u32 stride @id(3);
    u32 offset @id(4);
    PixelFormat format @id(5);
    u64 modifier @id(6);      // 0 = LINEAR；未来可扩展 DRM Format Modifier
};

// DisplayDevice -> displayd 异步事件通道消息（固定头部 + 联合负载）
struct DisplayDeviceEvent {
    u32 kind @id(1);          // 1=VSYNC, 2=HOTPLUG, 3=PAGE_FLIP_DONE, 4=PREEMPT, 5=RESTORE
    u32 output_id @id(2);
    u64 seq @id(3);           // VSync 序号或 Flip token
    u64 timestamp_ns @id(4);
};

// displayd -> 客户端 异步事件通道消息
struct SurfaceEvent {
    u32 kind @id(1);          // 1=CONFIGURE, 2=FRAME_DONE, 3=BUFFER_RELEASE, 4=CLOSE,
                              // 10=POINTER_ENTER, 11=POINTER_LEAVE, 12=POINTER_MOTION,
                              // 13=POINTER_BUTTON, 14=POINTER_AXIS,
                              // 20=KEY_ENTER, 21=KEY_LEAVE, 22=KEY_EVENT
    u32 surface_id @id(2);
    u64 serial @id(3);
    u64 timestamp_ns @id(4);
    i32 arg0 @id(5);          // 如 x / width / keycode / button / buffer_id
    i32 arg1 @id(6);          // 如 y / height / value / axis_delta
    u32 arg2 @id(7);          // 如 states_mask / modifiers
    u32 arg3 @id(8);          // 预留
};
```

---

### 5.3 Phase 1 显示驱动协议：`idl/system/display_device.naidl`

由 `virtio-gpud` 与 `SimpleFB` 共同实现，供 `displayd` 独占使用：

```naidl
library naos.system;

include "fragments/display_types.naidl";

protocol DisplayDevice
    @uuid("7a31c8e0-4b92-4f15-9c63-1d8e5a20f090")
    @revision(1)
    @features(0)
    @scope(90)
    @uapi_name("DISPLAY_DEVICE")
    @scope_name("DISPLAY_DEVICE") {

    // 枚举全部物理/虚拟显示输出
    method list_outputs @id(1) @max_bytes(8192) @errors(EIO) -> {
        vector<DisplayOutputInfo, 16> outputs @id(1);
    };

    // 查询指定输出支持的分辨率与刷新率列表
    method list_modes @id(2) @max_bytes(8192) @errors(ENOENT, EIO) {
        u32 output_id @id(1);
    } -> {
        vector<DisplayMode, 64> modes @id(1);
    };

    // 订阅 VSync / Hotplug / PageFlip 完成事件（单活跃订阅者）
    method subscribe_events @id(3) @errors(EBUSY, ENOMEM, EIO) -> {
        handle<resource, transfer, move> event_channel @id(1);
    };

    // 向驱动注册扫描输出缓冲（MemoryObject 零拷贝共享页；virtio-gpud 侧绑定 backing 或 blob）
    method import_scanout_buffer @id(4) @errors(EINVAL, ENOMEM, EIO) {
        BufferSpec spec @id(1);
        handle<memory_object, memory_object_read + memory_object_map + transfer, move> memory @id(2);
    } -> {
        u32 buffer_id @id(1);
    };

    method destroy_scanout_buffer @id(5) @errors(ENOENT, EBUSY) {
        u32 buffer_id @id(1);
    } ->;

    // 切换指定输出分辨率/刷新率
    method set_mode @id(6) @errors(ENOENT, EINVAL, EBUSY, EIO) {
        u32 output_id @id(1);
        u32 width @id(2);
        u32 height @id(3);
        u32 refresh_mhz @id(4);
    } -> {
        DisplayMode applied @id(1);
    };

    // 原子提交帧：绑定扫描缓冲并按脏矩形刷新（damage 为空表示全屏刷新）
    // 完成后经 event_channel 回传 PAGE_FLIP_DONE(seq = flip_token)
    method commit_frame @id(7) @errors(ENOENT, EINVAL, EBUSY, EIO) {
        u32 output_id @id(1);
        u32 buffer_id @id(2);
        u64 flip_token @id(3);
        vector<DisplayRect, 32> damage @id(4);
    } ->;

    // 硬件光标设置与移动（驱动不支持 hw_cursor 时返回 ENOTSUP，由合成器回退软件光标）
    method set_cursor @id(8) @errors(ENOENT, EINVAL, ENOTSUP, EIO) {
        u32 output_id @id(1);
        u32 visible @id(2);
        u32 width @id(3);
        u32 height @id(4);
        i32 hotspot_x @id(5);
        i32 hotspot_y @id(6);
        handle<memory_object, memory_object_read + memory_object_map + transfer, move> image @id(7);
    } ->;

    method move_cursor @id(9) @errors(ENOENT, ENOTSUP, EIO) {
        u32 output_id @id(1);
        i32 x @id(2);
        i32 y @id(3);
    } ->;

    // 配合 inputd VT 切换：暂停/恢复显示输出占用
    method set_active @id(10) @errors(EIO) {
        u32 active @id(1);
    } ->;
};
```

---

### 5.4 Phase 2 合成器与窗口协议：`display_compositor.naidl` & `display_surface.naidl`

#### `idl/system/display_compositor.naidl`（入口服务 `naos://system/display`）

```naidl
library naos.system;

include "fragments/display_types.naidl";

protocol DisplayCompositor
    @uuid("8b42d9f1-5ca3-4026-ad74-2e9f6b310191")
    @revision(1)
    @features(0)
    @scope(91)
    @uapi_name("DISPLAY_COMPOSITOR")
    @scope_name("DISPLAY_COMPOSITOR") {

    // 查询当前逻辑输出与缩放信息
    method list_outputs @id(1) @max_bytes(8192) @errors(EIO) -> {
        vector<DisplayOutputInfo, 16> outputs @id(1);
    };

    // 打开当前客户端的统一事件通道（接收所有归属 Surface 的 Configure / FrameDone / Input / Release）
    method open_event_channel @id(2) @errors(EBUSY, ENOMEM) -> {
        handle<resource, transfer, move> event_channel @id(1);
    };

    // 创建共享缓冲（零拷贝：客户端持有读写权限，仅向合成器移交只读+映射权限副本）
    method import_buffer @id(3) @errors(EINVAL, ENOMEM, EACCES) {
        BufferSpec spec @id(1);
        handle<memory_object, memory_object_read + memory_object_map + transfer, move> memory @id(2);
    } -> {
        u32 buffer_id @id(1);
    };

    method destroy_buffer @id(4) @errors(ENOENT, EBUSY) {
        u32 buffer_id @id(1);
    } ->;

    // 创建一个新的窗口表面
    method create_surface @id(5) @errors(ENOMEM, EACCES) -> {
        u32 surface_id @id(1);
        handle<display_surface, transfer, move> surface @id(2);
    };

    // 剪贴板写入/读取（仅当客户端持有当前键盘焦点时允许）
    method set_clipboard @id(6) @errors(EACCES, EINVAL, ENOMEM) {
        string<64> mime_type @id(1);
        u64 byte_len @id(2);
        handle<memory_object, memory_object_read + memory_object_map + transfer, move> payload @id(3);
    } ->;

    method get_clipboard @id(7) @errors(EACCES, ENOENT, ENOMEM) -> {
        string<64> mime_type @id(1);
        u64 byte_len @id(2);
        handle<memory_object, memory_object_read + memory_object_map + transfer, move> payload @id(3);
    };
};
```

#### `idl/system/display_surface.naidl`（单窗口控制面）

```naidl
library naos.system;

include "fragments/display_types.naidl";

enum SurfaceRole @underlying(u32) {
    NONE @id(0);
    TOPLEVEL @id(1);
    POPUP @id(2);
    CURSOR @id(3);
};

protocol DisplaySurface
    @uuid("9c53ea02-6db4-4137-be85-3fa07c421292")
    @revision(1)
    @features(0)
    @scope(92)
    @uapi_name("DISPLAY_SURFACE")
    @scope_name("DISPLAY_SURFACE") {

    // 绑定 Surface 角色（不可重复变更角色）
    method set_role @id(1) @errors(EINVAL, EBUSY) {
        SurfaceRole role @id(1);
        u32 parent_surface_id @id(2);   // POPUP 时指向父窗口，否则为 0
        i32 rel_x @id(3);               // POPUP 相对父窗口偏移 / CURSOR hotspot_x
        i32 rel_y @id(4);               // POPUP 相对父窗口偏移 / CURSOR hotspot_y
    } ->;

    // 挂接下一帧待提交的缓冲（buffer_id = 0 表示隐藏/解绑）
    // Phase 4 可通过 acquire_fence 扩展方法或独立同步绑定传入 GPU 完成信号
    method attach @id(2) @errors(ENOENT, EINVAL) {
        u32 buffer_id @id(1);
        u32 scale_120 @id(2);           // 缓冲自身缩放倍率（120 = 1.0x）
    } ->;

    // 声明脏矩形（surface 局部坐标，可多次调用或一次批量提交）
    method damage @id(3) @errors(EINVAL) {
        vector<DisplayRect, 32> rects @id(1);
    } ->;

    // 原子提交：使 pending 的 attach + damage + 窗口属性同时生效；
    // request_frame_callback != 0 时，合成器将在下一次合成节拍推送 FRAME_DONE
    method commit @id(4) @errors(EINVAL, EIO) {
        u32 request_frame_callback @id(1);
        u64 commit_serial @id(2);
    } ->;

    // Toplevel 元信息与窗口管理请求
    method set_toplevel_meta @id(5) @errors(EINVAL) {
        string<128> title @id(1);
        string<64> app_id @id(2);
        u32 min_width @id(3);
        u32 min_height @id(4);
        u32 max_width @id(5);
        u32 max_height @id(6);
    } ->;

    // 确认已按合成器下发的 CONFIGURE(serial) 重绘完成
    method ack_configure @id(6) @errors(EINVAL) {
        u64 configure_serial @id(1);
    } ->;

    // 请求交互式拖动/缩放（需携带触发该操作的输入事件 serial 防止后台窗口劫持）
    method start_interactive_move @id(7) @errors(EACCES, EINVAL) {
        u64 input_serial @id(1);
    } ->;

    method start_interactive_resize @id(8) @errors(EACCES, EINVAL) {
        u64 input_serial @id(1);
        u32 edge_mask @id(2);           // bit0=top, bit1=bottom, bit2=left, bit3=right
    } ->;

    method set_window_state @id(9) @errors(EINVAL) {
        u32 state_action @id(1);        // 1=maximize, 2=unmaximize, 3=fullscreen, 4=unfullscreen, 5=minimize
        u32 target_output_id @id(2);
    } ->;
};
```

---

### 5.5 Phase 4 显式同步与 GPU 协议（预留骨架）

为确保 Phase 1–2 的接口设计在 Phase 4 启用 Venus（Vulkan）时**零破坏性演进**，预先锚定两个核心协议边界：

1. **`SyncFence`（`idl/system/sync_fence.naidl`，`@scope(95)`）**：
   - 最小方法集：`query() -> { u32 signaled, u64 timeline_value }`、`signal(u64 value)`；
   - 句柄本身实现内核 `epoll` 可等待信号（就绪即触发 `EPOLLIN`），客户端与合成器无需新增阻塞 syscall。
2. **`GpuDevice`（`idl/system/gpu_device.naidl`，`@scope(96)`，URI `naos://system/gpu`）**：
   - `get_caps() -> { GpuCaps }`（汇报 `capset_mask`、是否支持 Venus、SHM 区域信息）；
   - `create_context(u32 capset_id) -> { handle<gpu_context, ...> }`；
   - `alloc_blob(u64 size, u32 blob_flags, u32 mem_type) -> { u32 resource_id, handle<memory_object, ...> host_visible_map }`；
   - `export_display_buffer(u32 resource_id, BufferSpec spec)`：生成可传递给 `DisplayCompositor` 的零拷贝跨进程 GPU Buffer Capability；
   - `submit_commands(u32 cmd_offset, u32 cmd_bytes, in_fences, out_fence)`：向 `virtio-gpu` `SUBMIT_3D` 提交 Venus 命令环并绑定显式 `SyncFence`。

---

## 6. QEMU 配置与测试验收策略

### 6.1 `util/run.py` 启动参数扩展

在 [`util/run.py`](../util/run.py) 中增加统一的图形设备选择开关（保持默认无头/现有行为不回退）：

- `--gpu simplefb`：使用现有默认 VGA/GOP 线性帧缓冲（无 VirtIO-GPU，测试回退路径）；
- `--gpu virtio-vga`：挂载 `virtio-vga,disable-legacy=on,iommu_platform=on`（BIOS/UEFI 引导画面 + VirtIO-GPU 2D）；
- `--gpu virtio-2d`：挂载 `virtio-gpu-pci,disable-legacy=on,iommu_platform=on`（纯现代 2D）；
- `--gpu virtio-venus`（Phase 4）：挂载 `virtio-gpu-gl-pci,blob=true,venus=true,hostmem=512M,disable-legacy=on,iommu_platform=on`（需要宿主机 QEMU/virglrenderer 支持）。

同时在 Q35 SSDT（`run/cfg/qemu_virtio_root.asl`）中为 `virtio-gpu` 分配固定的 PCI 插槽与 MMIO/SHM BAR 窗口。

### 6.2 两阶段自动化验证

1. **Stage 1（Linux 宿主机快速预检）**：
   - 运行 `cargo test --locked --workspace`，全面覆盖：
     - `virtio-gpud` 命令编解码、Virtqueue/Fence 状态机、模拟设备回环测试；
     - `displayd` 场景图、Z-order、脏矩形合并/裁剪、双缓冲 Release 协议、输入命中测试与焦点/VT 切换状态机；
     - `naos-gfx` Buffer Pool 生命周期与软件光栅化 Golden Pixel 校验。
2. **Stage 2（NaOS QEMU 端到端验收）**：
   - 通过 `util/run.py` 后台启动 QEMU，结合 `util/vcon.py` 驱动测试并检查 `kernel_out.log`：
     - **Phase 1 验收**：运行 `/bin/display-smoke`（同时输出 `_s_log` 与 stdout），校验模式枚举、分辨率切换、硬件光标与零 IOMMU fault；
     - **Phase 2 验收**：在 `displayd` 运行态通过 `vcon.py` 启动多客户端烟测，触发合成器离屏/帧缓冲校验（校验预期像素区域颜色与窗口叠加结果）及 VT 往返切换；
     - **Phase 3–5 验收**：图形窗口启动 `naos-shell`、图形终端与 `winit`/Venus 示例，人工与自动化结合验收交互流畅度与稳定性。

---

## 7. 风险与缓解措施

| 风险项 | 影响阶段 | 缓解措施 |
| :--- | :--- | :--- |
| **PAT / WC 映射引入缓存一致性问题** | Phase 1 | 仅对显式标记为设备显存的 `MemoryObject` 允许 `NA_MEMORY_MAP_WRITE_COMBINING`，并在写入后配合标准内存屏障；软件测试覆盖 WC 与默认映射对比。 |
| **64-bit 大尺寸 PCI Shared Memory BAR 映射超出现有 MMIO 窗口** | Phase 4 | Phase 1 设计 SSDT 与 `pcied` BAR 分配时提前预留 64-bit Prefetchable 地址空间，避免后期重排 PCI 拓扑。 |
| **Mesa 交叉编译与 `mlibc`/`ld-naos` 依赖链过重** | Phase 5 | Phase 1–3 完全不依赖 Mesa，确保纯 Rust 图形桌面独立可用；Phase 5 先裁剪仅编译 `virtio-vulkan`（Venus ICD）单一驱动，不拉入全量 Gallium 驱动集。 |
| **客户端恶意提交超大缓冲或卡死不响应 `Configure`** | Phase 2–3 | `displayd` 强制单客户端缓冲数量与总字节上限（复用 `servicekit` admission 原则）；超时未响应 `Configure` 的客户端由合成器按旧缓冲继续合成并标记无响应，不阻塞整个桌面帧率。 |
| **合成器崩溃导致黑屏或无法恢复** | Phase 2–6 | 由 `initd` 监管 `displayd` 异常退出后的重启，同时 `Ctrl+Alt+F1`（`consoled`）与 `Ctrl+Alt+F12`（内核调试终端）在合成器崩溃后始终可立即夺回显示权。 |
