# ADR：NaOS 内核内存原语与字符串路径

- 状态：Accepted（通用实现已落地；性能矩阵与部分 KASAN 验收仍未完成）
- 日期：2026-12-08
- 范围：NaOS x86-64 内核的 `memcpy`、`memmove`、`memcmp`、`memset` 及现有字符串原语
- 相关文档：[总体架构](ARCHITECTURE.md)、[KASAN ADR](ADR_KASAN.md)、[数据面测量记录](DATAPLANE_MEASUREMENTS.md)

## 决策摘要

内核继续提供现有 freestanding C 符号、签名和返回约定。实现选择优先保证标准字节语义、任意合法对齐与重叠行为，并为普通 RAM 提供通用整数快路径；启动、异常、IRQ/NMI、KASAN 和 usercopy 边界继续可用。CPU 特性专用分流只在最终构建和目标机测量证明收益后启用。

## 背景

改造前的 Release `memcpy` 仅在源和目标都按 8 字节对齐时逐个复制 64 位字，任一端未对齐就整段逐字节复制。`memmove` 的前向路径把可能重叠的区间交给带 `restrict` 的 raw `memcpy`，反向路径则可能从未按 8 字节对齐的尾部进行 64 位解引用。`memcmp` 按 `char` 的符号比较字节，高位字节的顺序可能与 C 接口契约相反。`memset` 已有对齐后逐字填充的实现，可作为填充基线。当前实现已从 `common.cc` 迁至[内核内存原语源文件](../naos/src/kernel/memory_primitives.cc)。

宿主机热缓存的探索性测试表明，`rep movsb` 能降低 4 KiB 拷贝耗时，但部分短长度用例会变慢；收益目前只在单台 AMD Ryzen 9 9950X 环境观察到。调用尺寸分布和实际负载收益仍由阶段 0 建立。 [页表](../naos/src/kernel/arch/paging.cc) · [IPC](../naos/src/kernel/ipc/channel.cc) · [日志](../naos/src/kernel/log.cc) · [ServiceDirectory](../naos/src/kernel/service_directory.cc) · [KASAN runtime](../naos/src/kernel/mm/kasan.cc)

首轮交付要修正比较与重叠语义，降低普通 RAM 拷贝尤其是非对齐拷贝的成本，并保留启动、异常上下文及 KASAN 的调用契约。现有 freestanding C 符号、签名和返回约定继续由内核提供。mlibc、用户态 Rust 运行库和 Linux libipc 的内存原语各自沿用现有实现。 [内核声明](../naos/includes/kernel/common.hpp) · [内核构建](../naos/src/kernel/CMakeLists.txt) · [libipc 构建](../naos/libipc/CMakeLists.txt)

## 决策

| 接口 | 调用方契约与可观察结果 |
| --- | --- |
| `memcpy(dst, src, n)` | 源和目标各有 `n` 个可访问字节，非空区间互不重叠。返回原始 `dst`。Debug 可保留同地址原样返回的历史行为，并对两个方向的部分重叠报错。距离比较避免使用可能回绕的 `addr + n`。 |
| `memmove(dst, src, n)` | 支持任意对齐、同地址和两个方向的重叠，结果等价于先保存完整源字节再写入目标。返回原始 `dst`。 |
| `memcmp(lhs, rhs, n)` | 从低地址开始按 `unsigned char` 比较，由第一处不同字节决定返回负值或正值。相等返回 0。保留 `-1/0/+1` 的现有形式，调用方依赖返回值的符号。 |
| `memset(dst, value, n)` | 将 `value` 转为 `unsigned char` 后填充恰好 `n` 字节，返回原始 `dst`。清零沿用同一入口。 |

