# ADR · 进程镜像、观测授权与用户态符号

- 状态：Proposed
- 日期：2026-12-12

适用于 [perf](USERSPACE_PERF_ADR.md) 和 [bpf](USERSPACE_EBPF_ADR.md)。两者是独立消费者，可分别构建和运行。本文定义共用契约，接口为评审草案，尚未分配正式 NaoIDL 标识。

## 1. 可撤销的进程授权

PID/TID 用于查找。启动策略为可观测目标登记授权，授权方通过受限 ServiceDirectory 发布的入口按调用方身份委派带租约的 Process view。操作者可在目标运行后领取。授权方保留单独的撤销权。系统进程枚举仍只发 inspect-only handle，普通 Process handle 不能自行增加权限。不增加 bootstrap 资源。[进程枚举](../idl/system/system_status.naidl#L5) · [对象授权及撤销](OBJECT_CALL_ADR.md#L367)

| 权限 | 允许的操作 |
| --- | --- |
| `process_image_inspect` | 读取授权镜像及可执行映射元数据 |
| `process_profile` | 开启本进程范围的用户采样，内核模式另需 `process_profile_kernel` |
| `process_debug_observe` | 建立执行断点通知及其有界事件队列 |
| `process_load_module` | 使用策略许可的系统模块和附加入口，限指定目标及代次 |
| `process_debug_control` | 受控暂停和恢复，按独立用途授权，两个工具首期均不需要 |

- 授权方持有 `LeaseControl.revoke()`。内核租约记录目标对象、镜像代次、持有者、权限上限、准许的模块及单调时钟到期时间。所有派生会话、受限映射与线程资源引用同一个有效状态。JIT 还需明确的目标侧授权。子租约和请求时长不能延长上限。
- 领取的 view、快照和管理会话绑定持有者，禁复制、转交和 fork 继承。需要交给目标的单消费者事件读端另行派生，限定目标、代次和一次 MOVE。授权方撤销、授权方控制端销毁或租约到期使该租约失效。关闭某个普通 Process handle 只关闭该 entry。工具退出时关闭其会话，内核不依赖工具发送清理请求。
- 创建、资源交付和数据读取提交时重查租约。撤销的提交点与交付提交点互斥。撤销后拒绝新操作，停止生产，丢弃未提交给消费者的数据，等待在途访问退出后释放资源。已成功交付的副本无法追回。会话独立保存终止原因并通知 epoll，允许查询无载荷终态。主动停止或采集时长届满时，授权仍有效即可排空。租约到期按撤销处理。
- `exec` 提交、目标退出或映射失效终止相应生产。旧会话只可在租约剩余期限内按各工具约定读取旧代次已提交的记录，禁止查询新镜像。重新附加需要新授权。终态优先级以撤销为最高。

## 2. 内核维护的镜像身份

| 标识 | 定义与变化 |
| --- | --- |
| `instance_id` | 既有进程实例身份，整个进程生命周期稳定，fork 子进程有自己的实例 |
| `exec_generation` | 每进程 u64，0 无效，首次安装镜像为 1。每次成功提交新地址空间递增一次，包括重新执行同一 ELF。fork 子进程从 1 开始 |
| `mapping_generation` | 每个 exec 代次内从 1 开始。可执行范围的新增、删除、重映射、执行权限或来源变化随 VM 提交递增。普通数据页变更不影响它 |
| `mapping_id` | 本代次内一次可执行映射的稳定标识，卸载再装到相同地址也分配新值 |
| `image_identity` | 原始 ELF 的 Build ID 或发布清单的等价强身份，用于匹配符号文件。相同文件可在多个实例或地址加载 |

内核在发布新地址空间时同步切换代次并使旧代次的活动操作失效。提交前失败保留旧值。提交后 loader 失败仍属于新代次。计数器耗尽拒绝发布，禁止回绕。运行期代次独立于 [image_enter 消耗的一次性 loader_generation](../naos/src/kernel/task/image_enter.cc#L79)。快照只对已完成映像交接的目标提供，加载中返回可重试状态。静态入口与 loader-first 采用同一规则。

### 2.1 快照与提交

```text
Process.snapshot_images() @rights(process_image_inspect)
  -> ImageSnapshot, instance_id, exec_generation, mapping_generation, count
ImageSnapshot.read_page(cursor, limit)
  -> entries[], next_cursor, done
ImageSnapshot.close()
```

快照为同一时点的不可变元数据，内核限制记录数、总字节和持有时间，分页不会混入新代次。每条记录含 mapping_id、镜像身份、虚拟地址半开区间、ELF 文件偏移和有效文件字节数、装载偏移、执行权限与来源类型。匿名 JIT 等无 ELF 来源的范围显式标记。快照不授予读目标内存、打开文件或取得 backing 的权限。符号文件由工具通过自己的文件授权取得。

- `perf` 携带快照的两项代次开启会话。内核原子校验后启用采样，后续映射变化终止首版会话，旧记录保留原快照。
- `bpf` 绑定进程实例和 exec 代次。Agent 装载和 JIT 发布也会改变映射，因此在 READY 后重新取快照，核对原目标 mapping_id、身份和入口文件偏移，再随安装请求提交当前两项代次。并发变化拒绝该请求。装好后仅被探测映射失效时撤该探针，无关模块变化不重定向探针。
- 两条路径都在实际提交点核验目标对象与授权。代次不匹配报告过期，调用方重新解析，禁止沿用旧地址或按同名模块自动重绑。探针与采样并用时，Agent 引起的映射变化同样会使旧版 perf 会话结束并说明原因。

## 3. 用户态共享库 libnaos_symbols.so

目标交付一个 Rust 实现的共享库，供 `perf`、`bpf` 两个 CLI 在各自进程内使用。与 [ld-naos 版本化 C ABI 和系统库集合](USERSPACE_DYNAMIC_LINKER_ADR.md#L99) 一同发布。无需在被观测进程中装入符号库。首期先把逻辑放进同一 crate，供 Linux 和静态 NaOS 工具测试。系统共享库装载就绪后两个 CLI 链接同一份 .so，静态测试不能代替共享库验收。符号库没有 Agent、rbpf 或采样会话依赖。

| 库 | 职责 |
| --- | --- |
| [object](https://docs.rs/object/latest/object/read/index.html) | 读取 ELF、程序头、Build ID、.symtab 和 .dynsym，建立双向索引 |
| [rustc-demangle](https://docs.rs/rustc-demangle/latest/rustc_demangle/) 和 [cpp_demangle](https://docs.rs/cpp_demangle/latest/cpp_demangle/) | Rust 和 Itanium C++ ABI 名称还原，保留原始链接名 |
| [addr2line](https://docs.rs/addr2line/latest/addr2line/) 与 [gimli](https://docs.rs/gimli/latest/gimli/) | 可选 DWARF 源码行和内联帧。首期仅有符号表也能工作 |
| [framehop](https://docs.rs/framehop/latest/framehop/) | 由 perf 单独使用，依据寄存器、栈窗口和 CFI 展开调用链 |

`naos_symbols_v1` 暴露带版本与尺寸的 C 函数表。输入为调用方已映射的只读 ELF 和可选 debug 字节、预期身份及映射记录。索引使用进程内不透明句柄。输入映射保持到 `close`，字符串和结果写入调用方缓冲区，容量不足返回所需字节。限制输入、解压、索引和结果规模，不跨 ABI 传 Rust 对象、释放对方分配的内存或传播 panic。

| 操作草案 | 约定 |
| --- | --- |
| `open(image, debug?, identity) -> index` | 验证 ELF、架构、边界及调试文件身份，错误文件不得参与解析 |
| `lookup_pc(index, mapping, pc) -> frame` | perf 按映射换算到 ELF 地址，返回原名、显示名与函数内偏移。缺符号回退到模块和偏移 |
| `lookup_function(index, name) -> candidates[]` | bpf 查询精确链接名或完整显示名，返回可执行文件段内的函数入口和文件偏移。重载或多义要求显式选择，禁止猜测首项 |
| `close(index)` | 释放索引及库内部缓存。各进程独立管理可变状态 |

按 ELF 的可执行 PT_LOAD 和有效文件范围校验换算，区分 ELF 虚拟地址、运行期地址与文件偏移。拒绝把 BSS、内联位置、未定义符号或不确定的范围作为探针入口。动态链接器的运行时导出查找和 BPF 对象装载仍归各自组件。库的版本、特性和依赖闭包以固定 NaOS 工具链交叉构建结果为准。

## 4. 联合验收

1. 以相同 PID 定位、错误实例、旧 exec 代次、同地址重新装载和分页中途映射变化验证快照一致性。覆盖 exec 准备失败、同文件 exec、fork、旧授权重用和计数器边界。
2. 验证 inspect-only 拒绝、两种工具互不借权、控制端退出、到期、撤销与批量读取同时发生。撤销后没有新数据提交，已满队列仍能观察终态。
3. 用同一组 BusyBox、Rust 和 C++ 重载函数验证名称到偏移再到地址的双向解析，覆盖 PIE、剥离符号、调试文件不匹配和损坏输入。两个 CLI 使用同一版 .so，确认只读代码页可共享，关闭其中一个工具不影响另一个。
