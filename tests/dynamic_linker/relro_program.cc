int shared_value = 42;
int *volatile shared_pointer = &shared_value;

extern "C" void _start()
{
    for (;;)
        asm volatile("pause");
}
