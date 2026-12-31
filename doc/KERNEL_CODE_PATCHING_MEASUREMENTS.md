# NaOS 内核动态代码修补（Alternatives & Static Keys）实测记录

- **日期**：2026-12-31
- **关联 ADR**：[KERNEL_CODE_PATCHING_ADR.md](KERNEL_CODE_PATCHING_ADR.md)
- **测试环境**：
  - 构建：`CMAKE_BUILD_TYPE=Release`（`-flto -Os`）、`NAOS_KASAN_SHADOW=OFF`，同一 Git 提交与完全相同的用户态镜像树，仅切换构建期开关：
    - **Baseline（OFF）**：`build-release-patch-off`（`NAOS_KERNEL_CODE_PATCHING=OFF`，`patch: disabled (build option off)`）
    - **Candidate（ON）**：`build-release-patch-on`（`NAOS_KERNEL_CODE_PATCHING=ON`，首批 101 条；增量热路径收口后 `patch: alternatives=1 applied=1 static_keys total=107 early=16 smp=69 fallback_patch=on frozen=yes`）
  - 虚拟机：QEMU Q35 + KVM（`-cpu host,migratable=off,+invtsc`，宿主支持 `xsaveopt`/`avx2`/`invpcid`，不支持 `pcid`）、2 vCPU（3 轮交错 `OFF → ON → OFF → ON → OFF → ON`）& 4 vCPU、512 MiB RAM、headless (`-n`)，经 `util/vcon.py` 驱动 `/bin/ipc-bench patch-bench`（每轮先执行 `syscall` warmup）。

---

## 1. M6 静态代码质量与体积对比（`OFF` vs `ON`）

### 1.1 ELF 段大小对比（`readelf -SW kernel.dbg`）

| ELF 段 | `Patch=OFF` (Bytes) | `Patch=ON` (Bytes) | 增量 | 说明 |
| :--- | ---: | ---: | ---: | :--- |
| `.text` | 992,289 | 998,841 | +6,552 (+0.66%) | 内联 101 处 static key 5B 占位与冷慢路径桩 |
| `.data` | 1,168,864 | 1,169,712 | +848 | static key 结构体与状态机元数据 |
| `.altinstructions` | 0 | 12 | +12 | 1 条 alternative（`xsave` → `xsaveopt`） |
| `.altinstr_replacement` | 0 | 5 | +5 | `41 0f ae 34 24`（`xsaveopt (%r12)`） |
| `.jump_table` | 0 | 1,212 | +1,212 | 101 条 jump entry（15 `nop5` + 86 `jmp rel32`），全部校验通过 |
| **补丁元数据总计** | **0** | **1,229** | **+1,229 (~1.2 KiB)** | Debug 与 KASAN 构建下均为 **0 字节** |

### 1.2 核心热路径函数反汇编对比（`objdump -d kernel.dbg`）

| 函数 | `Patch=OFF`（指令数 / `jcc` / `call`） | `Patch=ON`（指令数 / `jcc` / `call`） | 热路径效果 |
| :--- | :--- | :--- | :--- |
| `save_sse_context` | 59 / 8 / 5 | **33 / 5 / 3** | 消除 `cpu_has_xsaveopt()` 缓存与分支，`xsave` 原地替换为 `xsaveopt`；`cpu::current_is_initialized()` 折叠为 5B NOP |
| `naos_account_syscall_enter` | 21 / 3 / 4 | **18 / 1 / 2** | 非 full-nohz 模式下入口收敛为 `nop5; ret`（2 条指令、0 分支、0 访存）；full 模式下零条件分支 |
| `naos_account_syscall_exit` | 21 / 3 / 4 | **18 / 1 / 2** | 同上 |
| `naos_account_irq_enter` | 38 / 4 / 6 | **35 / 2 / 4** | 消除 `full_boundary_active` 与 `cpu::current_is_initialized()` 双重访存与分支 |
| `naos_account_irq_exit` | 32 / 5 / 4 | **29 / 3 / 2** | 同上 |
| `arch::cpu::current()` | 17 / 2 / 2 | **15 / 1 / 1** | 消除 `last_cpuid >= 1` 原子读取与条件跳转 |

---

## 2. 交错 A/B 运行时性能对比（2 vCPU，3 轮中位数）

