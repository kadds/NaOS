# ADR: NaOS 内核动态代码修补（Alternatives & Static Keys）

- 状态：Accepted（已实施）
- 日期：2026-12-31
- 范围：NaOS x86-64 Kernel（`arch/alternative`、`static_key`、`kernel.ld`、`SMP::init` 及核心热路径调用点）
- 相关文档：[`ARCHITECTURE.md`](ARCHITECTURE.md)、[`KERNEL_FOUNDATION_PERFORMANCE_ADR.md`](KERNEL_FOUNDATION_PERFORMANCE_ADR.md)、[`KERNEL_CODE_PATCHING_MEASUREMENTS.md`](KERNEL_CODE_PATCHING_MEASUREMENTS.md)、[`ADR_KASAN.md`](ADR_KASAN.md)、[`KERNEL_MEMORY_PRIMITIVES_ADR.md`](KERNEL_MEMORY_PRIMITIVES_ADR.md)

---

## 1. 背景与目标

### 1.1 现状与痛点

当前 NaOS 内核在大量高频热路径中存在两类“启动期决定、运行期永不再变”的运行时分支与特性判断：

1. **启动期一次性初始化防卫检查**：
   - `cpu::current_is_initialized()` 在 `slab.cc`、`zone.cc`、`vm.cc`、`ipc/channel.cc`、`ipc/invocation.cc`、`ipc/invocation_state.cc`、`kobject.cc`、`arch/interrupt.cc`、`accounting.cc`、`timer.cc`、`task.cc` 等热路径中出现 **45+ 处**。每次调用都要执行一次 `std::atomic_bool` acquire 读取和 `%gs:` 读取，尽管在所有 CPU 完成启动初始化之后该条件永久为真。
   - `arch::cpu::has_init()`（`arch/cpu.cc`、`arch/interrupt.cc`、`arch/exception.cc`）、`cpu::has_init()`（`timer.cc`、`accounting.cc`、`log.cc`）、`accounting.cc` 的 `full_boundary_active`（每次 syscall / IRQ / 异常进出 7 处检查）、`timer.cc` 的 `fast_event_clocks_ready` 等均属于“启动早期为 false，启动完成后永久为 true”的状态。
2. **CPU 硬件特性与启动参数检查**：
   - `arch/task.cc` 的 `save_sse_context()` 每次 FPU 上下文保存都在执行 `if (cpu_has_xsaveopt())` 分支选择 `xsaveopt` 或 `xsave`。
   - `mm/vm.cc` 与 `smp.cc` 每次地址空间切换和 TLB shootdown 都在原子读取 `pcid_active_flag` 与 `invpcid_active_flag`。
   - 后续计划引入的 SMAP（`usercopy.cc` 的 `stac`/`clac`）与 ERMS/FSRM 内存原语加速同样面临相同问题。

这些判断不仅在热路径上引入了多余的访存（尤其是 `memory_order_acquire` 阻止编译器跨边界重排与优化）、比较与分支指令，还使编译器无法将“启动早期慢路径”剥离到冷代码块，降低指令缓存（I-Cache）与分支预测器（BTB）利用率。

### 1.2 核心目标

1. **内核指令替换（Alternatives）**：在启动期根据已探测的 CPU 特性原地替换短指令序列（如 `xsave` → `xsaveopt`，未来支持 `stac`/`clac` 等），消除特性分支。
2. **内核静态分支消除（Static Keys / Jump Labels）**：基于 GCC/Clang `asm goto` 将启动后不变的 `if (cond)` 编译为 5 字节 `nop` 或 5 字节无条件 `jmp rel32`，在热路径彻底消除内存加载、比较与条件跳转。
3. **构建模式严格门控（Debug & KASAN 不开启）**：
   - **仅在非 Debug 且非 KASAN 的 Release 构建中启用**动态代码修补能力；
   - **Debug 构建（`_DEBUG`）与 KASAN 构建（`NAOS_KASAN_SHADOW`）强制关闭**，自动退化为普通运行时判断；
   - 上层业务代码通过统一 C++ 接口调用，**无需散布 `#ifdef`**，确保两种模式语义 100% 等价。
4. **首批典型场景落地**：以 `arch::cpu::has_init()`、`cpu::has_init()` / `cpu::current_is_initialized()`、`pcid_enabled()` / `invpcid_enabled()`、`full_boundary_active`、`fast_event_clocks_ready` 以及 `xsaveopt` 作为首批落地场景，完成功能与性能验证。

### 1.3 非目标（Out of Scope）

- **不做运行期高频动态热切换（如 `INT3` 无停顿协议）**：首期仅覆盖启动期（单核早启动点 + SMP 启动汇聚安全点）的静态定型，运行期热切换留作后续阶段按需演进。
- **不在 Debug 或 KASAN 模式下执行任何 `.text` 写操作**：避免干扰 GDB 软断点、单步反汇编可读性以及 KASAN 对内核映像的影子内存追踪。
- **不改变任何用户态 ABI、syscall 契约或既有硬件回退语义**。

