extern "C" int dependency_value() { return 7; }

extern "C" __attribute__((weak)) void __naos_smoke_loader_fault(unsigned);

extern "C" bool arm_loader_fault(unsigned stage)
{
    if (!__naos_smoke_loader_fault)
        return false;
    __naos_smoke_loader_fault(stage);
    return true;
}

extern "C" int dependency_register_branch()
{
    static int count;
    return ++count;
}

extern "C" void dependency_exit(void *argument)
{
    auto &order = *static_cast<int *>(argument);
    order = order * 10 + 2;
}