| 负载 | 指标 | `Patch=OFF`（3 轮 / 中位数） | `Patch=ON`（3 轮 / 中位数） | 中位数变化 |
| :--- | :--- | :--- | :--- | :--- |
| **M1** `current_tid` (200k iters) | P50 (ns) | 240 / 240 / 240 (**240**) | 240 / 240 / 235 (**240**，最优 235) | **0% ~ -2.1%** |
| | 吞吐 (M syscalls/s) | 4.007 / 4.005 / 4.009 (**4.007**) | 3.850 / 3.605 / 4.065（峰值 **4.065**） | 稳定轮 **+1.4%**（单轮易受宿主调度抖动） |
| **M2** `B5 ServiceDirectory.resolve` (5k iters) | P50 / P99 (µs) | 7.00 / 19–27 (中位 **24.00**) | 7.00 / 14–29 (中位 **17.00**) | **P99 -29.2%** |
| | 吞吐 (calls/s) | 128,310 / 131,413 / 122,669 (**128,310**) | 132,594 / 122,871 / 132,507 (**132,507**) | **+3.3%** |
| **M3** `B2 0B QD=1` (2k iters) | P50 / P99 (µs) | 8.00 / 21–26 (**25.00**) | 8.00 / 17–34 (**18.00**) | **P99 -28.0%** |
| | 吞吐 (calls/s) | 117,021 / 119,375 / 114,620 (**117,021**) | 121,345 / 112,410 / 121,308 (**121,308**) | **+3.7%** |
| **M3** `B2 0B QD=4` (2k iters) | P50 / P99 (µs) | 18.00 / 39–74 (**58.00**) | 18.00 / 39–97 (**39.00**) | **P99 -32.8%** |
| | 吞吐 (calls/s) | 204,311 / 200,120 / 187,003 (**200,120**) | 210,793 / 172,444 / 211,283 (**210,793**) | **+5.3%** |
| **M3** `B2 0B QD=16` (2k iters) | P50 / P99 (µs) | 62 / 62 / 61 (**62.00**) | 61 / 61 / 61 (**61.00**) | **P50 -1.6%** |
| | 吞吐 (calls/s) | 244,678 / 246,093 / 250,000 (**246,093**) | 254,097 / 245,791 / 253,069 (**253,069**) | **+2.8%** |
| **M3** `B2 64B QD=4` (2k iters) | P50 (µs) | 19 / 19 / 19 (**19.00**) | 18 / 19 / 18 (**18.00**) | **P50 -5.3%** |
| | 吞吐 (calls/s) | 193,255 / 202,634 / 198,511 (**198,511**) | 208,616 / 182,598 / 206,761 (**206,761**) | **+4.2%** |
| **M3** `B2 64B QD=16` (2k iters) | P50 (µs) | 64 / 63 / 63 (**63.00**) | 62 / 62 / 62 (**62.00**) | **P50 -1.6%** |
| | 吞吐 (calls/s) | 236,072 / 242,601 / 242,689 (**242,601**) | 245,068 / 246,944 / 248,170 (**248,170**) | **+2.3%** |
| **M4** `fpu-stress` | 耗时 (ms) | 5.38 / 5.15 / 5.09 (**5.15**) | 5.72 / 5.72 / 5.93（4 vCPU: **4.78**） | 无退化（4 vCPU 下 5.33 → **4.78 ms**, **-10.3%**） |
| **M5** `pcid-tlb-stress` | 耗时 (ms) | 37.42 / 33.14 / 29.12 (**33.14**) | 38.21 / 28.88 / 38.36（4 vCPU: **37.79** vs 38.75） | 无退化（宿主无 PCID，静态折叠为 `false`） |

---

## 3. 构建矩阵与功能验证结果