四个入口在 `n == 0` 时直接返回，无数据访问。非零长度的调用只读写声明区间内的字节，支持合法跨页区间以及恰好贴住对象或页边界的缓冲区。读写权限和对象生命周期由调用方保证。比较与填充遵循普通内存原语的语义，常量时间比较与编译器不可消除的擦除属于有独立契约的接口。 [memcmp 规范](https://man7.org/linux/man-pages/man3/memcmp.3p.html)

### 实现选择

#### 普通 RAM 的实现

| 原语 | 第一版 | 后续启用条件 |
| --- | --- | --- |
| `memcpy` | 定宽短拷贝覆盖 1、2、4、8 B 及相邻尺寸。通用循环按组搬运多个 64 位字，尾部用 8、4、2、1 B 收尾。非对齐和对齐地址走同一宽字实现。 | 用实际构建对比通用实现和 `rep movsb`，按尺寸及对齐数据确定快速路径的最小长度。只有短拷贝数据表明稳定收益时才启用 FSRM 对应的更低阈值。 |
| `memmove` | 同地址时无需搬运。发生重叠时，若目标地址小于源地址就从低向高搬运，若目标起点落在源区间内部就从高向低搬运。每次先完成当前块的读取再写入。两方向的内部实现都支持别名和非对齐。 | 区间不重叠时可共享 `memcpy` 的内部快路径。重叠路径先使用通用整数循环，保持 DF 为 0。 |
| `memcmp` | 首先修正无符号字节语义。Release 的普通 RAM 路径按 64 位字跳过相等区间，遇到不同的字再按地址顺序找首个差异。尾部逐字节处理。 | 比较基线与优化版在前部即不同、全部相等、后部才不同三类场景的成本。目标仅为 4、8、16 B 的调用可单独评估。 |
| `memset` | 保留首部对齐和字节重复模式，把宽字填充按组展开，处理所有剩余字节。零值和非零值均覆盖。 | 独立测试 `rep stosb` 的启动成本和大范围吞吐，以 ERMS 和实测数据决定是否启用。FSRM 的 `movsb` 结果不用于选择填充路径。 |

非对齐宽字访问使用显式 x86-64 加载和存储，或用经编译器验证、同时表达字节对齐与别名约束的类型实现。普通 `u64 *` 解引用无法同时表达这两条约束。`memmove` 的重叠路径始终避开带 `restrict` 的入口。比较可用非零 XOR 的最低置位定位小端序中的首个差异字节，再按无符号字节比较。`memcmp` 的宽字值本身只用于判等。 [GCC 类型属性](https://gcc.gnu.org/onlinedocs/gcc-15.2.0/gcc/Common-Type-Attributes.html)

#### CPU 能力与启动

当前代码只走通用整数实现；`cpu_info` 会记录 ERMS/FSRM 能力，但内存原语尚未按该能力分流。后续分流需复用 BSP 探测并在初始化后发布启用信息，短拷贝先按长度决定路径。热路径不得执行 CPUID、分配、加锁或日志。SMP 在特性信息发布前仍须可走通用实现。 [CPU 特性探测](../naos/src/kernel/arch/cpu_info.cc) · [架构启动顺序](../naos/src/kernel/arch/arch_runtime.cc) · [Intel 优化手册第 3.7.6 节](https://cdrdv2-public.intel.com/814198/248966-Optimization-Reference-Manual-V1-049.pdf#page=164)

运行路径只用通用寄存器与基础字符串指令。使用 `rep` 的代码以 DF 清零为入口约束，并核对启动、异常、IRQ/NMI/IPI 和 syscall 的汇编入口。反向搬运通过地址递减实现，避免在中断可达区间改变 DF。Release 与 Debug 的最终 ELF 都需核对 ABI、调用图和指令，特别是 LTO 后是否出现原语自调用、raw 路径回调 checked 入口或内核编译约束以外的寄存器指令。 [x86-64 psABI](https://gitlab.com/x86-psABIs/x86-64-ABI/-/blob/master/x86-64-ABI/low-level-sys-info.tex) · [KASAN ADR](ADR_KASAN.md#内存函数与-usercopy)

#### KASAN、早期引导与 I/O 边界

| 路径 | 集成要求 |
| --- | --- |
| KASAN copy、move、set | 公共入口与 `__asan_mem*` 分别检查完整源或目标范围，再调用现有 raw ABI。非零长度的同地址 `memmove` 也保持现有检查。保留调用点和读写方向，raw 代码及其依赖无插桩、无递归。KASAN 的 shadow 更新使用可在早期和报告闭包内执行的通用填充。 |
| KASAN compare、字符串 | 第一版采用编译器插桩的逐字节实现，继续按实际访问检查并在首个差异或 NUL 处停止。后续若引入非插桩宽字实现，需先设计对应的检查边界并验证 redzone 行为。 |
| Bootstrap 与紧急路径 | 保留现有 bootstrap copy、clear、length。启动参数解析可在运行期 CPU 探测前调用公共 `memcmp`，通用实现不依赖 per-CPU 数据、动态初始化或 shadow 就绪。盘点早期和 panic 调用链，验证诊断输出可独立工作。 |
| Usercopy | 保留用户地址校验、内核侧 KASAN 检查和原有 fault continuation。用户地址复制仍由 `usercopy` 处理，其指令位置与地址范围限定的缺页恢复独立验收。 |
| Framebuffer 与设备映射 | 通用快路径面向普通 RAM。Framebuffer 是输出路径，不提供读回 API。内核 early-console 用像素存储写入；`consoled` 把 scanout 映射到用户态并用用户态 `memcpy` 写 dirty rows。内核 `framebuffer_backend::write_bytes` 不是 `consoled` 的写路径，目前没有生产调用点。若修改用户态拷贝实现，需单独核实 UC/WC 映射下的访问宽度、顺序及 RAM 端 KASAN 检查。其他 MMIO 和设备共享控制区按映射及协议逐处审查。 |

[KASAN 入口](../naos/src/kernel/mm/kasan.cc) · [早期内存函数](../naos/src/kernel/early_memory.cc) · [启动参数解析](../naos/src/kernel/cmdline_bootstrap.cc) · [usercopy](../naos/src/kernel/usercopy.cc) · [framebuffer](../naos/src/kernel/framebuffer.cc) · [framebuffer 映射](../naos/src/kernel/terminal.cc)

#### 字符串和固定尺寸调用

- `strlen` 先改用 `size_t` 计数并直接返回长度，保留 NaOS 现有的空指针返回 0 行为。通用扫描停在首个 NUL。
- `strcmp` 改为按无符号字节排序，保留提前终止。盘点内外部调用点后，`strstr` 对空 needle 返回 haystack，包括空 haystack 的组合。`strcpy` 维持已有拷贝和终止符行为，增加边界用例。
- 对固定尺寸热点，先用反汇编与负载数据确认外部调用确有成本。例如内核使用的哈希 8 B 加载，可单独评估就地生成一条非对齐加载。改动须保留 KASAN 覆盖和共享头文件的 hosted 行为，继续沿用当前全局 `-fno-builtin` 策略。
- `memchr`、`strnlen`、页专用接口或等值比较接口由已确认的调用需求驱动。候选接口需有调用点、独立语义和可测收益，再纳入后续实现。

[内核内存与字符串实现](../naos/src/kernel/memory_primitives.cc) · [固定尺寸 inline helper](../naos/includes/kernel/mm/memory_intrinsic.hpp) · [哈希调用](../naos/freelibcxx/include/freelibcxx/hash.hpp) · [全局编译选项](../CMakeLists.txt)

## 后果

### 正面影响

- C 接口保留稳定，修正无符号比较和重叠复制的语义问题，并让对齐与非对齐普通 RAM 走同一通用实现。
- 通用路径不依赖启动后 CPU 探测、动态分配或 KASAN shadow 就绪，可供早期引导和异常路径使用。
- 字符串和固定尺寸优化须有独立调用点、KASAN 覆盖及测量依据，避免扩大接口而没有可验证收益。

### 成本与限制

- 当前通用实现没有按 ERMS/FSRM 分流；宿主探索结果来自有限平台，不能推导目标机或端到端收益。
- 宽字比较和复制必须维持别名、对齐、DF 与 KASAN 契约；Framebuffer/MMIO 不属于普通 RAM 快路径。
- CPU 特性分流、完整性能矩阵、常规 KASAN 正向/释放后访问和完整启动矩阵仍是开放事项。

## 实施记录与后续事项

| 阶段 | 交付 | 进入下一阶段的条件 |
| --- | --- | --- |
| 0. 基线与调用盘点 | 记录当前提交的尺寸、对齐及调用频次。准备可重复的 C++ 正确性测试、目标机计时脚本和代表性负载。检查 bootstrap、KASAN 报告和设备映射调用。 | 留存基线命令、环境和原始结果。给代表性调用点标出对应的验收用例。 |
| 1. 接口语义与边界 | 修正无符号比较和 `memmove` 的重叠实现，维持 C/KASAN ABI。将依赖重叠行为的复制调用改用 `memmove`，增加 framebuffer 专用访问路径及验证。 | 差分、保护页、KASAN 和启动用例通过。该阶段可独立合入。 |
| 2. 普通 RAM 快路径 | 引入通用短拷贝、宽字循环、比较和填充优化。按每项实测决定是否增加 `rep` 分流，逐一提交。 | 每项达到对应性能标准，回退路径通过正确性及启动验证。回退可直接移除对应分流，保留阶段 1 的修正。 |
| 3. 字符串与热点收尾 | 完成字符串兼容性修正。对固定尺寸加载、页拷贝和页清零检查是否仍有可量化的调用开销。 | 候选调用点变更有独立前后数据与 KASAN 证据，测量报告列出采用及延后项。 |

代码已覆盖四个内存原语和现有字符串入口；`memory::intrinsic::copy/equal` 为固定常量尺寸调用提供可内联路径，当前已用于上下文寄存器帧、ServiceDirectory UUID、ACPI 签名及 MurmurHash 的 8 B block load。MurmurHash3 的 block 地址改为从字节指针计算，避免对未对齐 `uint64_t *` 做指针运算；host 测试覆盖偏移 0–15 和多种输入长度。Release ELF 反汇编与性能门槛未作为本轮验收，不据此宣称端到端性能提升。

## 验证记录与开放事项

### 正确性与集成

- C++ 测试直接调用与内核共享的实现，通过独立逐字节参考实现验证结果与返回值。覆盖长度 `0..256`、64 B 和 4 KiB 边界两侧、源和目标的全部模 8 组合及代表性模 64 组合。源和目标分别在前后设置保护页，并用哨兵检查范围外字节。
- `memmove` 对多个小尺寸穷举同一缓冲区内的源和目标起点，覆盖零距离、重叠 1 B、距离小于一个机器字、跨 cache line、跨页，以及总长度不是 8 的倍数。另覆盖相邻但不重叠的区间和反向大块拷贝。
- `memcmp` 覆盖相等、首/中/末字节差异、多处差异、反序比较、`0x7f` 对 `0x80` 和 `0x00` 对 `0xff`。`memset` 覆盖 0、`0xff`、负数与高位超出 8 位的值。字符串覆盖页尾 NUL、空输入和高位字节。Framebuffer 写入测试覆盖非零偏移、部分写入和边界裁剪；不提供 framebuffer 读回测试或 API。
- KASAN 正向用例覆盖有效非对齐及跨页访问，负向用例隔离启动，分别验证源和目标的一字节越界及释放后访问，检查调用点、读写方向和报告只出现一次。覆盖显式 C 入口和 `__asan_mem*`。继续验证只有匹配用户范围与复制指令的 fault 才能由 usercopy 恢复。
- 完整构建 Debug、Release 和 KASAN，并用仓库 launcher 在独立 build 目录运行 SMP QEMU。覆盖通用路径和已启用快路径，核对实际选择和串口日志。缺少适配的 QEMU CPU 特性组合时，可用测试专用构建验证通用回退。正常启动达到交互 shell，专项用例验证 4 KiB 页拷贝、IPC 负载与终端滚屏，由各自的 wrapper 判定。内核测试夹具只在 opt-in 构建启用，若使用用户态 smoke 程序则由显式 `/etc/init.sh` 调用，同时向 stdout 和原生日志输出结果。 [仓库测试约定](../AGENTS.md) · [启动验收脚本](../tests/boot_smoke.py)

本轮另用宿主 `-fsanitize=address` 构建运行了 7 个内存原语测试，全部通过；`strcpy` 和 `strstr` 的宿主 ASan 反汇编包含逐字节 `__asan_report_load1` 检查，说明它们依靠函数体内的编译器插桩，不需要单独的 `__asan_strcpy`/`__asan_strstr` ABI。这是宿主验证，guest KASAN 证据见下文。

KASAN 负向夹具现由 `NAOS_TEST_KASAN_MEMORY=ON` 显式启用，并要求 `NAOS_KASAN_SHADOW=ON`；支持 `strcpy_write`、`strstr_read`、`memcpy_read` 和 `memcpy_write` 四种独立启动模式。测试在 `bsp_runtime_main()` 早期直接向早期串口写触发标记，再触发越界，以避开尚未刷新的运行期日志环。Release + KASAN 全量默认目标构建通过；四个 headless smoke 都在触发标记后收到预期的 `KASAN read/write failure=poisoned reason=partial` 并通过 wrapper。该构建以 10 秒 QEMU 上限运行每个 panic smoke；这验证了显式 C 字符串/内存入口对应的读写越界，不覆盖正向访问、释放后访问或 `__asan_mem*` 直接入口。另一次 90 秒常规 KASAN 启动未到 shell，串口停在 `platformd` 初始化阶段且无 KASAN 报告；常规 KASAN 启动暂不通过。本轮已按用户要求停止追加 KASAN 启动测试。

### 性能证据与发布条件

- **宿主 A/B 探索（不作为验收）**：AMD Ryzen 9 9950X，GCC 16.2.1，Hyper-V 虚拟化，ERMS/FSRM 可见，`steady_clock`，21 样本；benchmark 以改造前 `common.cc` 循环为模型，并直接调用当前 C ABI。首次运行未绑核、可在 32 个 CPU 间迁移且未记录宿主负载。中位汇总的 `memcpy`：8 B 1.11 ns → 2.40 ns（2.15×，回退）；256 B 3.73 ns → 3.59 ns（0.97×）；1 KiB 12.62 ns → 10.60 ns（0.84×）；4 KiB 65.88 ns → 42.31 ns（0.64×）；64 KiB 0.965 μs → 0.857 μs（0.89×）；2 MiB 36.43 μs → 34.73 μs（0.95×）。重叠 `memmove` 4 KiB 的目标在源之后/之前分别为基线的 0.61×/0.64×。旧的 32 B `memset` 展开在该轮测得 4 KiB 为 1.28×，因此将循环组宽改为 64 B。
- **绑核定向复测（仍不作为验收）**：同一 Ryzen 9 9950X、CPU 4、31 样本，两个重复。最终 64 B `memset` 候选相对 改造前循环基线的 p50 比值，1 KiB 两轮均为 0.834（7.03/5.86 ns、6.97/5.81 ns），4 KiB 均为 0.952（23.81/22.68 ns、23.91/22.76 ns）。8–16 B 基本持平，32 B 单轮有噪声，64 B 与 256 B 的热缓存结果改善；超过 LLC 的轮换缓冲区结果不一致。因此这次改动只支持热缓存 `memset` 的定向改善，不能推断流式或端到端收益。未绑核数据 P95 抖动明显；尽管 benchmark 源码已有矩阵，当前记录尚未报告完整矩阵结果。

- **绑核完整矩阵探索（不作为验收）**：本轮以 `-O3 -fno-builtin -fno-lto` 编译 `util/bench_kernel_memory_primitives.cc` 与当前内核实现，在 Ryzen 9 9950X、GCC 16.2.1、Hyper-V、ERMS/FSRM 可见的环境下，`nice -n 19 taskset -c 31` 单核运行 31 个交错样本；64 MiB 轮换工作集为检测到 32 MiB LLC 的两倍。宿主负载未记录，结果不能作为性能验收。热缓存 `memcpy` 的 16 个源/目标偏移组合取 p50 中位数：8 B 为 1.27→0.90 ns，16 B 为 1.16→2.32 ns，32 B 为 1.28→2.18 ns，64 B 为 1.63→2.35 ns，256 B 为 3.60→3.54 ns，1 KiB 为 11.18→10.06 ns，4 KiB 为 64.83→35.47 ns，64 KiB 为 792.72→632.36 ns，1 MiB 为 14.087→13.764 μs，2 MiB 为 29.550→29.457 μs（基线→候选）。因此目前只观察到热缓存 4 KiB 明显改善；256 B 和 1 KiB 未达到提议的 20% 门槛，16–64 B 有回退，尚不能接受这组快路径。大于 LLC 的完整 64 MiB 轮换 `memcpy` 扫描在 4 KiB、64 KiB、1 MiB、2 MiB 操作粒度的候选/基线耗时比分别为 1.017、0.996、1.012、0.962，整体接近持平。`memmove` 两种重叠方向与 `memset` 的轮换结果也未显示跨尺寸稳定收益。运行命令为 `stdbuf -oL nice -n 19 taskset -c 31 /tmp/naos-memory-bench-current 31 31`；原始输出在本次工作目录的临时文件 `/tmp/naos-memory-bench-current.out`，不作为仓库产物。

- 对同一台机器上的基线和候选使用相同配置、编译器和 LTO 参数。记录提交、CPU 和暴露的 CPUID 特性、虚拟化、计时来源、样本数及绑核参数。运行交错样本，避免计时区间内的分配、日志和重复初始化。分别报告已链接公共入口、底层实现和代表性调用路径的结果。
- 尺寸至少覆盖 0–8 B、16、32、64、256 B、1、4、64 KiB 和 1、2 MiB。当前 benchmark 已包含 0–8 B、16、32、64、256 B、1 KiB、4 KiB、64 KiB、1 MiB、2 MiB；热缓存 memcpy 使用源/目标偏移 `{0, 1, 3, 7}`，并对 4 KiB、64 KiB、1 MiB、2 MiB 操作包含大于检测到 LLC 的轮换数据集，现已记录完整矩阵的探索结果。正式验收仍须确认源/目标对齐组合是否覆盖目标调用分布、固定提交与构建参数，并在冻结宿主负载下重复交错样本；补充 `memcmp` 差异位置及零/非零 `memset` 结果解释。短操作报告每次耗时，长操作同时记录吞吐，中位数和 P95。
- 首轮提议门槛为在受测 ERMS 目标上，256 B 至 1 KiB 的典型非对齐拷贝和 4 KiB 页拷贝的中位耗时至少比基线低 20%。常见 8、16、32 B 用例、通用回退路径和对应的 IPC 往返 P95 的稳定回退控制在 5% 内。阶段 0 先确认计时噪声足以支持判定，再冻结代表性场景。回退超出门槛时分别调整对应路径或延后启用该项优化。
- 真实目标 CPU 或 KVM 用于性能验收，QEMU TCG 用于功能覆盖。至少记录一组 ERMS/FSRM 环境与一组通用回退数据，Intel/AMD 的跨平台阈值只有在对应机器实测后才发布。每个快路径交付须附命令、原始数据、最终 ELF 检查、相关启动日志和已验证平台范围。
