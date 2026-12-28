#include "kernel/dev/device.hpp"
#include "kernel/dev/driver.hpp"
#include "kernel/mm/new.hpp"
KLOG_MODULE(dev);
namespace dev
{
device_id_gen_t *id_gen;
device_map_t *device_map;
device_map_t *unbinding_device_map;

void init()
{
    id_gen = memory::New<device_id_gen_t>(memory::KernelAllocatorV, 1, 1);
    device_map = memory::New<device_map_t>(memory::KernelAllocatorV, memory::KernelAllocatorV);
    unbinding_device_map = memory::New<device_map_t>(memory::KernelAllocatorV, memory::KernelAllocatorV);
    init_driver();
}

int enum_device(device_class *clazz)
{
    int n = 0;
    for (auto &dev : clazz->try_scan())
    {
        auto id = id_gen->next();
        if (id == util::null_id)
        {
            KLOG_PANIC("Too many device register to system");
        }
        dev->id = id;
        unbinding_device_map->insert(id, dev);
        n++;
    }
    return n;
}

device *get_device(num_t dev)
{
    auto pdev = device_map->get(dev);
    return pdev.value_or(nullptr);
}

} // namespace dev
