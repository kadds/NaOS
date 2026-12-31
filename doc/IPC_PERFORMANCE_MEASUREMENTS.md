# NaOS IPC 端到端性能优化实测记录

- **日期**：2026-12-31
- **关联 ADR**：[IPC_PERFORMANCE_ADR.md](IPC_PERFORMANCE_ADR.md)
- **测试环境**：
  - 构建：`CMAKE_BUILD_TYPE=Release`、`NAOS_KASAN_SHADOW=OFF`
  - 虚拟机：QEMU Q35 + KVM、2 vCPU & 4 vCPU、512 MiB RAM、headless (`-n`)，经 `util/vcon.py` 驱动 `/bin/ipc-bench`
  - 对比组：**Phase 0 基线**（优化前） vs **Phase 1–4 全量闭环后**（含 `mlibc` `_na_invoke_call` & 注册文件区、`libipc` 原位构造 & per-CPU 预算钩子、内核请求 SBO/freelist、`BlockDevice`/`File` IDL 预注册区域、同核 Direct Handoff 调度及全部边界加固）

---

## 1. 核心 A/B 对比汇总

### 1.1 B5：`KernelView` 高频调用（`ServiceDirectory.resolve`，1000 次迭代）

| 指标 | Phase 0 基线 | 优化后（2 vCPU / 4 vCPU） | 变化幅度 |
| :--- | ---: | ---: | :--- |
| **P50 延迟** | 85.00 µs | **7.00–9.00 µs** | **-89% ~ -91.8% (12.1x)** |
| **P95 延迟** | 134.00 µs | **10.00–11.00 µs** | **-91.8% ~ -92.5%** |
| **P99 延迟** | 227.00 µs | **35.00–57.00 µs** | **-74.9% ~ -84.6%**（达标 G5 ≤ -70%） |
| **吞吐（calls/s）** | 13,094.5 | **97,713–122,669** | **+646% ~ +837% (7.5x–9.4x)** |
| **上下文切换 / call** | 3.51 | **0.00** | **-100%（零线程切换）** |

### 1.2 B2：异步控制面 RPC（Tokio + `servicekit`，`ClientEnd` 完成队列）

| 负载 | 指标 | Phase 0 基线 | 优化后（2 vCPU） | 优化后（4 vCPU） | 变化幅度 |
| :--- | :--- | ---: | ---: | ---: | :--- |
| **0 B, QD=4** | P50 / P99 (µs) | 35.00 / 68.00 | **18.00–19.00 / 48.00–99.00** | 24.00 / 142.00 | **P50 -45.7% ~ -48.6%** |
| | 吞吐 (calls/s) | 104,362.3 | **180,310–201,167** | 126,614 | **+73% ~ +93% (1.93x)** |
| | Syscalls / call | 15.85 | **10.29** | **10.29** | **-35.1%** |
| **0 B, QD=16** | P50 / P99 (µs) | 125.00 / 208.00 | **63.00–77.00 / 108.00–187.00** | 78.00 / 441.00 | **P50 -38.4% ~ -49.6%** |
| | 吞吐 (calls/s) | 116,240.9 | **181,519–240,718** | 178,385 | **+56% ~ +107% (2.07x)** |
| | Syscalls / call | 13.88 | **7.86–7.88** | **7.88** | **-43.4%** |
| **64 B, QD=1** | P50 / P99 (µs) | 12.00 / 59.00 | **8.00 / 33.00–66.00** | **8.00 / 43.00** | **P50 -33.3%** |
| | 吞吐 (calls/s) | 72,453.3 | **94,985–108,933** | **97,590** | **+31% ~ +50%** |
| | Syscalls / call | 24.08 | **20.04–20.06** | **20.06** | **-16.7%** |
| **64 B, QD=16** | P50 / P99 (µs) | 136.00 / 220.00 | **65.00 / 131.00–288.00** | **65.00 / 222.00** | **P50 -52.2%** |
| | 吞吐 (calls/s) | 108,771.9 | **194,701–220,102** | **188,988** | **+79% ~ +102% (2.02x)** |
| | Syscalls / call | 13.85 | **7.86–7.87** | **7.89** | **-43.2%** |

### 1.3 B3 / B3-SESSION：`MemoryObject` 数据面（瞬态 `MemoryView` + `POPULATE` vs 预注册 `SessionRegionPool`）

