#pragma once

#include "kernel/kernel.hpp"

namespace arch::multiboot
{

/// Append one Multiboot module's physical extent and optional service token.
/// `command_line_size` is the byte count available in the validated tag.
NAOS_ALWAYS_INLINE bool append_boot_module(boot_module *modules, u64 capacity, u64 &count, u64 start, u64 end,
                                           const char *command_line, u64 command_line_size,
                                           bool *duplicate_token = nullptr) noexcept
{
    if (duplicate_token != nullptr)
        *duplicate_token = false;
    if (modules == nullptr || count >= capacity || end <= start || command_line == nullptr || command_line_size == 0)
        return false;

    u64 token_length = 0;
    while (token_length < command_line_size && command_line[token_length] != '\0')
        token_length++;
    if (token_length == command_line_size || token_length >= sizeof(modules[0].name))
        return false;

    // A token identifies a one-shot boot authority. Duplicates are ambiguous
    // even when they refer to different module bytes, so fail the loader handoff
    // rather than silently selecting whichever entry happens to be first.
    for (u64 existing = 0; existing < count; existing++)
    {
        const auto &previous = modules[existing];
        if (token_length != 0)
        {
            u64 existing_length = 0;
            while (existing_length < sizeof(previous.name) && previous.name[existing_length] != '\0')
                existing_length++;
            if (existing_length == token_length)
            {
                bool same = true;
                for (u64 index = 0; index < token_length; index++)
                    same = same && previous.name[index] == command_line[index];
                if (same)
                {
                    if (duplicate_token != nullptr)
                        *duplicate_token = true;
                    return false;
                }
            }
        }
        if (start < previous.start + previous.size && previous.start < end)
            return false;
    }

    auto &module = modules[count];
    for (u64 index = 0; index < sizeof(module.name); index++)
        module.name[index] = '\0';
    for (u64 index = 0; index < token_length; index++)
        module.name[index] = command_line[index];
    module.start = start;
    module.size = end - start;
    count++;
    return true;
}

} // namespace arch::multiboot
