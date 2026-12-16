extern "C" int dependency_value();

namespace
{
int state = 3;
int *observer;

[[gnu::constructor(101)]] void first_constructor() { state = state * 10 + dependency_value(); }

[[gnu::constructor(102)]] void second_constructor() { state += 5; }

[[gnu::destructor(101)]] void first_destructor()
{
    if (observer)
        ++*observer;
}
} // namespace

extern "C" int plugin_value(int *notifications)
{
    observer = notifications;
    return state;
}

extern "C" void plugin_fault() { __builtin_trap(); }

asm(".globl zero_symbol\n.set zero_symbol, 0");
