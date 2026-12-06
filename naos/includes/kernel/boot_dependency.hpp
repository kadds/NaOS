#pragma once

#include "freelibcxx/string.hpp"
#include "freelibcxx/vector.hpp"
#include "kernel/types.hpp"
#include <utility>

namespace boot
{
struct expected_dependency
{
    freelibcxx::string uri;
    u64 publication_id;

    expected_dependency(freelibcxx::string &&uri, u64 publication_id)
        : uri(std::move(uri))
        , publication_id(publication_id)
    {
    }
};

struct expected_dependencies
{
    freelibcxx::vector<expected_dependency> items;

    explicit expected_dependencies(freelibcxx::vector<expected_dependency> &&items)
        : items(std::move(items))
    {
    }
};
} // namespace boot