---

## 2. 分期范围与优先级

| 阶段 | 优先级 | 范围与核心交付项 | 验收标准 |
| :--- | :--- | :--- | :--- |
| **Phase 1** | **P0** | **构建门控 + 链接脚本 + Alternatives 基础设施**<br>- 新增 CMake 开关 `NAOS_KERNEL_CODE_PATCHING`（Release 非 KASAN 默认 `ON`，Debug/KASAN 强制 `OFF`）<br>- `kernel.ld` 新增 `.altinstructions`、`.altinstr_replacement` 段（`KEEP` 保护）<br>- 实现 `arch/alternative.hpp/.cc`（canonical NOP 表、相对跳转重定位、`apply_alternatives()`）<br>- 首个验证点：`arch/task.cc` 的 `xsave` → `xsaveopt` 替换 | Debug / KASAN 构建零代码修改且行为不变；Release 构建在 QEMU `-cpu qemu64`（无 xsaveopt）与 `+xsaveopt` 两种配置下均正常启动，日志输出已 patch 条目数，反汇编/运行时确认生效。 |
| **Phase 2** | **P0** | **Static Key / Jump Label 基础设施 + 两阶段启动 Patch + 首批典型场景**<br>- `kernel.ld` 新增 `.jump_table` 段（`KEEP` 保护）<br>- 实现 `static_key.hpp/.cc`（`asm goto` 固定 5 字节占位、Debug/KASAN 回退实现、冻结校验）<br>- 打通两阶段启动 Patch 点（BSP 单核早启动点 + `SMP::init()` 汇聚安全屏障点）<br>- 迁移首批 6 类典型热路径场景（见第 5 节） | Release（`-flto -Os`）下 `objdump -d` 确认 `.jump_table` 与 5 字节占位指令完全匹配；单核与多核（`-smp 4`）QEMU 启动及常规 smoke 全部通过；支持 `NAOS_KERNEL_CODE_PATCHING=OFF` 做同版本 A/B 对比。 |
| **Phase 3** | **P2（后续）** | **内核 `.text` W^X 适配 + 运行期 SMP 安全 Patch**<br>- `.text` 锁只读（RX）后，将 `text_poke()` 升级为 fixmap 临时 RW 别名映射<br>- 如有运行期动态 trace/profiling 需求，基于 `smp.cc` 增加 IPI 屏障（或 `INT3` 协议）版动态切换 | `.text` 只读保护开启后仍可安全完成启动期与运行期 patch。 |

---

## 3. 总体架构与启动时序

### 3.1 编译期与启动期数据流

```mermaid
flowchart TB
    subgraph Build["编译与链接期（仅 Release 且非 KASAN 启用）"]
        Code["C++ 源码：ALTERNATIVE(...) / static_branch_likely(key)"]
        Text[".text：默认指令 / 5B NOP 或 5B JMP"]
        AltMeta[".altinstructions & .altinstr_replacement"]
        JumpMeta[".jump_table（code/target/key 相对偏移）"]
        Code --> Text
        Code --> AltMeta
        Code --> JumpMeta
    end

    subgraph BootA["启动点 A：BSP 单核（arch::runtime_init 末尾，SMP::init 之前）"]
        Info["cpu_info::init() + cmdline::init() 已完成"]
        PatchA["1. apply_alternatives()<br/>2. static_key_commit_early()（arch::cpu::has_init 等）<br/>3. cpuid 序列化"]
        Info --> PatchA
    end

    subgraph BootB["启动点 B：SMP 启动汇聚安全屏障（SMP::init 内）"]
        APInit["各 AP 完成 cpu::init() / irq::init() / timer::init()<br/>进入安全自旋区等待屏障"]
        PatchB["BSP 关中断执行：<br/>1. static_key_commit_smp_ready()（cpu::current_is_initialized / pcid / accounting / timer）<br/>2. 冻结 static_key 表 + cpuid 序列化<br/>3. 释放屏障"]
        APWake["各 AP 醒来后执行 cpuid 序列化，继续 task::init()"]
        APInit --> PatchB --> APWake
    end

    Build --> BootA --> BootB
```

### 3.2 为什么划分“启动点 A”与“启动点 B”

