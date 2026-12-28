# ADR：NaOS 内核内存管理与统一分配器重构（`vmemmap`、Page 瘦身、逻辑 Zone 与统一 `kmalloc`）

- 状态：Accepted（已实施）
- 日期：2026-12-27
- 适用范围：NaOS x86-64 内核物理页管理（`memblock`、`vmemmap`、`memory::page`、`zone`、`buddy`）、统一内核堆分配器（`kmalloc`/`kfree`/`vmalloc`）、Slab 子系统、DMA32/硬件约束分配与 KASAN 集成
- 关联文档：
  - [总体架构](ARCHITECTURE.md)
  - [KASAN ADR](ADR_KASAN.md)
  - [内核内存原语 ADR](KERNEL_MEMORY_PRIMITIVES_ADR.md)
  - [内核系统指标 ADR](KERNEL_SYSTEM_METRICS_ADR.md)

---

## 1. 背景与目标

### 1.1 现状全景与结构性痛点

当前 NaOS 内核内存管理从底层页帧到上层堆分配经历了多轮局部叠加，已经形成明显的结构性割裂与隐患：

1. **物理页元数据与 Zone 强耦合、启动阶段丢弃可用内存**：
   - [zone_bootstrap.cc](../naos/src/kernel/mm/zone_bootstrap.cc) 将每个 `zone` 的 `page_array` 直接切在物理段末尾；为避开内核映像、boot data 与 boot modules，[memory_bootstrap.cc](../naos/src/kernel/mm/memory_bootstrap.cc) 不得不写 `trim_for_modules` 循环截断 `zone` 尾部，模块后的可用 RAM 被直接丢弃。
   - [zone.cc](../naos/src/kernel/mm/zone.cc) 中 `zones::get_page()` 每次都需要对 `zone_array_` 做二分查找 `which(p)`，且 `page_to_address(page *)` 强绑定 `zone` 实例。
   - `detect_zones()` 将 e820/UEFI 每个碎片段都变成独立 `zone`（硬上限 `max_memory_range_support = 32`），且不得不维护 `high_memory_index` / `high_memory_init_` 两阶段拼凑逻辑。
2. **`memory::page` 存在 25% 死字段与并发 TOCTOU 隐患**：
   - [page.hpp](../naos/includes/kernel/mm/page.hpp) 当前 32 字节，但 `void *mapping_`（8 B）全内核零读写、`page::dirty` 从未使用、`flags_` 非原子且只用 4 bit、还有 2 B 隐式 padding。
   - `remove_ref_count()` 返回 `void`，导致 [zone.cc](../naos/src/kernel/mm/zone.cc) 被迫写成“先 `remove_ref_count()` 再 `get_ref_count() == 0`”，`add_ref_count()` 写成“先 `get_ref_count() > 0` 再 `add_ref_count()`”，存在经典多核 TOCTOU 竞态。
3. **内核堆分配器入口分裂、陷阱重重**：
   - 内核同时存在 `KernelCommonAllocatorV`、`MemoryAllocatorV`、`KernelVirtualAllocatorV`、`KernelBuddyAllocatorV`、`SlabObjectAllocator`、`PhyBootAllocatorV`、`VirtBootAllocatorV` 七套入口。
   - `kmalloc`（`KernelCommonAllocatorV`）超过 8 KiB 直接 `KLOG_PANIC`、传 `align > size` 直接 `KLOG_PANIC`、**`kfree(nullptr)` 未判空直接 `KLOG_PANIC`**。
   - `MemoryAllocatorV`（[memory.cc](../naos/src/kernel/mm/memory.cc)）写死 `if (size > 4096) return vmalloc(...)`，导致 **8 KiB / 16 KiB / 64 KiB 等中等分配全部打入最重的 `vmalloc`**——每次分配释放都要抢全局关中断锁 `kernel_vmalloc_paging_lock`、修改内核页表并触发全核 TLB shootdown。
   - 调用方被迫“猜大小”选分配器：同一文件中（如 [terminal.hpp](../naos/includes/kernel/terminal.hpp)）混用 `KernelCommonAllocatorV` 与 `MemoryAllocatorV`。
4. **Slab 体系冗余且覆盖不全**：
   - 4 个全局 `slab_cache_pool` 域中，`global_kmalloc_slab_domain`、`global_dma_slab_domain`、`global_acpi_slab_domain` **全内核零使用**，`global_object_slab_domain` 仅被 `thread_t` / `process_t` / `mm_info_t` 3 个对象使用。
   - `kmalloc()` 每次分配都对 27 档 `kmalloc_fixed_slab_size[]` 做二分查找并临时在栈上构造虚基类 `SlabObjectAllocator`；per-CPU magazine 硬编码仅服务前 16 档且对专用对象缓存不可用。
   - 缺乏硬件约束（如 `DMA32 < 4 GiB`、严格物理连续）与普通内核堆的清晰语义边界。

### 1.2 核心设计原则（Clean Break）

**非兼容原则（Clean Break）**：本重构**不考虑任何内部 ABI / 二进制兼容**，不保留旧分配器别名、空壳 `slab_cache_pool` 域、`trim_for_modules` 或兼容适配层，一步到位完成整体换代。

核心目标：
1. **底座现代化**：引入 `memblock` + `SPARSEMEM_VMEMMAP`（256 MiB / 512 MiB Section，优先 2 MiB 大页映射），实现全内核 O(1) 无锁 `pfn <-> page*` 双向转换与 `pfn_valid()`。
2. **`memory::page` 瘦身与并发加固**：根除 `ref_count_` TOCTOU 竞态，清理死字段，引入显式 `page_type` 与强类型视图，将 `memory::page` 压缩至 **16 字节**（内存占用 0.78% → 0.39%，Cache Line 密度翻倍）。
3. **逻辑 Zone 与硬件约束清晰化**：以 `DMA32 (< 4 GiB)` / `Normal (>= 4 GiB)` 逻辑 Zone 取代碎片化 32-zone 模型，显式支持 `alloc_flags::dma32` 与严格物理连续页分配，满足 QEMU/真机各类硬件与 IOMMU 约束。
4. **统一内核堆 `kmalloc` / `kfree`**：合并 `KernelCommonAllocator` 与 `MemoryAllocator`，实现 **Slab → Buddy → `vmalloc` 三级自动路由**，零头部 O(1) 统一释放，支持 `try_kmalloc` 可失败分配、`kfree(nullptr)` 安全空操作与任意合理对齐。
5. **精简 Slab 子系统**：删除 4 个空壳域与 `hash_map` 注册表，统一所有固定档与专用对象缓存到同一套轻量 `slab_cache` + per-CPU magazine 机制，无缝对接 KASAN。

---

## 2. 范围、非目标与 Clean-Break 清理清单

### 2.1 本期覆盖范围（In Scope）