| 模式 | 块大小 | P50 / P99 (µs) | 吞吐 (MiB/s) | `#PF` / req | TLB Shootdown / req | Syscalls / req |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| **B3 (MemoryView + POPULATE)** | 4 KiB | 95.00–117.00 / 164.00–455.00 | 29.42–37.83 | 1.01 | 1.00 | 20.19–20.27 |
| **B3 (MemoryView + POPULATE)** | 64 KiB | 96.00–128.00 / 169.00–801.00 | **385.9–600.4** | **2.00**（原 16+） | 1.00 | 20.23–20.26 |
| **B3-SESSION (预注册持久映射)** | 4 KiB | 88.00–108.00 / 183.00–357.00 | 32.67–39.66 | **0.00** | **0.00** | **13.17–13.24** |
| **B3-SESSION (预注册持久映射)** | 64 KiB | 88.00–116.00 / 164.00–485.00 | **461.4–635.6** | **0.00** | **0.00** | **13.16–13.56** |

### 1.4 B4：多连接高并发扇入（`Server::next` 消除 $O(Q \times E)$ 退化 + 轮询公平游标 + Mio O(1) Slab + Per-CPU 信用分片）

| 客户端数 ($E$) | 总请求数 | P50 / P95 (µs, 2 vCPU) | 吞吐 (calls/s, 2 vCPU) | Syscalls / call |
| :--- | ---: | ---: | ---: | ---: |
| **1** | 64 | 9.00–10.00 / 12.00–15.00 | 84,322–90,523 | 20.84 |
| **16** | 992 | 80.00–81.00 / 124.00–163.00 | **150,668–170,505** | **10.80–10.82** |
| **64** | 960 | 349.00–451.00 / 771.00–786.00 | **109,702–139,130** | **10.95–10.97**（无随 $E$ 线性增长） |

### 1.5 B6：真实端到端多跳 POSIX 文件读取（`app → vfsd → tmpfsd / ext4d → virtioblkd`）

| 文件系统与块大小 | Phase 0 基线 (P50 / MiB/s) | 优化后实测 (P50 / MiB/s) | 说明 |
| :--- | :--- | :--- | :--- |
| **tmpfs 4 KiB** | 189.00 µs / 25.44 MiB/s | **44.00–45.00 µs / 71.74–77.24 MiB/s**（**2.82x–3.04x**） | P50 延迟稳定下降 ~76% |
| **tmpfs 64 KiB** | 281.00 µs / 207.19 MiB/s | **100.00–255.00 µs / 229.5–505.8 MiB/s**（峰值 **2.44x**） | Rust `std::fs` 仍走非注册 `File.pread`，C/C++ `mlibc` 现已走 `pread_registered` |
| **rootfs (ext4d) 64 KiB** | 243.00 µs / 236.63 MiB/s | **246.00–392.00 µs / 147.5–248.8 MiB/s**（**`#PF = 0.00`**） | `ext4d ↔ virtioblkd` 全链路已切换至 `BlockDevice.read_registered/write_registered`，稳态 `#PF = 0.00` |

---

## 2. 功能、安全与压力验证结果

| 测试项 | 平台 | 结果 |
| :--- | :--- | :--- |
| `cargo test --locked --workspace`（含 `servicekit/tests/session_region.rs`、`naos-idl`、`ramdiskd`、`pcied`、`vfsd`、`ext4d`、`exfatd`、`tmpfsd`） | Linux 宿主机 | **PASS**（全量通过） |
| `ctest`：`naos_ipc_core_*`（7 项，含 `complete_reply_adopt`、`peek_result_bytes` + `restore_result`、`init_in_place` & `budget_hooks`） | Linux 宿主机 | **7/7 PASS** |
| `phase0_abi_test`、`syscall_header_test`、`scheduler_transition_test`、`cfs_vtime_order_test` | Linux 宿主机 | **4/4 PASS** |
| `/bin/ipc-bench stress`：`fpu-stress`、`pcid-tlb-stress`、`ipc-call-stress` | NaOS Guest KVM (2 vCPU) | **PASS** |
| `/bin/ipc-bench all --iters 1000 --warmup 100` | NaOS Guest KVM (2 vCPU & 4 vCPU) | **PASS** |
| `/bin/rust-smoke-suite`（完整 Rust std / Tokio / FS / Net / Backtrace 冒烟） | NaOS Guest KVM (2 vCPU) | **PASS** |

---

## 3. Phase 4 SPSC Ring 门禁结论

在完成 Phase 1–4 全部优化项后，单进程异步控制面吞吐已突破 **218k–240k calls/s**，64 KiB `SessionRegionPool` 数据面稳态达到 **635.6 MiB/s** 且 **`#PF = 0.00`、`TLB Shootdown = 0.00`**，高频 `KernelView` 调用降至 **7 µs / 0 csw**。当前默认通用协议栈（`ProtocolEndpoint` + `ClientEnd` 完成队列 + `SessionRegionPool` + 同核 Direct Handoff）尚未触及 SPSC Ring 准入门禁；继续保留 `naos/libipc` 中已验证的 SPSC Ring 原语作为后续万兆网卡小包或 NVMe 超高 IOPS 驱动的可选数据面传输，不替换通用 `ProtocolEndpoint`。
