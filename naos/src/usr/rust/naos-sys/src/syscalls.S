.text

.macro naos_syscall name, number
.globl \name
.type \name, @function
\name:
    movq $\number, %rax
    pushq %r10
    pushq %r11
    pushq %r12
    movq %rcx, %r12
    movq %rsp, %r10
    syscall
    popq %r12
    popq %r11
    popq %r10
    retq
.size \name, .-\name
.endm

naos_syscall _s_log, 1
naos_syscall _s_clock, 2
naos_syscall _s_exit, 4
naos_syscall _s_exit_thread, 5
naos_syscall _s_sleep, 6
naos_syscall _s_current_pid, 7
naos_syscall _s_current_tid, 8
naos_syscall _s_sigsend, 9
naos_syscall _s_sigmask, 10
naos_syscall _s_futex, 3
naos_syscall _s_tcb_set, 11
naos_syscall _s_clone, 13
naos_syscall _s_yield, 14
naos_syscall _s_getrandom, 45
naos_syscall _na_handle_close, 17
naos_syscall _na_channel_create, 18
naos_syscall _na_channel_send, 19
naos_syscall _na_channel_receive, 20
naos_syscall _na_channel_discard, 21
naos_syscall _na_epoll_create, 22
naos_syscall _na_epoll_ctl, 23
naos_syscall _na_epoll_wait, 24
naos_syscall _na_handle_duplicate, 25
naos_syscall _na_handle_restrict, 26
naos_syscall _na_handle_get_info, 27
naos_syscall _na_protocol_descriptor_create, 28
naos_syscall _na_protocol_endpoint_create, 29
naos_syscall _na_protocol_endpoint_metrics_get, 50
naos_syscall _na_protocol_endpoint_metrics_control, 51
naos_syscall _na_invoke_submit, 30
naos_syscall _na_invoke_oneway, 31
naos_syscall _na_invocation_cancel, 32
naos_syscall _na_invocation_take_result, 33
naos_syscall _na_responder_reply, 34
naos_syscall _na_responder_fail, 35
naos_syscall _na_bootstrap, 36
naos_syscall _na_memory_map, 38
naos_syscall _na_process_handle_open, 41
naos_syscall _na_process_spawn, 42
naos_syscall _na_pipe_create, 43
naos_syscall _na_memory_create, 44
naos_syscall _na_memory_unmap, 39
naos_syscall _na_memory_protect, 46
naos_syscall _na_memory_reserve, 47
naos_syscall _na_memory_release_reservation, 48
naos_syscall _na_image_enter, 49
naos_syscall _na_eventfd_create, 54
naos_syscall _na_eventfd_read, 55
naos_syscall _na_eventfd_write, 56
naos_syscall _na_timerfd_create, 57
naos_syscall _na_timerfd_settime, 58
naos_syscall _na_timerfd_gettime, 59
naos_syscall _na_timerfd_read, 60
naos_syscall _na_signalfd_create, 61
naos_syscall _na_signalfd_read, 62
naos_syscall _na_memory_resize, 63
naos_syscall _s_set_thread_name, 64
naos_syscall _s_clock_set, 65
naos_syscall _na_invoke_call, 66
naos_syscall _na_client_take_completed, 67
naos_syscall _na_client_cancel_token, 68
naos_syscall _na_channel_reply_recv, 69