| 层级 | 模块与交付内容 | 优先级 |
| :--- | :--- | :--- |
| Layer 0：Bootstrap | 轻量 `memblock` 物理区间表，统一早期 RAM/保留区收集与低地址物理页分配；消除 `high_memory_init` 两阶段逻辑 | P0 |
| Layer 1：`vmemmap` & `page` | `0xFFFF'A800'0000'0000` 划定 `vmemmap` 区间；按 Section 映射（优先 2 MiB 大页，小内存 4 KiB 回退）；`memory::page` 瘦身至 16 B + 原子 `put_ref`/`try_get_ref` + `page_type` + 强类型视图 | P0 |
| Layer 2：Zone & Buddy | 逻辑 Zone（`DMA32` / `Normal` + 大空洞簇切分）；`alloc_pages` / `try_alloc_pages` / `free_pages` + `alloc_flags`（`zero`/`dma32`/`emergency`/`no_fail`） | P0 |
| Layer 3：统一 `kmalloc` | 砍掉所有多余 `Allocator` 单例，全内核仅保留唯一 `KernelAllocatorV`；实现 `Slab (≤4 KiB) → Buddy (≤128 KiB) → vmalloc (>128 KiB)` 三级路由与 O(1) `kfree`；提供 `try_kmalloc` | P0 |
| Layer 3：精简 Slab | 统一 `slab_cache` 与侵入式 `slab_registry`；O(1) size-class 查表；所有 cache 共享 per-CPU magazine；保留完整 `allocator_status_t` / `slab_cache_status_t` 观测指标 | P0 |
| 水位与缓存回收 | Per-Zone 三级水位（`HIGH`/`LOW`/`MIN` + 紧急保留池）；内核统一 `shrinker` 注册表 + `mm_reclaimd` + Direct Reclaim；用户态 `naos://kernel/memory/pressure` 压力通知联动 | P1 |
| 双层 OOM Killer | 进程 `oom_score_adj`（`-1000..+1000`）+ 内核极简兜底 OOM Killer；`initd` 基于 `services.toml` 策略层软 OOM 与核心服务豁免保护 | P1 |
| KASAN 全链路 | `vmemmap` shadow 映射；Slab / Buddy / `vmalloc` 三级路由在统一 `kmalloc`/`kfree` 下的 KASAN poison/unpoison 与 quarantine 对接 | P0 |
| 远期演进预留 | 8 B `memdesc` 稀疏外置元数据与多页 `folio` 演进契约（仅定义接口边界，本期不落地） | P2（远期） |

### 2.2 明确非目标（Non-Goals）

- **不在本期实现 `memdesc` 动态外置描述符**：在 16 B 静态 `page`（仅占 RAM 0.39%）下，4 KiB 小页为主的负载改外置描述符反而增大内存占用并引入二次访存；本设计通过 `vmemmap` + 强类型视图为其铺平道路，留待未来引入 `folio`/page cache 后按需切换。
- **不在本期实现 NUMA 节点亲和调度或 ACPI 内存热插拔**。
- **不在本期改变用户态 `MemoryObject` / `PciDmaDomain` 的 IDL 协议**（仅将内核底层物理页分配迁移至新的 `alloc_pages` + `dma32` 能力）。

### 2.3 Clean-Break 直接删除/替换清单

| 废弃对象 | 所在路径 | 处理方式 |
| :--- | :--- | :--- |
| `trim_for_modules` 截断逻辑 | `naos/src/kernel/mm/memory_bootstrap.cc` | **直接删除** |
| `zone::page_array` 尾部切片与构造 | `naos/src/kernel/mm/zone_bootstrap.cc` | **直接删除** |
| `zones::which()` / `bootstrap_get_page()` 二分查找 | `naos/src/kernel/mm/zone.cc`, `zone_bootstrap.cc` | **直接删除** |
| `high_memory_index_` / `high_memory_init_` 两阶段逻辑 | `naos/includes/kernel/mm/zone.hpp`, `memory_bootstrap.cc` | **直接删除** |
| `KernelCommonAllocatorV` / `MemoryAllocatorV` | `naos/includes/kernel/mm/new.hpp`, `memory.cc` | **直接删除**，统一替换为唯一单例 `KernelAllocatorV` |
| `KernelVirtualAllocatorV` / `KernelBuddyAllocatorV` | `naos/includes/kernel/mm/new.hpp`, `memory.hpp`, `zone.hpp` | **直接删除**（`zones` 不再继承 `freelibcxx::Allocator`；`vmalloc` 退居内部大块后端，物理页改用纯函数 `alloc_pages`/`free_pages`） |
| `malloc_page()` / `free_page()` | `naos/includes/kernel/mm/memory.hpp`, `memory.cc` | **直接删除**，统一使用 `alloc_pages(0, ...)` / `free_pages()` |
| `global_{kmalloc,dma,object,acpi}_slab_domain` & `slab_cache_pool` | `naos/includes/kernel/mm/slab.hpp`, `slab.cc` | **直接删除**，替换为轻量 `slab_registry` |
| `SlabObjectAllocator` 临时栈包装 | `naos/src/kernel/mm/memory.cc`, `slab.hpp` | **直接删除**（高频对象可选用极简 `slab_cache` 或直接走 `kmalloc`） |
| 死字段 `page::mapping_`、死 flag `page::dirty` | `naos/includes/kernel/mm/page.hpp` | **直接删除** |
| 空壳/历史残骸文件 | `list_node_cache.hpp`, `page.cc`, `new.cc` | **删除或并入新模块** |
| 6144 B / 8192 B 多页固定 slab 档 | `naos/src/kernel/mm/memory.cc` | **删除**，由 Buddy Tier 2 承接 |

---

## 3. 总体架构：四条正交分配路径

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ 调用方按“语义契约”选择唯一正确入口（零模糊边界）                                 │
│                                                                              │
│  [1] 普通内核数据结构 (95%)    [2] 硬件表/内核DMA    [3] 用户态DMA    [4] MMIO │
│  kmalloc / try_kmalloc /      alloc_pages /        MemoryObject +   io_map   │
│  kfree / KernelAllocatorV     try_alloc_pages      PciDmaDomain     (UC/WC)  │
│  (不保证物理连续)              (强制物理连续+DMA32)  (IOMMU/Pin)              │
└───────────┬──────────────────────────┬──────────────────┬───────────────┬────┘
            │                          │                  │               │
            ▼                          │                  │               ▼
