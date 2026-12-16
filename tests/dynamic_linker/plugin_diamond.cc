extern "C" int left_branch();
extern "C" int right_branch();
extern "C" int dependency_value();
extern "C" __attribute__((weak)) int optional_branch();

extern "C" int graph_value()
{
    if (optional_branch)
        return -1;
    return left_branch() * 10 + right_branch() + dependency_value();
}