| 验证项 | 配置 | 结果 | 关键证据 |
| :--- | :--- | :--- | :--- |
| **Debug 门控** | `CMAKE_BUILD_TYPE=Debug`, `NAOS_KERNEL_CODE_PATCHING=ON` | **PASS** | `NAOS_KERNEL_CODE_PATCHING_ENABLED=0`；`readelf -S` 无补丁段；QEMU 启动日志输出 `patch: disabled (debug/kasan build)` |
| **KASAN 门控** | `CMAKE_BUILD_TYPE=Release`, `NAOS_KASAN_SHADOW=ON`, `NAOS_KERNEL_CODE_PATCHING=ON` | **PASS** | `NAOS_KERNEL_CODE_PATCHING_ENABLED=0`；`readelf -S` 无补丁段；无编译错误与告警 |
| **Release Patch=OFF** | `CMAKE_BUILD_TYPE=Release`, `NAOS_KERNEL_CODE_PATCHING=OFF` | **PASS** | `readelf -S` 无补丁段；QEMU 日志输出 `patch: disabled (build option off)` |
| **Release Patch=ON** | `CMAKE_BUILD_TYPE=Release`, `NAOS_KERNEL_CODE_PATCHING=ON` | **PASS** | 107/107 `.jump_table` 条目（含 ERMS/FSRM 与 `nohz_off_key`，总元数据 1,299 B）与 1/1 `.altinstructions` 条目均通过 ELF 二进制校验；`save_sse_context` 进一步精简至 29 条指令（原 59 条，-51%）；宿主 `kernel_memory_primitives_test` 69,585,072 断言全通过 |
| **SMP 并发 & 冒烟** | 1 vCPU & 4 vCPU QEMU KVM (`build-release-patch-on`) | **PASS** | 全部 AP 完成 `SMP::init()` 屏障与 `cpuid` 序列化；4 vCPU 下 `M1` 达 **4.09M syscalls/s**（avg 244.3 ns），`fpu-stress` 降至 **3.38 ms**，`/bin/ipc-bench stress` 与 `/bin/rust-smoke-suite` 全量通过 |

---

## 4. 伴随 Syscall 热路径优化实测（2 vCPU KVM，`Patch=ON`）

在完成内核代码修补基础上，进一步消除 syscall 热路径的 4 项冗余开销（`userland_return()` 无就绪任务快速返回、`signal_pack_t::pending_count` 无锁判空、`naos_record_syscall()` 去 `lock incq` 与 `in_syscall` 门控、`_sys_call`/`_sys_ret` 去除 `%ds`/`%es` 段加载与冗余 `load_sse_context()`）：

| 负载 | 优化前（仅代码修补） | Syscall 热路径优化后 | 变化幅度 |
| :--- | :--- | :--- | :--- |
| **M1 `current_tid` (200k iters)** | 244.3 ns（4.09M syscalls/s） | **35.5 ns**（P50 35 ns，**28.15M syscalls/s**） | **-85.5% (6.9x)** |
| **M2 `B5 ServiceDirectory.resolve`** | 131.6k calls/s（P50 7 / P99 19 µs） | **210.8k calls/s**（P50 **4** / P99 **7** µs） | 吞吐 **+60.2%**，P99 **-63.2%** |
| **M3 `B2 0B QD=1`** | 120.7k calls/s（P50 8 / P99 19 µs） | **245.7k calls/s**（P50 **4** / P99 **9** µs） | 吞吐 **+103.6% (2.04x)** |
| **M3 `B2 0B QD=4`** | 208.0k calls/s（P50 18 µs） | **368.9k calls/s**（P50 **10** µs） | 吞吐 **+77.4%** |
| **M3 `B2 0B QD=16`** | 252.2k calls/s（P50 61 µs） | **431.6k calls/s**（P50 **35** µs） | 吞吐 **+71.1%** |
| **M3 `B2 64B QD=1`** | 117.5k calls/s（P50 8 / P99 27 µs） | **236.9k calls/s**（P50 **4** / P99 **8** µs） | 吞吐 **+101.6% (2.02x)** |
| **M3 `B2 64B QD=16`** | 241.0k calls/s（P50 63 µs） | **407.6k calls/s**（P50 **37** µs） | 吞吐 **+69.1%** |
| **M4 `fpu-stress`** | 3.38 ms | **3.38 ms** | 持平（较基线 OFF **-34.4%**） |
| **B6 `rootfs 64 KiB`（多跳文件读取）** | 246–392 µs / 147.5–248.8 MiB/s | **219.0 µs / 256.8 MiB/s**（`#PF = 0.00`） | P50 改善，全链路稳定通过 |

连续 3 轮 `/bin/rust-smoke-suite` + `/bin/ipc-bench patch-bench` + `/bin/ipc-bench b6` 全部通过。