┌─────────────────────────────────┐    │                  │      ┌─────────────┐
│ Layer 3: 统一堆路由 (kmalloc)    │    │                  │      │ io_map 区间 │
│  ≤ 4 KiB   ──► Slab Cache       │    │                  │      │ (独立页表)   │
│                (O(1)查表+PerCPU) │    │                  │      └─────────────┘
│  ≤ 128 KiB ──► Buddy 物理连续页  │────┤                  │
│  > 128 KiB ──► vmalloc (虚拟连续)│    │                  │
│  (Buddy失败自动fallback vmalloc) │    │                  │
└───────────┬─────────────────────┘    │                  │
            │ kfree(ptr): O(1)查区间/vmemmap              │
            ▼                          ▼                  ▼
┌──────────────────────────────────────────────────────────────────────────────┐
│ Layer 2: 逻辑 Zone (DMA32 < 4 GiB, Normal >= 4 GiB) + Buddy Allocator        │
│          • 按连续有效 Section 簇管理，屏蔽物理小空洞与保留区                     │
└───────────────────────────────────────┬──────────────────────────────────────┘
                                        ▼
┌──────────────────────────────────────────────────────────────────────────────┐
│ Layer 1: SPARSEMEM_VMEMMAP (0xFFFF'A800'0000'0000) + 16 B memory::page       │
│          • O(1) pfn <-> page* <-> pa 转换  • 512 B section_present_bitmap    │
│          • 强类型视图 (buddy / slab / pt / user)  • 原子 ref_count/flags      │
└───────────────────────────────────────┬──────────────────────────────────────┘
                                        ▼
┌──────────────────────────────────────────────────────────────────────────────┐
│ Layer 0: memblock (仅早期启动使用，memory::init2 后冻结移交 Buddy)             │
└──────────────────────────────────────────────────────────────────────────────┘
```

### 四条正交路径的硬性契约

| 路径 | 入口 | 物理连续 | 地址上限 | 缓存属性 | 典型用户 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **普通内核堆** | `kmalloc` / `try_kmalloc` / `kfree` / `KernelAllocatorV` | **不保证**（>128 KiB 或碎片时走 `vmalloc`） | 任意 RAM | WB | `vector`、`hash_map`、`string`、IPC 消息缓冲、各类控制块 |
| **硬件物理页** | `alloc_pages(order, flags)` / `try_alloc_pages` / `free_pages` | **强制物理连续**，永不回退 `vmalloc` | 支持 `alloc_flags::dma32` (`<4 GiB`) | WB | IOMMU DTE/Root/Context/Queue、页表页、内核栈、DMA 描述符环 |
| **用户态 DMA** | `MemoryObject` + `PciDmaDomain` | 按页或大块分配并 `pin_dma` | 有 IOMMU 走 IOVA；无 IOMMU 按设备 mask 传 `dma32` | WB | VirtIO 驱动、未来 NVMe / xHCI / NIC 用户态驱动 |
| **设备 MMIO** | `alloc_io_mmap_address()` + 页表映射 | 设备物理地址 | 设备 BAR / 固件地址 | UC / WC | PCI BAR、APIC、IOAPIC、IOMMU 寄存器、Framebuffer |

> **关键约束**：需要物理地址做 DMA 或写给硬件寄存器的内核代码**必须**走 `alloc_pages`（或 `MemoryObject`），严禁传给通用 `kmalloc`；通用内核容器与对象**统一**走 `KernelAllocatorV`（不再在 `KernelCommonAllocatorV` 与 `MemoryAllocatorV` 之间二选一）。

---

## 4. Layer 1：`SPARSEMEM_VMEMMAP` 与 16 字节 `memory::page`

### 4.1 内核高半区虚拟地址布局

在 [arch/mm.hpp](../naos/includes/kernel/arch/mm.hpp) 与 [kasan.hpp](../naos/includes/kernel/mm/kasan.hpp) 现有布局中，划定空闲的 `0xFFFF'A800'0000'0000 - 0xFFFF'B000'0000'0000`（8 TiB）给 `vmemmap`：

| 虚拟地址区间 | 大小 | 用途 | KASAN Shadow 落点 |
| :--- | :--- | :--- | :--- |
| `0xFFFF'8000'0000'0000 - 0xFFFF'A000'0000'0000` | 32 TiB | 物理内存直映（当前 `max_memory_support = 1 TiB`） | `0xFFFF'D000'0000'0000 - 0xFFFF'D400'0000'0000` |
| `0xFFFF'A001'0000'0000 - 0xFFFF'A002'0000'0000` | 4 GiB | IO mmap 区间 | `0xFFFF'D400'2000'0000 - ...` |
| **`0xFFFF'A800'0000'0000 - 0xFFFF'B000'0000'0000`** | **8 TiB** | **`vmemmap`（新增）** | **`0xFFFF'D500'0000'0000 - 0xFFFF'D600'0000'0000`** |
| `0xFFFF'B000'0000'0000 - 0xFFFF'D000'0000'0000` | 32 TiB | Kernel mmap（`vmalloc`）区间 | `0xFFFF'D600'0000'0000 - 0xFFFF'DA00'0000'0000` |
| `0xFFFF'D000'0000'0000 - 0xFFFF'E000'0000'0000` | 16 TiB | KASAN Shadow 区间 | — |
| `0xFFFF'F000'0000'0000 - 0xFFFF'F000'4000'0000` | 1 GiB | Kernel CPU Stack 区间 | `0xFFFF'DE00'0000'0000 - ...` |
| `0xFFFF'FFFF'8000'0000 - ...` | 2 GiB | Kernel Image 链接别名 | `0xFFFF'DFFF'F000'0000 - ...` |

核对：
- 按 `sizeof(memory::page) == 16`，支持 `max_memory_support = 1 TiB`（$2^{28}$ 页）满配 `vmemmap` 仅需 **4 GiB** 虚拟空间；即便未来扩展到 32 TiB 物理内存也仅需 128 GiB，8 TiB 区间绰绰有余。
- KASAN shadow 按 `(addr >> 3) + 0xDFFF'E000'0000'0000UL` 落在 `0xFFFF'D500'0000'0000 - 0xFFFF'D600'0000'0000`，与现有所有区域零重叠。

### 4.2 16 字节 `memory::page` 布局与并发加固

彻底删掉死字段 `mapping_`（8 B）与死 flag `dirty`，修复 `ref_count_` 并发 API，并确立明确的不变量——**DMA pin 仅允许发生在整页 / `MemoryObject` 上，严禁对 Slab 子对象所在页直接做 DMA pin**，由此将 `dma_pin_count_` 纳入 `union`，把 `memory::page` 压缩至精确 **16 字节**：

```cpp
namespace memory
{
enum class page_type : u8
{
    reserved        = 0, // 空洞、固件保留、内核映像、不可分配页（全零即 reserved）
    free_buddy      = 1, // 在 buddy 空闲链表中
    allocated_buddy = 2, // 已分配的整页 / 连续页（含 kmalloc Tier 2、内核栈、DMA buffer）
    slab            = 3, // 由 slab_cache 管理的页
    page_table      = 4, // 架构页表页
    user_page       = 5, // 用户态匿名页 / MemoryObject 共享页
};

enum class physical_page_category : u8
{
    kernel_other   = 0, // 默认 0，支持整块 memset(0) 零初始化
    kernel_heap    = 1,
    kernel_stack   = 2,
    page_tables    = 3,
    user_anonymous = 4,
    shared_memory  = 5,
    count,
};

class alignas(16) page
{
  public:
    enum flag_bit : u16
    {
        flag_buddy_unavailable = 1u << 0,
        flag_buddy_merged      = 1u << 1,
        flag_compound_tail     = 1u << 2, // 多页分配的尾页标记（可选校验）
        flag_kmalloc_buddy     = 1u << 3, // 标记来自统一 kmalloc Tier 2
    };

    // --- 原子引用计数（消除 TOCTOU）---
    u32 ref_count() const noexcept { return ref_count_.load(std::memory_order_acquire); }
    void init_ref(u32 count = 1) noexcept { ref_count_.store(count, std::memory_order_release); }

    /// 仅当 ref_count > 0 时递增；防止与释放并发时 0 -> 1 复活
    bool try_get_ref() noexcept
    {
        u32 cur = ref_count_.load(std::memory_order_relaxed);
        while (cur != 0 && cur != ~u32{0})
        {
            if (ref_count_.compare_exchange_weak(cur, cur + 1, std::memory_order_acq_rel, std::memory_order_relaxed))
                return true;
        }
        return false;
    }

    /// 递减引用计数；返回 true 表示调用方是最后一个持有者（归零，必须由调用方负责回收）
    bool put_ref() noexcept
    {
        const u32 prev = ref_count_.fetch_sub(1, std::memory_order_acq_rel);
        kassert(prev > 0, "page::put_ref underflow");
        return prev == 1;
    }

  private:
    // Offset 0x00..0x03 (4 B): 原子打包元数据
    //   bits  0..15: flags (16 bit)
    //   bits 16..19: page_type (4 bit)
    //   bits 20..23: buddy_order (4 bit, 0..15)
    //   bits 24..27: physical_page_category (4 bit)
    //   bits 28..31: reserved (4 bit)
    std::atomic<u32> meta_{0};

    // Offset 0x04..0x07 (4 B): 原子引用计数
    std::atomic<u32> ref_count_{0};

    // Offset 0x08..0x0F (8 B): 按 page_type 严格互斥的载荷
    union
    {
        slab_cache *slab_owner;               // page_type::slab
        u16 page_table_entries;               // page_type::page_table
        struct { u32 next; u32 prev; } buddy; // page_type::free_buddy
        std::atomic<u32> dma_pin_count;       // page_type::allocated_buddy / user_page
        u64 raw_payload;                      // 零初始化
    };
};

static_assert(sizeof(page) == 16);
static_assert(alignof(page) == 16);
} // namespace memory
```

收益与工程特性：
1. **开销砍半**：元数据占物理内存比例从 **0.78% → 0.39%**（1 GiB RAM 仅需 4 MiB `vmemmap`）。
2. **Cache 友好**：单个 64 B Cache Line 容纳 **4 个** `memory::page`；`pfn_to_page` 编译为单条 `shl $4` + `add`。
3. **零成本批量初始化**：全零字节即合法的 `{reserved, kernel_other, ref=0, raw_payload=0}`，启动阶段用 `memset(0)` 一次性清零后备页，彻底淘汰逐页 placement `new`。
4. **强类型视图**：为 `buddy_page_view`、`slab_page_view`、`pt_page_view`、`dma_page_view` 封装对 `union` 的访问，Debug 构建下每次访问通过 `meta_` 中的 `page_type` 断言校验，根治 `union` 误用，并为未来 `memdesc` 演进锁定唯一接口面。

> **若未来确实需要每页反向映射指针（如 page cache / rmap）**：只需将 `page` 扩回 32 B（仍为 2 的幂）或在引入 `folio` 时直接切到 8 B `memdesc` tagged pointer，上层强类型视图签名保持不变。

### 4.3 Section 粒度与 `vmemmap` 映射策略

采用 **Section 大小 = 512 MiB**（`section_shift = 29`，`131,072` 页）：
- `131,072 × 16 B = 2 MiB` —— **每个 Section 的 `vmemmap` 恰好 1:1 对齐单个 x86-64 2 MiB 大页**！
- 支持 1 TiB 物理地址空间仅需 `1 TiB / 512 MiB = 2,048` 个 Section，`section_present_bitmap` 仅 **256 字节**（`u64[32]`），常驻 L1d。
- **小内存优化（4 KiB 回退）**：若某个 Section 中实际有效 RAM 跨度较小（例如 QEMU `-m 128M` / `-m 256M` 测试环境，有效 RAM `< 256 MiB`），按 4 KiB 粒度只为覆盖 `[sec_min_pfn, sec_max_pfn)` 的 `vmemmap` 页分配并映射后备物理页（128 MiB RAM 仅消耗 512 KiB `vmemmap` 而非 2 MiB），同时记录精确的 `sub_section_bitmap`（每 16 MiB = 4,096 页 = 1 个 64 KiB `vmemmap` 子块，或直接 4 KiB 粒度按 `max_mapped_pfn` 校验），确保 `pfn_valid()` 100% 精确不缺页。

### 4.4 O(1) 全局页帧原语

```cpp
bool pfn_valid(pfn_t pfn) noexcept;                                    // O(1) 位图查询
NAOS_ALWAYS_INLINE page *pfn_to_page(pfn_t pfn) noexcept;              // vmemmap_base() + pfn
NAOS_ALWAYS_INLINE pfn_t page_to_pfn(const page *p) noexcept;          // p - vmemmap_base()
NAOS_ALWAYS_INLINE phy_addr_t page_to_pa(const page *p) noexcept;      // page_to_pfn(p) << 12
NAOS_ALWAYS_INLINE page *pa_to_page(phy_addr_t pa) noexcept;           // pfn_valid 保护，非法返回 nullptr
NAOS_ALWAYS_INLINE page *va_to_page(const void *va) noexcept;          // pa_to_page(va2pa(va))
```

---

## 5. Layer 2：`memblock` 启动时序、逻辑 Zone 与 DMA32

### 5.1 轻量 `memblock` 物理区间表

取代当前的 `PhyBootAllocator`、`VirtBootAllocator` 与 `detect_zones` + `trim_for_modules`：

- 静态固定容量（无需动态分配）：`memory_regions[128]`（所有 `available` RAM，自动排序合并、过滤 `< 1 MiB`）与 `reserved_regions[128]`（低 1 MiB、内核映像、boot data、cmdline/bootloader 副本、所有 boot modules、早期页表页、`vmemmap` 后备页）。
- 提供 `memblock_alloc_phys(size, align, max_phys_addr)`：从 `memory - reserved` 差集中高地址优先或低地址优先切分，自动登记入 `reserved_regions[]`。
- **优势**：boot module 放在物理内存任何位置都不会导致后续 RAM 被截断；`memory::init()` 不再需要估算 `end_used_memory_address`。

### 5.2 统一单阶段启动流（彻底消除 `high_memory_init`）

```text
[Stage 1] arch::early_init() -> memory::init(args)
  ├── 解析 e820/UEFI mmap -> memblock.add_memory(...)
  ├── 登记保留区 -> memblock.add_reserved(0..1MiB, kernel, data, modules)
  ├── 拷贝 cmdline / bootloader 字符串（memblock_alloc_phys, max=4GiB）
  └── 构造 bootstrap 形态的 kernel_vm_info

[Stage 2] arch::init() -> paging::init()
  ├── 建立完整物理直映（覆盖 <4GiB 与 >=4GiB 全部 RAM）、kernel image、IO、BSP stack
  ├── vmemmap::init_bootstrap(paging)
  │     ├── 扫描 memblock.memory_regions 确定有效 Section/Sub-Section
  │     ├── 通过 memblock_alloc_phys(max=4GiB) 分配 vmemmap 后备页并 memset(0)
  │     └── 映射到 [vmemmap_bottom, ...)，置位 present bitmap
  ├── （KASAN）映射早期 stack shadow
  └── load_bootstrap()  ==> 新页表生效，完整直映与 vmemmap 全部可读写！

[Stage 3] arch::init() -> memory::init2()
  ├── 按 memblock 标记所有可用页为 free_buddy、保留页为 reserved (ref=1)
  ├── 一次性构建逻辑 zones（DMA32 + Normal，不再分 low/high 两阶段！）
  ├── （KASAN）kasan::initialize_shadow()：同步映射所有有效 vmemmap 区间 shadow
  ├── 初始化所有 zone 的 runtime buddy allocator（跳过空洞与保留页）
  ├── 初始化 slab_registry、固定 kmalloc slab_cache 与专用对象 cache
  ├── 初始化 kernel_vm_info runtime VMA，冻结 memblock
  └── activate_kasan()
```

### 5.3 逻辑 Zone 划分与物理页分配 API

不再按 e820 碎片段建立 32 个 zone，而是按**硬件寻址能力**划分逻辑 Zone 类型，并在存在超大空洞（跨越未映射 Section）时按连续有效 Section 簇自动切分内部 Buddy 实例：

- **`zone_type::dma32`**：覆盖 `[1 MiB, 4 GiB)` 内所有可用 RAM，服务显式要求 32-bit DMA 的硬件与设备。
- **`zone_type::normal`**：覆盖 `[4 GiB, max_phys)` 内所有可用 RAM；普通分配优先从 `normal` 分配，不足时自动回退 `dma32`（保护低 4 GiB 物理内存不被普通分配过早耗尽）。

统一底层物理页分配 API（取代零散的 `malloc_page`、`KernelBuddyAllocatorV->allocate_category`）：

```cpp
enum class alloc_flags : u32
{
    none      = 0,
    zero      = 1u << 0, // 返回前清零
    dma32     = 1u << 1, // 强制 < 4 GiB 物理内存
    emergency = 1u << 2, // 允许动用 WMARK_MIN 以下紧急保留页（仅限回收/关键路径）
    no_fail   = 1u << 3, // 不可恢复路径：回收后仍 OOM 时 panic
};

/// 分配 2^order 个严格物理连续的 4 KiB 页（order: 0..11，即 4 KiB..8 MiB）
void *try_alloc_pages(u32 order, alloc_flags flags = alloc_flags::none,
                      physical_page_category category = physical_page_category::kernel_other) noexcept;
void *alloc_pages(u32 order, alloc_flags flags = alloc_flags::no_fail,
                  physical_page_category category = physical_page_category::kernel_other) noexcept;
void free_pages(void *va) noexcept;
```

---

## 6. Layer 3：统一内核堆（`kmalloc`/`kfree`）与精简 Slab

### 6.1 统一 `kmalloc` / `try_kmalloc` / `kfree` 三级路由

合并 `KernelCommonAllocator` 与 `MemoryAllocator`，所有普通内核堆分配统一走三级自动路由：

1. **前置规范化**：
   - `size == 0`：返回 `nullptr`（或统一零尺寸哨兵，按 NaOS `freelibcxx` 约定返回 `nullptr`）。
   - `align` 规范化：必须为 0 或 2 的幂；默认最小对齐 8 B；计算 `effective_size = max(size, align)`（**彻底消灭 `align > size` panic！**）。
2. **Tier 1：Slab 快路径（`effective_size <= 4096 B`）**
   - 保留紧凑的 25 档（8 B – 4096 B，删除 6144 B / 8192 B 多页 slab）。
   - **O(1) 查表定位 size class**（替代二分查找）：
     - `effective_size <= 256`：直接查 32 字节静态表 `small_class_lut[(effective_size + 7) >> 3]`；
     - `256 < effective_size <= 4096`：用 `__builtin_clzll` 计算大档索引，全程 2–3 条指令无循环。
   - 直接调用 `kmalloc_caches[cls]->alloc()`，**移除临时栈对象 `SlabObjectAllocator`**。
3. **Tier 2：Buddy 物理连续页快路径（`4096 B < effective_size <= 128 KiB`，且 `align <= page_size << order`）**
   - 计算 `order = pages_to_order(align_up(effective_size, page_size) / page_size)`（order 1..5，即 8 KiB – 128 KiB）。
   - 调用 `try_alloc_pages(order, alloc_flags::none, physical_page_category::kernel_heap)`，在首页 `page` 打标 `page_type::allocated_buddy | flag_kmalloc_buddy`。
   - **核心收益**：8 KiB – 128 KiB 的动态容器（`vector`、`hash_map`、IPC wire buffer、ELF 解析缓冲）完全免除页表修改与全核 TLB shootdown！
   - 若因物理内存碎片导致高阶 Buddy 分配失败，**自动平滑降级至 Tier 3 (`vmalloc`)**，避免假性 OOM。
4. **Tier 3：`vmalloc` 虚拟连续路径（`effective_size > 128 KiB` 或 Tier 2 降级）**
   - 走 `try_vmalloc(size, align)`（映射虚拟连续的离散物理页）。
   - `try_kmalloc` 在全部分级失败时返回 `nullptr`；`kmalloc` 在失败时 `KLOG_PANIC`。

### 6.2 `kfree(void *ptr)` 零头部 O(1) 统一释放

```cpp
void kfree(void *ptr) noexcept
{
    if (unlikely(ptr == nullptr))
        return; // 标准语义：kfree(nullptr) 安全空操作

    const u64 addr = reinterpret_cast<u64>(ptr);
    if (unlikely(addr >= kernel_mmap_bottom_address && addr < kernel_mmap_top_address))
    {
        vfree(ptr);
        return;
    }

    page *const p = va_to_page(ptr);
    if (unlikely(p == nullptr))
        KLOG_PANIC("kfree: invalid kernel pointer {}", log::hex(ptr));

    switch (p->type())
    {
        case page_type::slab:
            slab_page_view(p).owner()->free(ptr, p);
            return;
        case page_type::allocated_buddy:
            kassert(p->has_flag(page::flag_kmalloc_buddy), "kfree on non-kmalloc buddy page");
            free_pages(ptr);
            return;
        default:
            KLOG_PANIC("kfree: unexpected page_type={} ptr={}", static_cast<u32>(p->type()), log::hex(ptr));
    }
}
```

- **零额外对象头开销**（无需在分配块前面多藏 8–16 字节 header）。
- **无二分查找、无锁查表**：一次 `vmemmap` 算术偏移即可精准分发 Slab / Buddy / `vmalloc`。

### 6.3 极简收敛：唯一 `Allocator` 单例 + 2 组核心分配原语

彻底砍掉 `KernelCommonAllocatorV`、`MemoryAllocatorV`、`KernelVirtualAllocatorV`、`KernelBuddyAllocatorV`、`SlabObjectAllocator` 与 `malloc_page`/`free_page`。全内核只保留 **2 组正交核心原语** 与 **唯一一个 `freelibcxx::Allocator` 单例**：

| 入口 | 形态 | 语义契约与适用场景 |
| :--- | :--- | :--- |
| **`kmalloc` / `try_kmalloc` / `kfree`** + **`KernelAllocatorV`** | 唯一默认堆接口 + 唯一 `freelibcxx::Allocator` 单例 | 95% 内核数据结构与容器；字节粒度、任意大小、自动 `Slab → Buddy → vmalloc`，**不承诺物理连续** |
| **`alloc_pages` / `try_alloc_pages` / `free_pages`** | 纯函数原语（不再伪装为 `Allocator`） | VM、页表、内核栈、IOMMU/DMA 硬件表；页粒度、**强制物理连续**、支持 `dma32`/`zero`/`emergency` 与页级生命周期（`try_get_ref`/`put_ref`/`pin_dma`） |

> `vmalloc` / `vfree` 退居 `kmalloc` Tier 3 的内部大块后端，仅在极少数需要显式 Guard Page 的场景直接调用底层函数，不再提供全局 `Allocator` 包装；`io_map` 属于设备物理地址映射而非内存分配。

### 6.4 精简 Slab 子系统

1. **删除 4 个空壳 `slab_cache_pool` 域与 `hash_map<string, slab_group*>`**：
   - 改为全局侵入式双向链表 `slab_registry`（由一把极低频自旋锁保护，仅在创建/销毁 cache 与采集 `slab_cache_status_t` 时加锁）。
   - `slab_cache` 直接存 `const char *name`（静态字面量），去掉 `freelibcxx::string` 动态分配依赖，彻底消除“建 slab cache 需要先调 kmalloc”的鸡生蛋耦合。
2. **统一 Per-CPU Magazine**：
   - 将 per-CPU magazine 指针直接挂在 `slab_cache` 实例上（按 `cpu::count()` 分配或固定上限数组），使 `thread_t`、`process_t`、`mm_info_t` 等高频专用对象缓存与 kmalloc 固定档共享同一套无锁快路径。
   - KASAN 模式下继续通过 `per_cpu_quarantine` 延迟回收，与常规 magazine 清晰隔离在同一个 `slab_cache` 内部策略接口后，减少散落的 `#if defined(NAOS_KASAN_SHADOW)` 宏分支。
3. **保留并增强观测能力**：
   - `allocator_status()` 与 `visit_slab_cache_status()` 遍历 `slab_registry` 输出所有固定档与专用对象缓存统计，新增 `vmemmap` 占用页数、DMA32/Normal zone 空闲统计与 kmalloc 三级路由命中计数。

---

## 7. 内存水位、Shrinker 与缓存回收

NaOS 采用微内核架构（文件系统、块缓存、网络缓冲等大头缓存在用户态服务中），因此回收体系采用**“内核三级水位 + 统一 Shrinker + 用户态压力通知”**双层联动设计。

### 7.1 Per-Zone 三级水位线与紧急保留池

每个逻辑 Zone（`DMA32` / `Normal`）维护三条水位线（启动时按 Zone 总页数自动计算，带上下限与回滞防抖）：

| 水位线 | 默认计算规则 | 行为与压力等级 |
| :--- | :--- | :--- |
| **`WMARK_HIGH`** | `min(total_pages / 10, 16 MiB)` | 后台回收停止线；回升至此线以上时 `mm_reclaimd` 休眠，压力恢复 `NORMAL` |
| **`WMARK_LOW`** | `min(total_pages / 20, 8 MiB)` | 分配路径**不阻塞**，仅置位并唤醒 `mm_reclaimd` 执行异步回收，广播 `PRESSURE_LOW` |
| **`WMARK_MIN`** | `min(total_pages / 50, 2 MiB)` | 拒绝普通分配直接跌破；可睡眠路径触发**同步 Direct Reclaim** 后重试，广播 `PRESSURE_CRITICAL` |

- **零热路径开销**：Buddy 分配路径仅增加一条 `if (unlikely(free_pages < wmark_low))` 预测分支。
- **紧急保留池**：`WMARK_MIN` 以下的最后保留页仅允许带 `alloc_flags::emergency` 的关键路径（回收线程自身、页表回收、中断/故障恢复）动用，防止回收路径自身死锁。

### 7.2 内核统一 `Shrinker` 回调框架

以极简侵入式链表统一注册所有内核可回收缓存，避免在 Buddy 中硬编码特定子系统：

```cpp
struct shrinker
{
    const char *name;
    u32 priority; // 数字越小越先回收
    u64 (*count_reclaimable)(void *ctx) noexcept;
    u64 (*reclaim)(void *ctx, u64 target_pages) noexcept; // 返回实际归还 Buddy 的页数
    void *ctx;
    shrinker *next;
};
```

内核内置 3 个标准 Shrinker（按优先级递进）：
1. **Priority 0 — `slab_empty_shrinker`**：归还所有 `slab_cache` 中已全空的 slab 页（零代价，不伤热对象）。
2. **Priority 1 — `slab_magazine_shrinker`**：水位跌破 `LOW`/`MIN` 时排空各 CPU magazine（本地直接排空，远端通过原子 `drain_requested` 标志或轻量 IPI 触发），随后再跑一轮空 slab 归还。
3. **Priority 2 — `kasan_quarantine_shrinker`**（仅 KASAN 构建）：压力下提前 drain quarantine 队列释放被隔离页。

**防重入与防死锁契约**：
- 异步回收在独立内核线程 `mm_reclaimd` 中执行；
- 同步 Direct Reclaim 仅在非中断、可睡眠上下文且当前线程未置位 `reclaiming` 重入标志时执行；
- 回收后仍不足：`try_*` 返回 `nullptr`，`no_fail` 路径进入 OOM 兜底。

### 7.3 用户态缓存回收联动（微内核特色）

内核暴露一个基于现有 `kobject` / `epoll` readiness 的只读压力通知对象 `naos://kernel/memory/pressure`，向订阅的用户态服务（如 `exfatd`、`vfsd`、未来合成器）推送三级水位边沿事件：

- **`PRESSURE_LOW`**：服务主动淘汰 25%–50% 冷缓存，通过释放 `MemoryObject` 或 `madvise(MADV_DONTNEED)` 归还物理页；
- **`PRESSURE_CRITICAL`**：服务清空所有非脏、可重建缓存；
- **`PRESSURE_NORMAL`**：解除缓存限流。

### 7.4 双层 OOM Killer（策略在用户态，兜底在内核态）

现状中内存耗尽会直接触发 [zone.cc](../naos/src/kernel/mm/zone.cc) 的 `KLOG_PANIC`。在微内核架构下，纯内核 OOM 不懂用户态系统服务的业务重要性（容易误杀缓存较大的 `vfsd`/`exfatd`），纯用户态 OOM 又可能在瞬间内存雪崩（如 fork bomb / 失控 `malloc+touch`）时来不及调度而被饿死。因此采用**双层协同机制**：

1. **第一道防线（策略层 — 用户态 `initd`）**：
   - 复用 `initd` 与 [services.toml](../naos/src/usr/rust/initd-config/services.toml) 中已有的服务拓扑，无需新增独立守护进程。
   - `services.toml` 增加 `oom_protect = true`（核心服务如 `vfsd`、`exfatd`、`authd`、`pcied`、`ttyd`、`inputd`、`netd` 默认开启），`initd` 启动对应服务时通过受权系统调用/能力接口向内核下发 `oom_score_adj = -1000`（豁免不可杀）；`initd` 自身亦标记 `-1000` 并预留常驻内存。
   - `initd` 订阅 `naos://kernel/memory/pressure`：当 `PRESSURE_CRITICAL` 持续超过短宽限窗口（如 500 ms）且水位未回升时，按策略优先终止 RSS 最大、优先级最低的非关键用户进程。
2. **第二道防线（极简兜底 — 内核态，约 100 行代码）**：
   - 每个 `process_t` 增加一个极简属性 `i16 oom_score_adj`（范围 `-1000..+1000`，默认 `0`；仅特权服务可调低至负值）。
   - 仅当内存跌破 `WMARK_MIN`、内核所有 `shrinker` 执行完毕、用户态来不及响应且分配即将彻底失败时触发：
     - 扫描所有 `oom_score_adj > -1000` 的用户进程，按 `score = resident_pages + (total_usable_pages * oom_score_adj) / 1000` 选出得分最高者；
     - 直接发送不可拦截的致命信号强制终止该进程，并立即加速回收其用户态页表与匿名页；
     - 仅当不存在任何可终止的用户进程、且内核自身仍无法满足 `no_fail` 分配时，才走到最后的 `KLOG_PANIC`。

---

## 8. KASAN 与并发安全集成

| 路径 | KASAN 集成策略 |
| :--- | :--- |
| **`vmemmap` 区间** | `vmemmap::init_bootstrap()` 与 `memory::init2()` 早期写页标注 `NAOS_KASAN_NOSAN`；`kasan::initialize_shadow()` 遍历有效 Section，在 `[0xFFFF'D500'0000'0000, 0xFFFF'D600'0000'0000)` 映射并 unpoison 对应 shadow 页。 |
| **kmalloc Tier 1 (Slab)** | 沿用现有 redzone + `payload_offset` + `per_cpu_quarantine`；`kfree` 通过 `va_to_page(ptr)` O(1) 拿到 `owner_page` 直接传给 `slab_cache::free(ptr, p)`，省去重复查找。 |
| **kmalloc Tier 2 (Buddy)** | 分配 `order` 页后，unpoison `[ptr, ptr + requested_size)`，并对尾部剩余 `[ptr + align_up(requested_size, 8), ptr + (page_size << order))` 投毒（redzone），释放时整块投毒为 `freed`，精准捕获 Buddy 级别越界与 UAF。 |
| **kmalloc Tier 3 (`vmalloc`)** | 沿用现有 `prepare_vmalloc_shadow` / `release_vmalloc_shadow` 逻辑。 |
| **NMI / IRQ 上下文** | 保持 `kasan::reject_nmi_allocator_use` 检查；所有 `zone` 锁、slab 锁维持关中断自旋锁语义，避免中断重入死锁。 |

---

## 9. 分阶段实施里程碑与验收标准

### 9.1 实施里程碑（每阶段可独立编译、启动并闭环验收）

| 里程碑 | 核心交付 | 独立退出门禁 |
| :--- | :--- | :--- |
| **M1：`memblock` 与 `vmemmap` 地基** | 新增 `memblock` 物理区间收集器；在 `arch/mm.hpp` 划定 `vmemmap`；在 `paging::init()` 映射 `vmemmap`（2 MiB 大页 + 小内存 4 KiB 回退）并实现 `pfn_valid()`/`pfn_to_page()`/`page_to_pa()`；KASAN 同步映射 `vmemmap` shadow | BIOS/UEFI、Debug/Release、KASAN 开/关全部正常启动至 shell；`-m 128M` 与 `-m 6G` 下 `vmemmap` 边界与 `pfn_valid()` 校验通过 |
| **M2：16 B `memory::page` 与逻辑 Zone（`DMA32`/`Normal`）** | 重构 `memory::page` 至 16 B（删 `mapping_`/`dirty`，修 `put_ref`/`try_get_ref`，加 `page_type` 与强类型视图）；删除 `zone::page_array`、`trim_for_modules`、`zones::which()` 与 `high_memory_init`；上线 `alloc_pages`/`try_alloc_pages`/`free_pages`（含 `zero`/`dma32`/`emergency`/`no_fail`）及 Zone 三级水位字段 | `-m 128M` 与 `-m 6G`（跨 4 GiB）QEMU 启动正常；boot module 后可用 RAM 无截断；`alloc_flags::dma32` 恒返回 `< 4 GiB`；CoW/DMA/slab 回归无报错 |
| **M3：统一 `kmalloc` 三级路由、极简接口与精简 Slab** | 砍掉 `KernelCommonAllocatorV`、`MemoryAllocatorV`、`KernelVirtualAllocatorV`、`KernelBuddyAllocatorV`、`malloc_page`、`SlabObjectAllocator` 与 4 个空壳 `slab_domain`，全内核收敛至唯一 `KernelAllocatorV` + `alloc_pages`；上线 `Slab (≤4 KiB) → Buddy (≤128 KiB) → vmalloc (>128 KiB)` 三级路由、O(1) `kfree`、`slab_registry`、O(1) size-class LUT 及全 cache 统一 per-CPU magazine | 全量内核与用户态编译通过；`kfree(nullptr)`、`align > size`、Tier 1/2/3 边界与碎片降级 C++ 测试通过；KASAN Tier 1/2/3 越界/UAF 生效；`rust-smoke-suite` 与核心服务绿灯 |
| **M4：内核水位、Shrinker 与兜底 OOM Killer** | 上线 Per-Zone 三级水位检查与 `emergency` 保留池；上线 `shrinker` 注册表（empty slab / magazine / KASAN quarantine）、`mm_reclaimd` 与可睡眠 Direct Reclaim；实现进程 `oom_score_adj` 与内核极简兜底 OOM Killer；补全 `allocator_status`/`slab_cache_status` 新指标 | `-m 128M` 压测触发 `WMARK_LOW`/`WMARK_MIN`，Shrinker 实际回收页数 > 0 且无递归死锁；失控吃内存测试进程被内核兜底 OOM 精准终止，受保护进程存活，整机不再 `KLOG_PANIC` |
| **M5：用户态压力通知与 `initd` 策略 OOM 联动** | 内核暴露 `naos://kernel/memory/pressure`（`kobject`/`epoll` readiness）；`services.toml` 增加 `oom_protect` 并由 `initd` 下发 `oom_score_adj = -1000`；`initd` 订阅压力事件执行策略层软 OOM；`exfatd`/`vfsd` 订阅压力事件主动裁剪冷缓存 | 渐进低内存压测下，`exfatd`/`vfsd` 在 `PRESSURE_LOW` 主动归还缓存；持续 `PRESSURE_CRITICAL` 时 `initd` 先于内核兜底精准终止低优先级用户进程，核心系统服务零误杀 |
| **M6（远期，按需触发）** | 引入多页 `folio` / page cache 后评估切换 8 B `memdesc` 稀疏外置元数据 | 独立 ADR 评审 |

### 9.2 验收与测试矩阵

1. **多内存拓扑 QEMU 矩阵（M1–M2 必测，覆盖 BIOS + UEFI）**：
   - `-m 128M` / `-m 256M`：验证 `vmemmap` 4 KiB 回退路径与低内存开销（无 2 MiB 整页浪费）。
   - `-m 6G`：验证 `< 4 GiB` (`DMA32`) 与 `>= 4 GiB` (`Normal`) 双逻辑 Zone 同时工作；验证 `alloc_flags::dma32` 恒返回 `< 4 GiB` 物理地址；验证普通分配优先使用 `Normal`。
   - 带 initramfs / 多 boot module 启动：验证模块之后的可用 RAM 完整保留，无截断损失。
2. **统一 `kmalloc` / `kfree` 与接口收敛测试（M3 必测）**：
   - `kfree(nullptr)` 安全返回；`kmalloc(size, align)` 在 `align > size`（如 `size=24, align=64`、`size=100, align=4096`）时正确返回对齐地址。
   - 覆盖 8 B、4096 B（Tier 1 边界）、4097 B / 64 KiB / 128 KiB（Tier 2 Buddy，验证零 TLB shootdown）、129 KiB / 2 MiB（Tier 3 `vmalloc`）全区间分配与 `kfree` 正确回收。
   - 模拟 Buddy 高阶碎片化场景，验证 Tier 2 失败时平滑降级至 Tier 3 而不 panic。
3. **KASAN、并发与稳定性回归（M1–M4 持续门禁）**：
   - Debug + `NAOS_KASAN_SHADOW` 下运行完整 `vcon` 回归、`rust-smoke-suite`、多核并发 fork/CoW、VirtIO 块/网/输入 DMA 压力，确认无 KASAN 报错、无 `ref_count` 泄漏、无 `dma_pin` 异常。
4. **水位回收与双层 OOM 专项验收（M4–M5 必测）**：
   - **内核水位与 Shrinker（M4）**：在 `-m 128M` 下制造内存压力触发 `WMARK_LOW`/`WMARK_MIN`，确认 `mm_reclaimd`、Direct Reclaim 与 3 个内置 shrinker 实际归还页数 > 0，无重入死锁。
   - **雪崩硬 OOM（M4）**：启动无保护的用户态吃内存程序（`malloc + touch` 循环），确认内核兜底 OOM 精准终止该进程、回收全部页、系统保持可用且不 `KLOG_PANIC`。
   - **渐进软 OOM 与缓存回收（M5）**：在 `exfatd`/`vfsd` 持有可观缓存且受 `oom_protect = true` 保护时逐步施压，验证 `PRESSURE_LOW` 下服务主动释放缓存、`PRESSURE_CRITICAL` 持续超窗后 `initd` 优先终止非关键用户进程，所有核心服务零误杀。

---

## 10. 风险与开放决策点

| 风险 / 决策点 | 说明 | 建议方案 |
| :--- | :--- | :--- |
| **是否绝对禁止对 Slab 页做 DMA pin** | 16 B `page` 将 `dma_pin_count` 与 `slab_owner` 放在同一 `union` 中，要求所有 DMA 必须走 `alloc_pages` 或 `MemoryObject` | **强制执行并在 `pin_dma()` 中 `kassert(p->type() != page_type::slab)`**；目前 NaOS 全部 DMA 均基于 `MemoryObject` / 整页，完全满足该不变量 |
| **Tier 2 (Buddy) 阈值选 64 KiB 还是 128 KiB** | 阈值越高，越少触发 `vmalloc` TLB shootdown，但大块连续物理页的内部碎片（按 2 的幂向上取整）越大 | 默认 **64 KiB（order 4）或 128 KiB（order 5）**，并在 KASAN 与观测指标中统计 Tier 2 浪费率后微调 |
| **全仓库 `KernelCommonAllocatorV` / `MemoryAllocatorV` 符号替换面** | 全内核有上百处引用 `KernelCommonAllocatorV` 与几十处 `MemoryAllocatorV` | M3 一次性机械替换为 `KernelAllocatorV`（零兼容别名，彻底干净） |
| **早期 `paging::init()` 前的分配调用盘点** | 切页表前 `vmemmap` 尚未映射，不能调用 `va_to_page()` 或 `kmalloc()` | M1 前逐一盘点 `memory::init()` 到 `load_bootstrap()` 之间的调用链，统一收口到 `memblock_alloc_phys()` |
