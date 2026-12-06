#pragma once

#include "kernel/capability.hpp"
#include "kernel/types.hpp"

namespace boot
{
/// Validate a sealed, complete ELF image without mapping it into an address
/// space. Returns whether ET_DYN requires the kernel loader-first handoff.
na_status_t validate_sealed_elf(const capability::transferred_resource &image, bool &loader_first);
} // namespace boot
