#pragma once

#include "kernel/kobject.hpp"

namespace system_info_service
{

class object final : public kobject
{
  public:
    object()
        : kobject(type_e::system_info)
    {
    }

    static constexpr type_e type_of() { return type_e::system_info; }
};

} // namespace system_info_service
