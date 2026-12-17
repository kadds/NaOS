#include "bpf_attach.hpp"
#include <cassert>
#include <initializer_list>

int main()
{
    constexpr bpf::executable original{42, 3, 6, 11, 0x403000, 0x1000, 0x200, 0x400000, 4, {1, 2, 3, 4}};
    bpf::probe selected{original, 0x1010, 0x3010};
    uint64_t address = 0;
    assert(selected.resolve(original, address) && address == 0x403010);
    auto current = original;
    ++current.mapping_generation;
    assert(selected.resolve(current, address));
    assert(!selected.commit(current, address));
    selected.image = current;
    assert(selected.commit(current, address));
    for (auto member : {&bpf::executable::instance, &bpf::executable::exec_generation, &bpf::executable::mapping_id,
                        &bpf::executable::start, &bpf::executable::file_offset, &bpf::executable::file_bytes,
                        &bpf::executable::load_bias})
    {
        auto replaced = current;
        ++(replaced.*member);
        assert(!selected.resolve(replaced, address));
    }
    auto replaced = current;
    replaced.build_id[1] ^= 1;
    assert(!selected.resolve(replaced, address));
    selected.offset = 0x1200;
    selected.elf_address = 0x3200;
    assert(!selected.resolve(current, address));
}
