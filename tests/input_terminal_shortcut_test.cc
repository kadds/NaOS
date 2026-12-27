#include "kernel/input/terminal_shortcut.hpp"

#include "catch2_compat.hpp"

TEST_CASE("terminal shortcuts require both control and alt")
{
    REQUIRE(input::terminal_shortcut_target(NA_KEY_F1, false, false) == input::terminal_target::none);
    REQUIRE(input::terminal_shortcut_target(NA_KEY_F12, false, true) == input::terminal_target::none);
    REQUIRE(input::terminal_shortcut_target(NA_KEY_F1, true, false) == input::terminal_target::none);
    REQUIRE(input::terminal_shortcut_target(NA_KEY_F12, true, false) == input::terminal_target::none);
}

TEST_CASE("ctrl+alt+f1/f12 select user or kernel debug terminal")
{
    REQUIRE(input::terminal_shortcut_target(NA_KEY_F1, true, true) == input::terminal_target::user);
    REQUIRE(input::terminal_shortcut_target(NA_KEY_F12, true, true) == input::terminal_target::kernel);
    REQUIRE(input::terminal_shortcut_target(NA_KEY_F2, true, true) == input::terminal_target::none);
}
