extern "C" int dependency_register_branch();

namespace
{
int ordinal;
[[gnu::constructor]] void register_branch() { ordinal = dependency_register_branch(); }
} // namespace

extern "C" int BRANCH_NAME() { return ordinal; }