NaOS 的启动顺序决定了不能只有一个 patch 时机：
- **启动点 A（BSP 单核，`arch::runtime_init()` 之后、`SMP::init()` 之前）**：此时 `cpu_info::init()` 和 `cmdline::init()` 已经完成，系统仍为纯单核，可零同步开销地应用所有 CPU 指令替换（Alternatives）以及在 AP 启动前已永久定型的 static key（如 `arch::cpu::has_init()`）。
- **启动点 B（`SMP::init()` 内部安全汇聚点）**：诸如 `cpu::current_is_initialized()`、`fast_event_clocks_ready`、`full_boundary_active` 等状态，在 BSP 初始化完毕但 AP 尚未执行完各自 `cpu::init()` / `timer::init()` 期间仍存在 per-CPU 差异。而在 [smp.cc](file:///home/fox/code/naos/naos/src/kernel/smp.cc#L170-L202) 中，所有 AP 在完成 `cpu::init()`、`irq::init()`、`timer::init()` 后都会自然汇聚到 `SMP::init()` 的等待点。利用该天然屏障，BSP 可以在**所有 AP 均处于已知安全自旋代码、不执行任何待修补代码**的前提下完成二阶段 patch，无需在首期引入复杂的运行期 IPI/INT3 协议。

---

## 4. 详细技术设计

### 4.1 构建开关、启动参数开关与 Debug / KASAN 门控

为支持 **Debug/KASAN 强制关闭** 以及 **Release 前后严格 A/B Benchmark 对比**，提供两层开关：

#### 1) 构建期开关（权威 A/B 对比开关）

在顶层 [CMakeLists.txt](file:///home/fox/code/naos/CMakeLists.txt) 中新增配置项：

```cmake
option(NAOS_KERNEL_CODE_PATCHING
    "Enable boot-time kernel code patching (alternatives and static keys) in non-KASAN Release builds"
    ON)
```

实际生效条件在内核构建目标中严格判定：
- **启用条件**：`NAOS_KERNEL_CODE_PATCHING=ON` **且** `CMAKE_BUILD_TYPE` 不为 `Debug`（未定义 `_DEBUG`）**且** `NAOS_KASAN_SHADOW=OFF`（未定义 `NAOS_KASAN_SHADOW`）。
- 满足启用条件时向内核目标注入编译宏 `-DNAOS_KERNEL_CODE_PATCHING_ENABLED=1`；否则注入 `-DNAOS_KERNEL_CODE_PATCHING_ENABLED=0`（并在 CMake 配置日志中明确打印状态）。
- 在核心头文件 `naos/includes/kernel/patch.hpp` 中增加静态防线：
  ```cpp
  #if defined(NAOS_KERNEL_CODE_PATCHING_ENABLED) && NAOS_KERNEL_CODE_PATCHING_ENABLED
  #if defined(_DEBUG) || defined(NAOS_KASAN_SHADOW)
  #error "Kernel code patching must be disabled in Debug and KASAN builds"
  #endif
  #endif
  ```

**退化行为（`NAOS_KERNEL_CODE_PATCHING_ENABLED == 0`）**：
- `static_key_false` / `static_key_true` 退化为封装 `std::atomic_bool` 的普通结构体，`static_branch_likely` / `static_branch_unlikely` 退化为 `likely(key.enabled())` / `unlikely(key.enabled())`。
- `ALTERNATIVE` 宏不生成 `.altinstructions` / `.altinstr_replacement` 段，由调用方通过统一的编译期分支宏回退到常规运行时 `if (cpu_info::has_feature(...))` 路径。
- `apply_alternatives()` 与 `static_key_commit_*()` 变为仅记录状态/空操作函数。

#### 2) 启动参数开关（仅 Release 启用镜像内的排障与快速对照）

在 `NAOS_KERNEL_CODE_PATCHING_ENABLED == 1` 的内核镜像中，额外支持内核 cmdline 开关：
- `alt_patch=on|off`（默认 `on`）：设为 `off` 时启动点 A 跳过 `.altinstructions` 覆写，原地保留默认安全指令（如保留 `xsave` 而非替换为 `xsaveopt`），支持**同一镜像重启直接 A/B 对比 Alternatives**。
- `static_key_patch=on|off`（默认 `on`，排障用）：设为 `off` 时跳过对**带安全慢路径回退**的 key（如 `cpu_all_initialized_key`）的 `.text` 覆写，使其停留在慢路径；对于无慢路径回退、依赖翻转才生效的语义型 key（如 `pcid_enabled`），语义仍需保持一致，因此 **Static Key 的正式前后性能 Benchmark 必须以构建期 `-DNAOS_KERNEL_CODE_PATCHING=ON` vs `OFF` 的双构建目录交错测试为准**，避免慢路径 `asm goto` 形态引入偏差。

### 4.2 链接脚本改造（`naos/src/kernel/arch/kernel.ld`）

在 [kernel.ld](file:///home/fox/code/naos/naos/src/kernel/arch/kernel.ld) 的 `.data`（或只读元数据区域）中新增三个显式保留段：

```ld
    . = ALIGN(8);
    .altinstructions : AT(ADDR(.altinstructions) - kernel_image_base)
    {
        __alt_instructions_start = .;
        KEEP(*(.altinstructions))
        __alt_instructions_end = .;
    }

    . = ALIGN(8);
    .altinstr_replacement : AT(ADDR(.altinstr_replacement) - kernel_image_base)
    {
        __alt_replacement_start = .;
        KEEP(*(.altinstr_replacement))
        __alt_replacement_end = .;
    }

    . = ALIGN(8);
    .jump_table : AT(ADDR(.jump_table) - kernel_image_base)
    {
        __jump_table_start = .;
        KEEP(*(.jump_table))
        __jump_table_end = .;
    }
```

关键要求：
- 必须使用 `KEEP(...)`，防止 Release `-flto` 或 `--gc-sections` 误删无显式 C++ 引用的元数据段。
- 三个段均位于 `-mcmodel=kernel` 的高 2 GiB 内核映像范围内，确保 32 位有符号相对偏移（`i32`）永不溢出。

### 4.3 Alternatives（指令替换）设计

#### 数据结构（`naos/includes/kernel/arch/alternative.hpp`）

```cpp
struct alt_instr
{
    i32 instr_offset;    // 目标 .text 地址相对 &instr_offset 的偏移
    i32 repl_offset;     // 替换代码相对 &repl_offset 的偏移
    u16 feature;         // arch::cpu_info::feature 枚举值
    u8  instrlen;        // .text 预留槽位长度
    u8  replacementlen;  // 替换序列实际长度
};
static_assert(sizeof(alt_instr) == 12);
```

#### 核心处理逻辑（`naos/src/kernel/arch/alternative.cc`）

1. **边界与合法性校验**：
   - 校验目标地址落在 `[__kernel_text_start, __kernel_text_end)` 内（在 `kernel.ld` 中一并导出 `.text` 起止符号）；
   - 校验 `replacementlen <= instrlen`；越界直接 `KLOG_PANIC`（快速暴露宏误用）。
2. **相对偏移指令重定位**：
   - 检查替换字节码首字节，若为 `0xE8`（`call rel32`）、`0xE9`（`jmp rel32`）、`0xEB`（`jmp rel8`）或 `0x0F 0x80..0x8F`（`jcc rel32`），根据 `delta = repl_addr - instr_addr` 修正位移并检查 `rel8`/`rel32` 溢出。
3. **最优多字节 NOP 填充**：
   - 当 `replacementlen < instrlen` 时，用 x86-64 标准多字节 NOP 表填充剩余字节：
     - 1B: `90`
     - 2B: `66 90`
     - 3B: `0f 1f 00`
     - 4B: `0f 1f 40 00`
     - 5B: `0f 1f 44 00 00`
     - 6B: `66 0f 1f 44 00 00`
     - 7B: `0f 1f 80 00 00 00 00`
     - 8B: `0f 1f 84 00 00 00 00 00`
     - 9B: `66 0f 1f 84 00 00 00 00 00`
   - 超过 9 字节时贪心拆分为多段最优 NOP。
4. **流水线序列化**：所有条目写入完成后执行一次 `cpuid` 序列化指令。

### 4.4 Static Key / Jump Label 设计

#### 对外 C++ 接口（`naos/includes/kernel/static_key.hpp`）

提供语义清晰的声明与查询原语，屏蔽底层模式差异：

```cpp
// 声明与定义（必须为全局静态存储期，禁止局部/栈上定义）
struct static_key_false { ... }; // 初始态为 false，热路径期望后续翻转为 true 或保持 false
struct static_key_true  { ... }; // 初始态为 true

// 热路径分支判断（内联展开为 asm goto 或 Debug/KASAN 普通分支）
bool static_branch_likely(static_key_false &key) noexcept;
bool static_branch_unlikely(static_key_false &key) noexcept;
bool static_branch_likely(static_key_true &key) noexcept;
bool static_branch_unlikely(static_key_true &key) noexcept;

// 启动期状态变更（标记目标状态，并在对应启动点统一或立即 patch）
void static_key_enable(static_key_false &key) noexcept;
void static_key_disable(static_key_true &key) noexcept;
```

#### 元数据表项（`.jump_table`）

```cpp
struct jump_entry
{
    i32 code_offset;    // 5 字节占位指令相对 &code_offset 的偏移
    i32 target_offset;  // l_yes 标签相对 &target_offset 的偏移
    i32 key_offset;     // (key 地址 | branch_bit) 相对 &key_offset 的偏移
};
static_assert(sizeof(jump_entry) == 12);
```

- `static_key` 结构体至少 `alignas(8)`，因此其地址低 2 位恒为 0，可安全复用 bit 0 作为 `branch_bit`（标识该调用点是 `likely` 还是 `unlikely` 语义，决定开启/关闭时应写入 `nop5` 还是 `jmp rel32`）。

#### 针对 Release `-flto -Os` 的防坑设计

NaOS 的 Release 模式使用 `-flto -Os`（见 [CMakeLists.txt](file:///home/fox/code/naos/CMakeLists.txt#L168)），必须显式规避以下编译器行为：
1. **强制固定 5 字节占位，禁止 2 字节短跳**：
   - 占位指令统一使用 `.byte 0x0f, 0x1f, 0x44, 0x00, 0x00`（5B NOP）或 `.byte 0xe9; .long %l[l_yes] - (. + 4)`（显式 5B `jmp rel32`），**禁止**写裸 `jmp %l[l_yes]`（避免 `-Os` 汇编器收缩为 2 字节 `eb xx` 导致 patch 越界破坏下条指令）。
2. **LTO 符号可见性保护**：
   - 定义宏 `DEFINE_STATIC_KEY_FALSE(name)` / `DEFINE_STATIC_KEY_TRUE(name)` 自动附加 `alignas(8) __attribute__((used))`；跨 TU 使用的 key 均使用外部链接（`extern`），避免 LTO 重命名或死符号裁剪导致 `.jump_table` 中的 `"i"(&key)` 失效。
3. **防止编译器合并/消除 `asm goto` 块与 `-Os` 反内联**：
   - `asm goto` 自身隐式带 `volatile` 语义，不会跨控制流被静默删除；同时将 `static_branch_*` 以及各子系统头文件中的薄封装谓词（如 `arch::cpu::has_init()`、`cpu::current_is_initialized()`、`arch::paging::pcid_enabled()`、`accounting::full_boundary_enabled()`、`timer::full_nohz_enabled()`）标记为 `[[gnu::always_inline]] inline`，避免 `-Os` 将其退化为 `call + test + jz`，确保每个调用点直接内联为 5 字节占位并生成独立的 `.jump_table` 条目。
4. **`-mcmodel=large` 翻译单元保护**：
   - 通过 `NAOS_CODE_PATCHING_ACTIVE`（要求 `NAOS_KERNEL_CODE_PATCHING_ENABLED && !defined(__code_model_large__)`）确保大代码模型引导单元永不发射 32 位 PC-relative 修补元数据。

### 4.5 两阶段安全 Patching 协议与冻结机制

#### 状态机

```
BOOT_EARLY（单核，允许直接 patch 或登记）
    │  ← 启动点 A：apply_alternatives() + static_key_commit_early()
    ▼
SMP_BRINGUP（AP 正在上线，禁止直接改写 .text；static_key_enable 仅更新逻辑标志并标记 dirty）
    │  ← 启动点 B：SMP::init() 汇聚屏障，所有 AP 停在安全自旋点，BSP 统一 patch 所有 dirty key
    ▼
FROZEN（多核运行态，Phase 1/2 冻结：再次调用 static_key_enable/disable 触发 KLOG_PANIC）
```

#### `SMP::init()` 安全汇聚屏障设计（对应 [smp.cc](file:///home/fox/code/naos/naos/src/kernel/smp.cc#L170-L202)）

利用现有 `SMP::init()` 的 `panic_stop_ready` 同步点扩展为两步轻量屏障（所有代码严格位于独立无 patch 函数内，禁止调用任何含 static key 的日志/分配函数）：
1. AP 在 `SMP::init()` 中调用完 `arch::SMP::init()` 后，原子递增 `smp_patch_barrier_arrived`，随后关中断并自旋等待 `smp_patch_barrier_released`。
2. BSP 等待 `smp_patch_barrier_arrived == arch::cpu::count() - 1` 后，关中断，执行 `static_key_commit_smp_ready()`（覆写所有 dirty static key 的 5 字节槽位 + 冻结表）并执行 `cpuid` 序列化。
3. BSP 设置 `smp_patch_barrier_released = true`（`memory_order_release`），AP 退出自旋后立即执行一次 `cpuid` 序列化并恢复中断，随后进入 `task::init()`。

#### `text_poke()` 抽象预留

所有代码写入统一经过 `arch::patch::text_poke(void *addr, const void *bytes, size_t len)`：
- **Phase 1/2**：校验地址在 `.text` 范围内后直接写入（当前内核映像为 RW 映射），不触发 KASAN（且 KASAN 模式下本模块已关闭）。
- **Phase 3（W^X 后）**：内部切换为 fixmap 临时 RW 页映射 + 写入 + `invlpg`，上层调用零改动。

---

## 5. 首批典型应用场景详细盘点

以下场景均基于当前 NaOS 内核源码实查得出，按收益与安全性分为两类：

### 5.1 Static Key 场景（启动后消除 `if` 判断）

| 序号 | 目标谓词 / 状态 | 所在文件与热路径分布 | 切换时机 | 语义与改造要点 |
| :--- | :--- | :--- | :--- | :--- |
| **1** | **`arch::cpu::has_init()`** | [arch/cpu.cc](file:///home/fox/code/naos/naos/src/kernel/arch/cpu.cc#L106)（`arch::cpu::current()`）、[arch/interrupt.cc](file:///home/fox/code/naos/naos/src/kernel/arch/interrupt.cc#L33)、[arch/exception.cc](file:///home/fox/code/naos/naos/src/kernel/arch/exception.cc#L25-L61)、[arch/klib.cc](file:///home/fox/code/naos/naos/src/kernel/arch/klib.cc#L61) | **启动点 A** | BSP 完成 `arch::cpu::init_runtime()` 后永久为 true；在 `arch::cpu::current()` 等极高频路径直接消除 `last_cpuid >= 1` 判断。 |
| **2** | **`cpu::has_init()` 与 `cpu::current_is_initialized()`** | [cpu.cc](file:///home/fox/code/naos/naos/src/kernel/cpu.cc#L48-L55)，辐射 **45+ 处热路径**：`slab.cc` (5 处)、`zone.cc` (5 处)、`ipc/invocation.cc` (7 处)、`ipc/invocation_state.cc` (6 处)、`ipc/channel.cc` (4 处)、`timer.cc` (7 处)、`accounting.cc` (7 处)、`task.cc` (6 处)、`interrupt.cc` (3 处)、`kobject.cc`、`vm.cc` | **启动点 A** (`cpu::has_init`) / **启动点 B** (`cpu_all_initialized_key`) | **关键 SMP 语义保护**：AP 启动窗口内 `current_is_initialized()` 对不同核结果不同，因此**不能**在 BSP 初始化时就把它变成全局 true！正确做法是定义 `cpu_all_initialized_key`（默认 false）：<br>`if (static_branch_likely(cpu_all_initialized_key)) return true; return current_is_initialized_slow();`<br>启动早期与 AP 上线期走精确的 per-CPU 慢路径；所有 AP 完成 `cpu::init()` 并在启动点 B 汇聚后一次性翻转为 true，之后 45+ 处调用全部零开销折叠。 |
| **3** | **`arch::paging::pcid_enabled()` / `invpcid_enabled()`** | [arch/paging.cc](file:///home/fox/code/naos/naos/src/kernel/arch/paging.cc#L493-L533)、[mm/vm.cc](file:///home/fox/code/naos/naos/src/kernel/mm/vm.cc#L1017-L1037)、[smp.cc](file:///home/fox/code/naos/naos/src/kernel/smp.cc#L51) | **启动点 B**（全核启用 PCID 后） | 消除每次地址空间切换（`vm_info_t::load_paging`）与 TLB shootdown 中的 `std::atomic_bool` acquire 读取。<br>**附带修复**：当前 [arch_runtime.cc](file:///home/fox/code/naos/naos/src/kernel/arch/arch_runtime.cc#L27-L61) 中 `finish_init` 在 BSP 路径提前 `return`，导致 BSP 未执行 `paging::enable_pcid()`；实施本场景时一并补齐 BSP 的 PCID 启用，确保全核特性一致。 |
| **4** | **`accounting.cc` 的 `full_boundary_active`** | [accounting.cc](file:///home/fox/code/naos/naos/src/kernel/accounting.cc#L14)（第 249、344、352、360、373、388、401 行，覆盖每次 syscall / IRQ / 异常边界） | **启动点 B** | 当前是 `volatile bool`，每次系统调用和中断进出都强制执行内存读取与分支；改为 static key 后，启用或禁用 full boundary accounting 均零分支开销。 |
| **5** | **`timer.cc` 的 `fast_event_clocks_ready` 与 `full_nohz_enabled()`** | [timer.cc](file:///home/fox/code/naos/naos/src/kernel/timer.cc#L320-L370)（`get_event_clock()`）、[timer.cc](file:///home/fox/code/naos/naos/src/kernel/timer.cc#L1407) | **启动点 B** | `get_event_clock()` 处于高频时钟路径，改为 static key 后消除 `fast_event_clocks_ready.load(acquire)` 和 `cpu::has_init()` 双重检查；`full_nohz_enabled()` 由启动参数决定，同样适合静态化。 |
| **6** | **`task::has_init()`** | [arch/klib.cc](file:///home/fox/code/naos/naos/src/kernel/arch/klib.cc#L61)、[syscall/comm.cc](file:///home/fox/code/naos/naos/src/kernel/syscall/comm.cc#L26)、[log.cc](file:///home/fox/code/naos/naos/src/kernel/log.cc#L392) | **Phase 2 可选 / 延迟至 `task::init` 后** | 注意 `task::init()` 在 `SMP::init()` 之后运行，若要在多核已放行后翻转需依赖 Phase 3 的运行期 IPI 同步；因此 Phase 2 中仅当 `task::init()` 早于冻结屏障或暂缓至 Phase 3 处理，**绝不**在无同步的并发多核窗口直接 patch。 |

### 5.2 Alternatives 场景（CPU 特性指令原地替换）

| 序号 | 目标路径 | 所在文件 | 替换内容 | 说明 |
| :--- | :--- | :--- | :--- | :--- |
| **1** | **FPU 上下文保存** | [arch/task.cc](file:///home/fox/code/naos/naos/src/kernel/arch/task.cc#L331-L340) | `xsave (%0)` → `xsaveopt (%0)`（特性 `feature::xsaveopt`） | 作为 Phase 1 首个端到端验证场景；消除 `cpu_has_xsaveopt()` 静态局部缓存与分支。 |
| **2** | **Usercopy SMAP 保护（预留）** | [usercopy.cc](file:///home/fox/code/naos/naos/src/kernel/usercopy.cc#L39-L53) | `nop3` → `stac` / `clac`（特性 `feature::smap`） | 后续开启 SMAP 时直接复用；注意异常恢复标签 `1:` 必须锚定在 `rep movsb` 上，避免影响 `recover_page_fault()` 对 `regs->rip` 的精确比对。 |
| **3** | **内存原语 ERMS/FSRM 加速（已实施）** | [memory_primitives.cc](file:///home/fox/code/naos/naos/src/kernel/memory_primitives.cc#L26-L135) | 大块拷贝（`>= 256B` ERMS / `>= 64B` FSRM）与清零（`>= 256B` ERMS）通过 `erms_enabled_key` / `fsrm_enabled_key` 静态分流到 `rep movsb`/`rep stosb` | 复用 [cpu_info.cc](file:///home/fox/code/naos/naos/src/kernel/arch/cpu_info.cc#L386-L387) 已探测的 `erms`/`fsrm` 特性，启动点 A 生效；`OS_KERNEL` 宏隔离以兼容宿主单元测试。 |

### 5.3 伴随热路径收口（已实施）

- **`accounting.cc` 手工 `patch_site()` 收口**：统一改用 `arch::patch::text_poke()` + `serialize_pipeline()`，并在 Debug / KASAN 构建下完全跳过 `.text` 写入（由 `full_boundary_enabled()` 语义兜底），确保 Debug/KASAN 零 `.text` 写操作。
- **`arch/task.cc` 消除 `cpu_xsave_mask()` 缓存分支**：在启动点 A 一次性初始化 `active_xsave_mask`，`save_sse_context()` / `load_sse_context()` 直接读取，消除静态局部缓存分支与函数调用。
- **`timer.cc` `nohz_off_key` 静态化**：在 `request_tick_restart()` 与 `restore_tick_locked()` 热路径使用 `nohz_off_key` / `full_nohz_key` 消除 `active_nohz_mode` 访存分支。

---

## 6. 安全性、约束与风险缓解

1. **禁止在 Patch 引擎与屏障路径中使用自身**：
   - `alternative.cc`、`static_key.cc`、`SMP::init()` 汇聚等待循环必须保持纯粹，严禁调用任何包含 static key 的辅助函数（如 `KLOG_*` 在屏障持有期间禁止调用，日志统计应在屏障释放后统一打印），防止自修改正在执行的指令或死锁。
2. **多核异构特性兜底**：
   - 启动点 A 默认基于 BSP 的 `cpu_info` 进行 Alternatives 替换；AP 上线后校验关键特性（如 `xsaveopt`、`pcid`、`invpcid`）与 BSP 一致，若不一致则报错或回退，防止在异常虚拟化配置下触发 `#UD`。
3. **Debug / KASAN 零侵入验证**：
   - Debug 与 KASAN 构建下 `.altinstructions`、`.altinstr_replacement`、`.jump_table` 必须为空（0 字节），可通过编译后 `readelf -S` / 链接断言验证，确保绝对不会产生意外代码修改。
4. **Release `-flto -Os` 反汇编门禁**：
   - 在 Release 产物的验证脚本中抽检 `.jump_table` 条目：确认每个 `code_offset` 指向的字节确实是合法的 5 字节 NOP（`0f 1f 44 00 00`）或 5 字节 JMP（`e9 xx xx xx xx`），且 `target_offset` 位于同一 `.text` 段内。
5. **可观测性**：
   - 启动完成后打印一行摘要日志：
     `patch: alternatives=N applied=M static_keys total=T early=X smp=Y fallback_patch=on|off frozen=yes`
     （Debug / KASAN 下打印 `patch: disabled (debug/kasan build)`，手动关闭 `NAOS_KERNEL_CODE_PATCHING=OFF` 时打印 `patch: disabled (build option off)`）。

---

## 7. 验证与性能验收计划

### 7.1 构建矩阵验证

| 构建配置 | 预期 `NAOS_KERNEL_CODE_PATCHING_ENABLED` | 验证重点 |
| :--- | :--- | :--- |
| `Debug` (`-DCMAKE_BUILD_TYPE=Debug`) | `0`（强制关闭） | 编译通过、`.jump_table`/`.altinstructions` 为空、QEMU 启动到 shell 正常 |
| `Release + KASAN` (`-DNAOS_KASAN_SHADOW=ON`) | `0`（强制关闭） | 编译通过、无 KASAN 误报、QEMU 启动正常 |
| `Release`（默认） | `1`（启用） | `-flto -Os` 编译通过、反汇编校验 5B 占位与表项合法、单核与 `-smp 4` QEMU 启动及 smoke 全通过 |
| `Release + Patch OFF` (`-DNAOS_KERNEL_CODE_PATCHING=OFF`) | `0`（手动关闭） | 作为同提交 A/B 性能基线对照组 |

### 7.2 功能与边界测试

- **CPU 特性矩阵**：在 QEMU 下分别测试默认 CPU、`+xsaveopt`/`-xsaveopt`、`+pcid,+invpcid` / `cmdline pcid=false`，核对启动日志中的 patched 计数与运行时行为。
- **SMP 并发压力**：`-smp 4` 启动后运行现有用户态与内核 smoke（`ipc-bench`、`rust-smoke-suite`），确认所有 AP 均正确执行了 `cpuid` 序列化且无 `#UD` / `#GP`。
- **冻结保护负向验证**：确保进入 `FROZEN` 状态后若存在误调 `static_key_enable()` 会立即 panic 暴露问题。

### 7.3 前后 Benchmark 对比方案（遵循 `KERNEL_FOUNDATION_PERFORMANCE_ADR.md` 与 `IPC_PERFORMANCE_MEASUREMENTS.md` 口径）

#### 1) 对照组构建与运行方式

使用同一 Git 提交构建两套完全同配置的 Release（非 KASAN）目录，仅切换 `NAOS_KERNEL_CODE_PATCHING` 开关：
- **Baseline（关闭）**：`build-release-patch-off`（`-DCMAKE_BUILD_TYPE=Release -DNAOS_KASAN_SHADOW=OFF -DNAOS_KERNEL_CODE_PATCHING=OFF`）
- **Candidate（开启）**：`build-release-patch-on`（`-DCMAKE_BUILD_TYPE=Release -DNAOS_KASAN_SHADOW=OFF -DNAOS_KERNEL_CODE_PATCHING=ON`）
- 对于 Alternatives 单项（如 `xsave` vs `xsaveopt`），还可额外用 `build-release-patch-on` + cmdline `alt_patch=off` vs `alt_patch=on` 进行同镜像对照。

运行环境固定为 QEMU Q35 + KVM（2 vCPU & 4 vCPU、512 MiB RAM、headless `-n`），经 `util/vcon.py` 驱动 guest 内基准程序；按 **`OFF → ON → OFF → ON`** 交错顺序各跑至少 **3 轮**（每轮先执行 warmup），消除宿主机频率漂移与后台抖动。

#### 2) Benchmark 负载矩阵

| 编号 | 负载与命令 | 覆盖的 Patch 场景 | 核心观测指标 |
| :--- | :--- | :--- | :--- |
| **M1（高频 Syscall / Accounting 微基准）** | 新增 `/bin/ipc-bench` 子项（或独立微基准）：紧循环执行 200,000 次轻量 syscall（如 `getpid` / `clock_gettime`） | `accounting.cc` 7 处 `full_boundary_active` + `cpu::current_is_initialized()` + `arch::cpu::has_init()` + `timer::get_event_clock()` | 单次调用 P50 / P95 / P99（ns）、吞吐（syscalls/s） |
| **M2（KernelView 高频热路径）** | `/bin/ipc-bench b5 --iters 5000 --warmup 500`（`ServiceDirectory.resolve`，零线程切换） | `syscall` + `accounting` + `ipc/invocation` + `kobject` + `slab` 中的 `cpu::current_is_initialized()` | P50 / P95 / P99（µs）、吞吐（calls/s） |
| **M3（异步控制面 RPC）** | `/bin/ipc-bench b2 --iters 2000 --warmup 200`（`0 B QD=1/16`、`64 B QD=16`） | `ipc/channel`、`ipc/invocation_state`、`timer`、`slab`、`zone` | P50 / P99（µs）、吞吐（calls/s） |
| **M4（FPU 上下文保存专项）** | 计时化 `/bin/ipc-bench` 的 `fpu-stress`（双线程高频触发 AVX/SSE 脏状态切换） | Alternatives：`xsave` → `xsaveopt` + `cpu::current_is_initialized()` | 单次切换 P50 / P99（ns）、总耗时变化 |
| **M5（PCID / 地址空间切换专项）** | 计时化 `/bin/ipc-bench` 的 `pcid-tlb-stress`（跨进程高频切换与 TLB shootdown） | Static Key：`pcid_enabled()` / `invpcid_enabled()`（`mm/vm.cc` & `smp.cc`） | 切换 P50 / P99（ns）、吞吐变化 |
| **M6（静态代码质量与体积）** | `readelf -S` / `objdump -d` 对比 `OFF` 与 `ON` 产物 | 全部已接入函数 | `.text` / `.altinstructions` / `.jump_table` 体积增量；热路径函数分支指令与 `lock`/`acquire` 访存指令减少数 |

#### 3) 验收与归档要求

- **无退化底线**：所有负载（M1–M5）在 `Patch=ON` 下不得出现统计显著的延迟劣化或吞吐下降；内核静态元数据段（`.altinstructions` + `.altinstr_replacement` + `.jump_table`）总增量控制在合理范围（预期数 KiB 量级）。
- **收益真实性**：M1（高频轻量 syscall）、M4（`xsaveopt`）与 M6（反汇编指令数/原子读消除）应呈现清晰、可复现的正向改善；若某项迁移点在微基准与端到端均无收益且增加维护复杂度，则按 `KERNEL_FOUNDATION_PERFORMANCE_ADR.md` 原则不强行合入。
- **实测归档**：完整交错 A/B 数据与 M6 静态产物对比已归档至 [`KERNEL_CODE_PATCHING_MEASUREMENTS.md`](KERNEL_CODE_PATCHING_MEASUREMENTS.md)，本决策记录状态已更新为 `Accepted（已实施）`。
