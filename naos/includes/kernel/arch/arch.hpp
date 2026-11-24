#pragma once
#include "../kernel.hpp"
#include "kernel/common.hpp"

/// \brief Architecture specific space.
///
/// The initialization function of the architecture is here.
/// Called by kmain
namespace arch
{
ExportC Unpaged_Text_Section void temp_init(const kernel_start_args *args);

void early_init(kernel_start_args *args);

void init(const kernel_start_args *args);

/// Continue architecture initialization after the KASAN shadow is active.
void runtime_init(const kernel_start_args *args);

void init2();
/// init before task created
void post_init();

void init_drivers();
} // namespace arch
