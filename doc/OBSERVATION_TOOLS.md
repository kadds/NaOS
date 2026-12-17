# NaOS 进程观测离线工具

`/bin/perf` 和 `/bin/bpf` 都使用 `libnaos_symbols.so`。BusyBox 和使用
`NAOS_USER_LINK_FLAGS` 的 C/C++ 工具在链接时生成 GNU Build ID。
`util/strip.sh` 把完整 ELF 保存在构建目录的 `debug/rfsroot/bin/*.dbg`，
剥离后的文件保留同一 ID。按需向分析环境提供对应的调试文件。

```sh
bpf lookup ELF BUILD_ID FUNCTION [--debug-file PATH]
perf symbolize ELF BUILD_ID PC MAP_START MAP_END FILE_OFFSET LOAD_BIAS [--debug-file PATH]
perf script -i FILE [--debug-file PATH] [--format folded]
bpf verify --program FILE --section .text
```

`BUILD_ID` 是不带前缀的十六进制字符串。前两条命令核对 ELF 和可选调试文件的
身份。`script` 只使用记录中的映射及显式指定的完整调试 ELF，不根据 PID 或文件中
的名称打开其他文件。缺少符号时保留模块名和十六进制偏移。默认按叶到根打印
perf script 文本，folded 按根到叶排序聚合，以进程名作为根。丢样及截断计数
输出到 stderr。

## .naosperf v1 离线输入

当前支持单个镜像中有文件来源的多个可执行范围，输入为已展开的 PC。尚未接入内核
采样、原始寄存器和栈窗口或 DWARF 展开。所有字段为小端，文件上限为 64 MiB。
记录布局见 [perf_script.cc](../naos/src/usr/bin/perf_script.cc)，下表使用
Python struct 格式，字段按磁盘顺序列出。

| 记录 | 格式 | 字段 |
| --- | --- | --- |
| 会话 | `<8sII4Q4I64s32s` | NAOSPERF、版本 1、长度 160、实例、exec 代次、映射代次、PID、Hz、模式位（用户 1、内核 2）、映射数、Build ID 字节数、二进制 ID、以 NUL 结尾的进程名 |
| 映射 | `<II5Q` | 类型 1、长度 48、映射 ID、运行时起点、文件有效字节终点（不含）、文件偏移、load bias |
| 样本 | `<IIQQ4I` | 类型 2、含 PC 的总长度、时间 ns、TID、CPU、标志、用户帧数、内核帧数 |
| 结束 | `<II3Q` | 类型 3、长度 32、样本数、丢样数、截断数 |

会话后有 1 至 128 条按起点递增、互不重叠的映射，随后最多 262144 条样本，
最后恰有一条结束记录。每条样本的固定头后先存用户 PC（最多 64 个），再存内核
PC（最多 32 个），每个 PC 为 u64，每组均从叶到根。混合样本必须设置标志位
0，导出时在两组之间插入 `[syscall]`。标志位 1 表示截断。

## BPF 对象预检

`bpf verify` 离线检查最多 1 MiB 的 ELF64 小端 ET_REL / EM_BPF 文件。
仅接受唯一的具名可执行节、无重定位、最多 4096 条指令的受限子集。
R1 初始指向 [64 字节事件](../naos/src/usr/bin/bpf_event.h)，R10 指向 512 字节
私有栈的末端。允许对齐的定长读取、栈存储、标量运算、前向分支和返回。
所有可达路径都必须初始化读出的字节和寄存器，退出时 R0 必须为标量。
不支持 helper、循环、指针运算或指针存储。预检不执行程序，也不授予附加或
JIT 权限。目标内 Agent 仍需自行校验获准的封存对象。

## 验证

构建完整默认目标后，使用带 BPF 后端的 Clang 运行下列测试。去掉 `--guest`
只测 Linux，最后两个参数可省略。QEMU 使用临时系统树和独立磁盘。

```sh
python3 tests/observation_smoke.py --build-dir build-debug --guest \
    --stackcollapse /path/to/FlameGraph/stackcollapse-perf.pl \
    --flamegraph /path/to/FlameGraph/flamegraph.pl
```

