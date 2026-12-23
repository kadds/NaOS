#pragma once
#include "kernel/common.hpp"
#include "mm.hpp"
#include "regs.hpp"

extern volatile char base_ap_phy_addr[];
extern volatile char base_tmp_page_entries[];

extern volatile char direct_map_base[];
extern volatile char kernel_image_base[];
extern volatile char base_phy_addr[];
extern volatile char __kernel_image_start[];
extern volatile char __kernel_image_end[];
extern volatile char __kernel_image_lma_start[];
extern volatile char __kernel_image_lma_end[];

extern volatile char _start_of_kernel_data[];
extern volatile char _end_kernel_data[];

extern volatile char _bss_start[];
extern volatile char _bss_end[];
extern volatile char __kernel_bss_vma_start[];
extern volatile char __kernel_bss_vma_end[];

extern volatile char _bss_unpaged_start[];
extern volatile char _bss_unpaged_end[];

extern volatile char _ap_code_start[];
extern volatile char _ap_code_end[];

extern volatile char _ap_count[];
extern volatile char _ap_startup_spin_flag[];
extern volatile char _ap_stack[];

ExportC void _reload_segment(u64 cs, u64 ss);

ExportC void _cpu_id(u32 *out_eax, u32 *out_ebx, u32 *out_ecx, u32 *out_edx);

ExportC NoReturn void _kernel_thread(regs_t *regs);
ExportC void _switch_task(void *prev, void *next);
ExportC void _from_rip();

ExportC void _unpaged_reload_segment(u64 cs, u64 ss);

inline void _mfence() { __asm__ __volatile__("mfence\n\t" : : : "memory"); }

inline void _wrmsr(u64 address, u64 value)
{
    __asm__ __volatile__("wrmsr  \n\t"
                         :
                         : "d"((u32)(value >> 32)), "a"((u32)(value & 0xFFFFFFFF)), "c"(address)
                         : "memory");
    _mfence();
}
inline u64 _rdmsr(u64 address)
{
    u32 v0 = 0;
    u32 v1 = 0;
    __asm__ __volatile__("rdmsr	\n\t" : "=d"(v0), "=a"(v1) : "c"(address) : "memory");
    return ((u64)v0) << 32 | v1;
}

inline u64 _rdtsc()
{
    u32 v0, v1;
    __asm__ __volatile__("mfence \n\t rdtsc	\n\t" : "=d"(v0), "=a"(v1) : : "memory");
    return ((u64)v0) << 32 | v1;
}

/// Raw, unserialized TSC sample for full-nohz accounting boundaries.  Hot
/// paths must not pay a fence here; ordering against unrelated memory is
/// irrelevant for CPU-time accounting.
inline u64 read_tsc_raw()
{
    u32 low = 0;
    u32 high = 0;
    __asm__ __volatile__("rdtsc\n\t" : "=a"(low), "=d"(high));
    return (static_cast<u64>(high) << 32) | low;
}

/// Read the TSC with an explicit ordering contract.  The leading LFENCE
/// keeps older memory operations before the sample and the trailing LFENCE
/// keeps later operations after it; callers must not substitute _rdtsc() in
/// seqlock-based time conversion paths.
inline u64 read_tsc_ordered()
{
    u32 low = 0;
    u32 high = 0;
    __asm__ __volatile__("lfence\n\t rdtsc\n\t lfence\n\t" : "=a"(low), "=d"(high) : : "memory");
    return (static_cast<u64>(high) << 32) | low;
}

ExportC volatile char _sys_call;
ExportC volatile char _sys_ret;

ExportC NoReturn void _call_sys_ret(regs_t *regs);
ExportC void _switch_stack(u64 param1, u64 param2, u64 param3, u64 param4, void *func, void *rsp);
ExportC void _enable_sse();
ExportC void _check_sse();

class stack_frame_t
{
  public:
    void *rip = nullptr;
    void *rsp = nullptr;
    void *rbp = nullptr;

  public:
};

int get_stackframes(int skip, stack_frame_t *frames, int count);

void get_task_id(u64 &pid, u64 &tid);

inline static u64 get_stack()
{
    u64 v0;
    __asm__ __volatile__("movq %%rsp, %0 \n\t" : "=r"(v0) : :);
    return v0;
}

inline static void cpu_pause()
{
    __asm__ __volatile__("pause \n\t" : : :);
    return;
}

inline static void cpu_halt() { __asm__ __volatile__("hlt \n\t" : : : "memory"); }

/// print kernel stack (when panic)
void *print_stack(const regs_t *regs, int max_depth);

template <typename T> static inline bool is_user_space_pointer(T ptr)
{
    auto address = (u64)ptr;
    return address != 0 && address >= memory::minimum_user_addr && address <= memory::maximum_user_addr;
}

template <typename T> static inline bool is_user_space_pointer_or_null(T ptr)
{
    return (u64)ptr == 0 || ((u64)ptr >= memory::minimum_user_addr && (u64)ptr <= memory::maximum_user_addr);
}

template <typename T> static inline bool is_user_space_range(T ptr, u64 size)
{
    if (size == 0)
        return (u64)ptr == 0 || is_user_space_pointer(ptr);

    auto address = (u64)ptr;
    return is_user_space_pointer(ptr) && size - 1 <= memory::maximum_user_addr - address;
}

template <typename T> static inline bool is_kernel_space_pointer(T ptr)
{
    return (u64)ptr >= memory::minimum_kernel_addr && (u64)ptr <= memory::maximum_kernel_addr;
}

ExportC void save_sse_context();
ExportC void load_sse_context();
