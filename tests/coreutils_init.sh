#!/bin/sh

# Opt-in guest test. Invoke external paths explicitly to bypass shell builtins.
failed=0
check() {
    label="$1"
    shift
    if "$@"; then
        /bin/busybox echo "coreutils-smoke: $label pass"
    else
        /bin/busybox echo "coreutils-smoke: $label fail"
        failed=1
    fi
}

check version /bin/sh -c '/bin/cat --version | /bin/busybox grep -q 0.0.30'
check dispatch /bin/sh -c '/bin/coreutils echo direct | /bin/busybox grep -q "^direct$"'
check backup /bin/sh -c '/bin/busybox echo backup | /bin/busybox grep -q "^backup$"'
check pipe /bin/sh -c '/bin/echo -e "a\nb\nc" | /bin/wc -l | /bin/busybox grep -q "^[[:space:]]*3[[:space:]]*$"'
check ls /bin/sh -c '/bin/ls -la /etc | /bin/busybox grep -q virtio-console'
check ls_all_subdir /bin/sh -c 'cd /etc && /bin/ls -all | /bin/busybox grep -q virtio-console && cd .. && test "$(/bin/pwd)" = "/"'
check date /bin/date
check env /bin/sh -c 'test "$(/bin/env FOO=bar sh -c "echo \$FOO")" = bar' 
check command /bin/rust-smoke-suite --stdio command
check pwd /bin/sh -c 'test "$(/bin/pwd)" = "$PWD"'
check true /bin/true
check false /bin/sh -c '/bin/false; test "$?" -eq 1'
check sleep /bin/sleep 1
check test /bin/test -d /etc
check stdio_terminal /bin/sh -c '/bin/rust-smoke-suite --stdio terminal </dev/console >/dev/console; status=$?; exit "$status"'
check stdio_closed_input /bin/sh -c '/bin/rust-smoke-suite --stdio closed-input <&-'
check stdio_closed_output /bin/sh -c '/bin/rust-smoke-suite --stdio closed-output 1>&-; status=$?; exit "$status"'
check stdio_pipe /bin/sh -c '/bin/echo hello | /bin/rust-smoke-suite --stdio copy | /bin/busybox grep -q "stdio smoke: pass"'
check bracket '/bin/[' -d /etc ']'

work="/tmp/coreutils-smoke-$$"
check mkdir /bin/mkdir -p "$work/sub"
check redirect /bin/sh -c '
    /bin/echo -e "first\nsecond\nthird" > "$1/input" &&
    /bin/cat < "$1/input" | /bin/head -n 2 > "$1/output" &&
    test "$(/bin/tail -n 1 "$1/output")" = second
' sh "$work"
check stdio_file /bin/sh -c '
    /bin/echo hello > "$1/hello" &&
    /bin/rust-smoke-suite --stdio copy < "$1/hello" > "$1/stdio" &&
    /bin/busybox grep -q "stdio smoke: pass" "$1/stdio"
' sh "$work"
check stdio_broken_pipe /bin/sh -c '
    /bin/rust-smoke-suite --stdio broken-pipe | /bin/head -c 1 > "$1/one"
    /bin/wc -c < "$1/one" | /bin/busybox grep -q "^[[:space:]]*1[[:space:]]*$"
' sh "$work"
check touch /bin/sh -c '
    /bin/touch -t 202601010000 "$1/stamp" &&
    /bin/ls -l "$1/stamp" | /bin/busybox grep -q "Jan  *1"
' sh "$work"
check copy_move /bin/sh -c '
    /bin/cp "$1/input" "$1/copy" &&
    /bin/mv "$1/copy" "$1/moved" &&
    test "$(/bin/cat "$1/moved")" = "$(/bin/cat "$1/input")"
' sh "$work"
check stderr /bin/sh -c '
    /bin/cat "$1/missing" 2> "$1/error" &&
    exit 1
    test -s "$1/error"
' sh "$work"
check broken_pipe /bin/sh -c '
    /bin/yes test | /bin/head -n 1 > "$1/early"
    test "$(/bin/cat "$1/early")" = test
' sh "$work"
check extensions /bin/sh -c '
    /bin/seq 3 | /bin/wc -l | /bin/busybox grep -q "^[[:space:]]*3[[:space:]]*$" &&
    test "$(/bin/printf "abc" | /bin/tr a-z A-Z)" = ABC &&
    test "$(/bin/printf "abc" | /bin/base64)" = YWJj &&
    test "$(/bin/printf "abc" | /bin/sha256sum | /bin/cut -d " " -f 1)" = ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad
'
check rmdir /bin/rmdir "$work/sub"
check rm /bin/rm -rf "$work"

/bin/busybox echo "coreutils-smoke: status=$failed"
/bin/poweroff
exit "$failed"
