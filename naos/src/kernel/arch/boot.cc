#include "kernel/arch/arch.hpp"
#include "kernel/arch/gdt.hpp"
#include "kernel/arch/paging.hpp"

namespace arch
{
ExportC Unpaged_Text_Section void temp_init(const kernel_start_args *args)
{
    gdt::init_before_paging(args != nullptr);
    paging::temp_init(args != nullptr);
}
} // namespace arch
