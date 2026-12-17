# ADR · NaOS perf 进程采样

- 状态：Proposed
- 日期：2026-12-12
- 首期面向 NaOS x86-64。Linux 用于验证解析、栈展开、过滤和火焰图工具兼容性。
- 相关架构见 [NaOS 用户态边界](ARCHITECTURE.md)、[Rust 用户态](RUST_NATIVE_USERLAND_ADR.md) 和 [MemoryObject](MEMORY_OBJECT_SHARING_ADR.md)。动态函数附加与用户态 JIT 见 [NaOS bpf](USERSPACE_EBPF_ADR.md)。

## 1. 首期交付

交付按需运行的 `/bin/perf`。操作者可以在授权范围内对**已经启动的进程**开启定时 CPU 采样，组合指定线程、CPU 和执行模式，导出可以直接生成火焰图的调用链。一次授权对应一个确定的进程对象，采样会话由 CLI 持有。

**perf 完全独立于 bpf。** 采样和展开无需 Agent、rbpf、JIT、调试断点、目标内辅助线程或模块装载授权。两个工具仅复用[进程镜像、授权与用户态符号契约](PROCESS_OBSERVATION_ADR.md)。符号库在分析工具自身进程中使用。

内核负责授权、定时采样、跨 syscall 捕获上下文及有界事件交付。`perf` 在用户态用 `framehop` 展开用户栈，用 ELF 符号表及配套调试文件还原 Rust、C 和 C++ 函数名。内核栈首期显示带 `[kernel]` 标记的十六进制地址，TID、CPU 和执行模式的交集由采样器直接判断。该路径可独立完成从采样到 folded 输出。[framehop](https://docs.rs/framehop/latest/framehop/)

## 2. 命令与输出

```sh
# 对运行中的进程采样。在 NaOS 上，--duration 设置采集上限。
perf record -p 123 -e cpu-clock:u -F 99 --call-graph dwarf --duration 10s -o run.naosperf

# 同时限定 TID、CPU 和采样模式。内核模式需要单独授权。
perf record -t 456 --filter-cpu 2 -e cpu-clock:k -F 99 -g --duration 10s -o kernel.naosperf

perf script -i run.naosperf --format folded > cpu.folded
flamegraph.pl cpu.folded > cpu.svg
```

- **沿用 Linux perf 常用参数。** `record -p PID` 选择单个进程，`-t TID` 选择单个线程并确定其所属进程，两者择一。支持 `-e cpu-clock:u|cpu-clock:k|cpu-clock:uk`、`-F HZ`、`-o FILE`、`-g` 和 `--call-graph dwarf`。`-g` 在 NaOS 首期默认用 DWARF 展开用户栈，内核栈用 frame pointer。省略调用栈选项时采集指令地址。首期默认事件为 `cpu-clock:u`，默认频率为 99 Hz。显式选择内核模式时缺少权限即报错。命令帮助和错误信息公布可用的事件与参数。[Linux perf record](https://man7.org/linux/man-pages/man1/perf-record.1.html) · [事件模式修饰符](https://man7.org/linux/man-pages/man1/perf-list.1.html)
- **NaOS 扩展。** `--filter-cpu CPU[,CPU...]` 可与 `-p` 或 `-t` 一起使用，表示对已授权目标取 CPU 交集。Linux 上游的目标校验会在使用 PID/TID 时覆盖 `-C`，所以组合过滤使用单独的参数名。`--duration SECONDS` 设置有限采集窗口。工具处理用户中断时显式结束会话并尽可能排空已提交的样本。[Linux perf 目标校验](https://github.com/torvalds/linux/blob/master/tools/perf/util/target.c)
- **输出兼容到文本层。** `perf script -i FILE` 默认输出可供现有 `stackcollapse-perf.pl` 消费的文本，包含进程名、PID/TID、CPU、时间和事件，下面跟随调用链。`--format folded` 直接导出聚合结果，每行是根到叶的帧名，末尾为样本计数。分析机器可用 FlameGraph 或 Inferno 生成 SVG。交互式 JSON 可以在有 Speedscope 导入需求时按其公开 schema 增加。[perf script](https://man7.org/linux/man-pages/man1/perf-script.1.html) · [FlameGraph](https://github.com/brendangregg/FlameGraph) · [Speedscope schema](https://www.speedscope.app/file-format-schema.json)
- **记录文件。** `.naosperf` 是 NaOS 自己的带版本记录格式，保存原始样本和映射，供之后重新符号化、过滤和出图。首期的 Linux 互通以命令和 `perf script` 文本为验收面。二进制 `perf.data` 对接作为独立的互操作里程碑。[Linux perf.data 格式](https://github.com/torvalds/linux/blob/master/tools/perf/Documentation/perf.data-file-format.txt)

一条预期的 folded 记录如下。内核模式表示采样时线程执行在内核态。对于同一次 syscall 中的混合调用栈，用户态调用方仍保留在栈的上游。

```text
app::main;Worker::run();[syscall];[kernel] 0xffffffff80201340 37
```

## 3. 按进程授权与会话

用现有的 `Process` capability 作为调用对象，新增独立的 `process_profile` 权限。采集内核模式再校验独立的 `process_profile_kernel` 权限。PID/TID 只作定位键。调用端从已授权的启动器、调试环境或管理策略取得目标 capability。首期由显式启用 profiling 的启动策略向操作者委派特定进程的 capability，允许目标运行一段时间后再附加。现有 `SystemStatus.list_processes` 发出的 inspect-only handle 只能读取状态。会话记录当前镜像代次，进程退出、`exec`、授权撤销、会话关闭、计时到期时停止，`fork` 子进程独立授权。[进程枚举](../idl/system/system_status.naidl#L16) · [Process 协议](../idl/system/process.naidl#L108)

- 由授权方签发受限 Process view，包含 `process_profile` 和 `process_image_inspect`。采样前调用 `Process.snapshot_images()`，保存快照及实例身份。用同一 Process view 提交快照代次。`open_profile` 在启用时核验租约、进程实例、两项代次、TID 归属、CPU 集合、频率和记录预算。代次过期时重新取得并解析快照。V1 每个目标至多一个活动会话，交付失败回收未交付会话。
- 用户态通过现有 epoll 等待会话可读与结束。主动停止、采集时长届满、目标退出、映射变化或 `exec` 后，在租约仍有效时可排空旧记录。`stop` 幂等。授权方主动撤销或租约到期时立即停止生产，禁止新的读取提交，丢弃剩余数据。终态与队列分开保存，仍能查询结束原因。关闭普通 Process handle 不触发递归撤销。
- 寄存器、用户栈字节和内核地址属于受权采样数据。`read_batch` 仅向会话拥有者提供数据，输出文件采用拥有者可读写的权限。公开的 folded 或 SVG 只含解析后的帧标签和计数。

### 3.1 参数草案

下列是 NaoIDL 风格的接口示例，只用于评审参数和行为。正式 schema 在实现时分配方法 ID、scope 和 UUID。

```text
Process.open_profile @rights(process_profile)
  request
    u64 exec_generation
    u64 mapping_generation
    u32 sample_hz
    u64 duration_ns
    vector<u64, 64> tids       // 空列表选择该进程的所有线程
    vector<u32, 64> cpus       // 空列表选择所有在线 CPU
    u8 mode_mask               // USER = 1，KERNEL = 2，可同时设置
    u32 user_stack_bytes       // 0 表示只采 IP
    u16 kernel_max_frames
  response
    handle<profile_session> session
    u64 exec_generation
    u64 mapping_generation
    u32 effective_sample_hz

ProfileSession.read_batch
  request
    handle<memory_object, memory_object_write + memory_object_map + transfer, duplicate> buffer
    u64 offset
    u64 capacity_bytes
  response
    u64 written_bytes
    u64 records
    u64 dropped_samples
    u64 truncated_samples
    u64 next_record_bytes
    u8 state

ProfileSession.stop
  response
    u8 stop_reason

ProfileSession.status
  response
    u8 state
    u8 stop_reason
```

会话 handle 默认绑定持有者。请求包含 KERNEL 时，内核在接纳阶段检查额外权限。读取只写完整记录，缓冲区放不下下一条时返回其大小。读侧按照已提交的记录推进游标，错误返回时保留有待读取的记录。记录格式按版本区分会话头、映射、样本和结束统计，均携带可验证的长度。带栈快照的样本声明栈起始虚拟地址、已复制长度和截断原因。版本、记录大小和导入总量的校验在分配内存之前执行。

首期建议默认用户栈窗口为 8 KiB、内核回溯深度为 32 帧。内核根据会话预算限制采样频率、持续时间、用户栈窗口、内核回溯深度和总缓冲区大小。授权范围外的请求、未知模式位和超出上限的显式请求均返回错误。采集文件记录实际生效的配置，方便核对样本次数和截断比例。

## 4. 采样、映射和组合过滤

### 4.1 采样和混合栈

在 x86-64 可取得原始寄存器的定时器中断路径上，为每 CPU 维护限速采样 deadline。匹配命中时，采样在调度切换前归属给实际被中断的线程。记录包含时间戳、CPU、TID、镜像代次、采样模式和相应的栈数据。中断路径使用预分配的有界缓冲区和无缺页读取，队列满时递增丢样计数。遇到不可读页、无效帧或栈深超限保留能验证的部分，并标记截断。[NaOS 定时器中断](../naos/src/kernel/arch/local_apic.cc#L378) · [中断寄存器](../naos/includes/kernel/arch/regs.hpp#L8)

- **用户态命中。** 从中断寄存器获取用户 IP；请求调用栈时额外采集有上限的用户栈窗口和 `framehop` 所需的寄存器。开发机和 NaOS 用户态都通过同一展开逻辑解析 CFI。
- **内核态命中。** 在目标线程的有效内核栈范围内做有界 frame-pointer 回溯。对于活跃 syscall，另取该线程的有效 syscall 入口上下文作用户态锚点，用 `[syscall]` 拼接。IRQ、异常和失效的 syscall 上下文按实际来源标记，避免把无关的 CPU 中断算作目标线程的 syscall。首期保留内核帧地址和运行镜像身份以供后续解析。[内核 frame-pointer 构建](../naos/src/kernel/CMakeLists.txt#L23) · [syscall 入口寄存器](../naos/src/kernel/arch/task.cc#L145)

### 4.2 用户态映射与符号

以[公共快照和符号库](PROCESS_OBSERVATION_ADR.md)为准，`.naosperf` 会话头和映射表记录 `instance_id`、`exec_generation`、`mapping_generation`，每条映射带 `mapping_id`。离线分析只读记录与本地授权的符号文件，禁止按当前 PID 查询替换历史映射。`perf script` 调用 `libnaos_symbols.so` 的 `lookup_pc` 做用户态符号化，`framehop` 在 perf 内负责栈展开。

采集开始前，在同一镜像代次取得授权进程的可执行映射快照。记录真实虚拟地址范围、文件偏移、装载偏移和原始镜像身份。首期覆盖内核装载的静态 `ET_EXEC` 主镜像，并验证地址换算可以表示非零 load bias。接入现有 `ET_DYN` / PIE 装载路径时，通过 `ld-naos` 的映射提交记录保留原始 ELF 身份，避免将其私有 MemoryObject 误当作原文件。首期在 `exec` 或可执行映射集合发生变化时结束会话并保留旧样本。需要采集动态加载和卸载全过程时，再记录有序的映射代次事件。[内核 ELF 映射](../naos/src/kernel/task/binary_handle/elf.cc#L133) · [ld-naos 映射后端](../naos/src/usr/rust/naos-elf-loader-core/src/naos_image_mapping.rs#L106)

用户态把采样 IP 换算为 ELF 地址，再从同一链接产物的 `.symtab`、匹配的调试文件或可用的 `.dynsym` 查名。Rust 使用 `rustc-demangle`，C++ 使用 `cpp_demangle`，查不到时输出 `模块+偏移`。镜像和符号文件通过 build ID 或打包提供的等价身份匹配。profiling 构建为 Rust 与 C++ 生成并保留适用于异步采样的 CFI。当前普通 Rust 链接脚本会丢弃 `.eh_frame`，freestanding C/C++ 构建禁用了异步展开表，因此要在 profiling 配置里显式调整，并检查成品的展开覆盖。[Rust 链接脚本](../naos/src/usr/rust/link.ld#L60) · [C/C++ 编译配置](../CMakeLists.txt#L156) · [C++ 反修饰](https://docs.rs/cpp_demangle/latest/cpp_demangle/)

首期提供 `perf script --debug-file PATH` 作为单镜像场景的 NaOS 扩展，允许离线分析时显式指定 BusyBox 或验收夹具的调试文件。工具先核对镜像身份，再使用其中的符号和 CFI。内核帧格式固定为 `[kernel] 0x…`，不同地址保留为不同帧，避免将内核开销聚合成一个无法区分的节点。

BusyBox 是首个用户态真实负载。现有构建已经生成 `debug/rfsroot/bin/busybox.dbg`，其中有 `.symtab`，现有成品可查到 `ash_main` 和 `grep_main`。用它验证同一构建的符号匹配和名称还原，再用独立的 Rust → C++ → syscall 夹具验证混合栈。BusyBox 的现有 `.eh_frame` 是否覆盖目标函数，以实测为准。[BusyBox 构建](../naos/src/usr/busybox-build.cmake#L81) · [保留调试产物的脚本](../util/strip.sh#L8)

### 4.3 组合过滤

内核在复制栈之前计算 `TID 命中 AND CPU 命中 AND 采样模式命中`。同一字段列出的多个值取并集。模式判定使用采样瞬间的执行级别，因此内核模式样本可以携带一段用户调用链。过滤结果只影响已授权目标的数据，TID 和 CPU 选择不能扩大权限。

### 4.4 syscall 边界的展开信息

完整混合栈需要补齐**被采样程序**经过的 syscall 封装。当前 `busybox.dbg` 中 `read`、`write` 的入口有展开记录，而 `_na_invoke_submit`、`_na_memory_map` 的入口无对应记录。mlibc 的 `SYS_CALL` 和 Rust `naos-sys` 的汇编桩都在 `syscall` 前压入寄存器。profiling 构建应为这些桩的压栈、弹栈和返回点提供正确的 CFI，保留现有 syscall ABI，并检查实际采样位置的展开覆盖。BusyBox applet 自身也要用 profiling 配置生成异步展开表。验收样本从 syscall 保存的用户态 PC 出发，能跨过封装回到 Rust 或 C/C++ 调用者。[mlibc syscall 桩](../naos/libc/mlibc/sysdeps/naos/generic/generic.cpp#L67) · [Rust syscall 桩](../naos/src/usr/rust/naos-sys/src/syscalls.S#L3) · [BusyBox 编译选项](../naos/src/usr/busybox-build.cmake#L22)

## 5. 交付顺序与验收

| 里程碑 | 通过条件 |
| --- | --- |
| 独立交付 | 不安装 bpf、Agent 或 rbpf，只授权映射查询与用户采样，完成 BusyBox 的 record、script 和 folded 导出。目标不新增线程，采样不申请 JIT 权限 |
| 映射与租约 | 快照与启动之间发生 exec 或映射变化时拒绝旧代次。运行中映射变化结束会话，旧样本可离线还原。撤销和读取并发时无越权提交，队列满仍可查询终态 |
| 进程授权与 IP 采样 | 目标先启动，之后按已授予的 capability 开启采样。inspect-only 权限被拒绝，内核模式需要额外权限。验证退出、exec、撤销、超时和取消。队列压力下目标继续运行，丢样可观察。 |
| 用户映射与符号 | 对已经运行的 BusyBox 采样，采样地址映射回同一次构建的 `busybox.dbg`，报告能显示已知 applet 函数名。覆盖错误符号文件、镜像代次变化、非零装载偏移换算和地址无法解析时的回退。 |
| 混合调用栈 | 用带 CFI 的 Rust 和 C++ 夹具触发 syscall，在同一条链中看到 Rust 和 C++ 名称、`[syscall]` 和十六进制内核帧。覆盖栈截断、无 CFI 时的部分链和符号剥离场景。 |
| 组合过滤与输出 | 用多个线程、CPU 和用户态/内核态负载验证三项交集。将 `perf script` 默认输出交给上游 `stackcollapse-perf.pl`，与工具直接输出的 folded 调用链和计数一致，并能生成 SVG。 |

先运行 Linux 的 `cargo test --locked --workspace`，再用固定 NaOS Rust 工具链完成默认目标构建。QEMU 通过显式选用的 `/etc/init.sh` 运行验收，检查选定构建目录的 `kernel_out.log`；guest smoke 的诊断和结果同时写入 `_s_log` 与 bootstrap stdout。正常启动路径负责启动和监督系统服务。

已确认现有 BusyBox 调试产物包含用户符号。采样会话、混合栈、组合过滤和输出互操作以本节验收为准。