测试从实际 BusyBox 读取段、符号及 Build ID，用合成样本检查地址换算、输出和
错误输入。串口日志保存在 `build-debug/observation-kernel_out.log`，可选 SVG
保存在 `build-debug/observation-flamegraph.svg`。

## 过滤脚本和 JIT 回传

[示例脚本](examples/filter.bpf.c) 只保留 CPU 2 的事件，把 TID 加上事件序号作为
64 位返回值。入口返回 0 时只增加过滤计数。对所有命中返回 1 即可保留每条记录。

```sh
clang --target=bpfel -O2 -I naos/src/usr/bin -c doc/examples/filter.bpf.c -o build-debug/filter.o
cargo test --locked -p naos-bpf-agent
cargo test --locked -p servicekit --lib jit_agent
```

[Agent 核心](../naos/src/usr/rust/naos-bpf-agent/src/jit.rs) 在 Linux x86-64
使用 ADR 指定的 rbpf 提交。它直接借用通过校验的 ELF 节，编译一次，在每次
调用时只交给程序一份 64 字节事件副本。解释器只用于测试对照。对象授权和
封存由上层负责。NaOS 已接入消息协议和原生 Channel 测试，目标进程内的
受管线程、JIT 发布授权及在线附加仍待接入。

[协议](../naos/src/usr/rust/naos-bpf-agent/src/wire.rs) 使用一对双向 Channel
端点，每条消息都包含小端版本号、类型和总长度。结果不经文件系统传递。
每个结果最多含 16 条记录，最大消息 1200 字节，附带成功入队的批次序号和累计统计。

| 消息 | 方向 | 含义 |
| --- | --- | --- |
| READY | Agent → CLI | 编译发布成功，含指令数。断点安装另行确认 |
| ERROR | Agent → CLI | 对象、校验、编译、发布或执行阶段和限长错误原因 |
| RESULT_BATCH | Agent → CLI | 每条保留事件及对应的非零 u64 返回值 |
| STOP | CLI → Agent | 停止接收新事件 |
| DONE | Agent → CLI | 终态统计，不能用来判断目标内资源已全部释放 |

输出队列满时丢弃整批明细，累计被丢弃的结果条数。下次成功回传时可见新的计数。
成功交付按消息入队计，不代表 CLI 已消费。控制帧阻塞时保留一条并等待可写重试。
撤销时清除待发帧。在输入已排空的条件下，内核丢样、主动过滤、结果丢弃和成功
入队的条数之和是命中总数。内核丢样对应的脚本结果未知。通道永久断开时，
接收端不能从最后一个已收到的批次推断最终总数。

## Linux x86-64 动态附加预检

```sh
python3 tests/bpf_attach/run.py --build-dir build-debug

# 对已启动的测试目标运行自己的 .text 脚本
clang --target=bpfel -O2 -I naos/src/usr/bin -c doc/examples/count.bpf.c -o build-debug/count.o
python3 tests/bpf_attach/run.py --build-dir build-debug --program build-debug/count.o
```

需要允许当前用户对自己的线程申请 Linux perf 硬件执行断点。测试仅授权
`fixture!handle_request` 和当前提供的单节对象（上限 64 KiB）。测试启动器先
封存对象，再启动未链接 BPF runtime 的 C++ 进程。目标调用一次函数后才接收
附加请求。只有继承专用端点的控制器能发起请求。控制器用共享符号库从原始
ELF 解析入口，目标只允许装载固定的 Agent，并在目标内的独立线程运行 JIT。
收到 READY 后重新检查映射，提交时再核对代次和目标允许的入口。只有断点
启用回执到达后才打印 attached。接下来目标调用 37 次，解绑后再调用一次。
[计数示例](examples/count.bpf.c) 返回每次命中的序号。在没有丢样时应看到
37 条结果，最后一条为 `seq=37`、`value=37`。带 CPU 过滤的示例只在业务线程
实际运行于 CPU 2 时才会保留记录。

预检使用 Linux 的进程内协作入口、主线程硬件执行断点和 SOCK_SEQPACKET。
它不会向陌生 PID 写入内存，也不会在目标外执行脚本。当前 NaOS 内核已追踪
用户可执行映射 ID 和代次，尚未提供完整的受限 Process view、远端受管线程、
硬件断点会话和授权 JIT 发布，因此 NaOS 的 `/bin/bpf` 还不能在线附加。
