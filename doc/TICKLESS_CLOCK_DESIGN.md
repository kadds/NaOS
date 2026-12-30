# NaOS Tickless Clock Design Notes

This document records the implementation constraints, state machine, counter
surface, and verification evidence for `doc/TICKLESS_CLOCK_ADR.md`.

## Parameters and boot selection

- `nohz=off|0`, `nohz=idle|on` (default), `nohz=full`.
- `lapic_timer=auto|oneshot|tscdeadline` (accepts `one-shot` and
  `tsc-deadline` spellings). `tscdeadline` without hardware/frequency support
  panics with the rejection reason; `auto` falls back to one-shot and logs the
  reason.
- `kvmclock=on|off|auto`, `tsc=on|off`, `hpet=on|off`, `acpipm=on|off`,
  `pit=on|off` control clock selection. `cmdline::get_bool` accepts
  `1/0`, `on/off`, `true/false`, and `yes/no`.
- `nohz_housekeeping_ms` defaults to 1000 ms. When the ACPI PM clock is
  selected, periods beyond half the 24-bit PM timer range (about 2.3 s) log a
  wrap-risk warning; periods beyond the full range (about 4.7 s) log a wrap-loss
  risk error.
- `nohz_log_interval` defaults to `0` (disabled); positive values enable the
  periodic `nohz-stats` summary in seconds.

The effective mode, requested mode, degradation reason, clock, timer source,
and fallback-tick policy are printed in the `nohz: ...` startup line. The
selected timer source is also printed in `lapic-timer: ...`.

## Hardware timer path

The Local APIC one-shot source leaves its LVT timer unmasked after startup and
programs only the initial-count register on arm/cancel. The TSC-deadline source
writes `IA32_TSC_DEADLINE` (MSR `0x6e0`) with a precomputed conservative
fixed-point ns->ticks conversion rounded up; past deadlines become an immediate
one-tick trigger. An interrupt clears the armed generation without touching
per-CPU APIC registers; each timer interrupt therefore pays only the generic
EOI write. The LVT divide value is written once per CPU during initialization.

KVM pvclock is used as a clock source when available; its
`tsc_to_system_mul/shift` can also provide the floor TSC frequency estimate for
TSC-deadline when CPUID.15H is absent. TSC clocks use a rounded fixed-point
multiplier for cycles->ns and a 48-bit fixed-point ceiling conversion for
ns->ticks.

## CPU tick state machine

| State | Tick | Housekeeping | Entry | Exit |
|---|---|---|---|---|
| `periodic` | 5 ms | none | scheduler start / wake / multiple runnable tasks | idle or single-task busy stop |
| `idle_stopped` | off | only ACPI PM (1 Hz) | `schedule()` selects idle task with empty ready queues | ready work wakes CPU or ACPI PM housekeeping |
| `busy_stopped` | off | 1 Hz | `full` mode, single non-idle RT/CFS runnable thread, no affinity/cleanup/need-schedule work | second runnable, affinity change, housekeeping tick finds ready work |

`request_tick_restart()` is called from `scheduler::add`,
`update_state(ready)`, migration into a destination CPU, and affinity changes
while holding the runqueue lock. It records a restart reason and, for a remote
CPU, requests a reschedule. `schedule()` performs the state transition before
committing the next thread, using the clock reading it already took for
scheduler metrics. Entering `periodic` reloads the deadline as `now + 5 ms`;
leaving `idle_stopped` accounts the elapsed idle interval first.

## Timer callback path

`event_source::on_interrupt()` only consumes the armed state and sets the
per-CPU `timer_due` flag. After EOI, `do_irq()` consumes that flag and calls
`timer::handle_due_fast(regs)` while interrupts remain disabled, preemption is
disabled, and the same interrupt stack and soft-IRQ context semantics are
preserved. The generic soft-vector scan is skipped when no other soft bits are
pending.

A timer interrupt:

1. uses the timestamp already sampled by `begin_irq` as its entry time;
2. processes at most 32 callbacks (sample slot, tick, housekeeping, summary,
   and deadline watchers), releasing the timer queue lock before callbacks;
3. reads the clock once after callbacks; that value is reused for both the IRQ
   accounting end time and the single rearm;
4. skips rearm when the new earliest deadline is within 1 us of the currently
   programmed deadline and the source is still armed;
5. cancels the source when no watcher, scheduler tick, housekeeping, summary,
   or profile deadline remains.

If the callback budget is exhausted, the hardware source is not rearmed and
the existing bounded soft-IRQ timer drain continues processing. `cancel()`
preserves the baseline waiting semantics for an active callback, including
self-cancel returning false.

## Accounting and boundary hooks

Tick modes (`off` and `idle`) account CPU user/kernel/idle/irq time through the
per-CPU state/stamp state machine driven by the 5 ms tick and housekeeping
tick. The IRQ duration accumulated by `begin_irq`/`end_irq` is separated from
the non-IRQ interval.

`full` installs boundary accounting by keeping six 5-byte call sites in
`klib.S`, `interrupt.S`, and `exception.S` and patching them to NOPs when
`full` is not active. The hooks read raw, unserialized `rdtsc` and accumulate
raw cycles in per-CPU buckets and per-thread `user_cycles`/`sys_cycles`; reads
convert cycles to nanoseconds/microseconds using the shared TSC conversion.
IRQ and exception nesting states are saved per CPU in small arrays. Thread
switches use a startup-selected function pointer (no-op in off/idle), crediting
the outgoing state to the old thread and seeding the incoming thread's state.
Hot accounting updates use single-writer relaxed load/store rather than locked
read-modify-write operations.

CFS vtime and RR budget are derived from actual execution time at ticks,
schedule boundaries, tick restore, and housekeeping ticks. CFS uses an exact
per-thread remainder so sub-tick execution is not truncated.

## Profile sampling

Each CPU has a deadline slot for profile sampling included in the timer
minimum. The slot is updated from the running thread's process session on
thread switches and via `SMP::call_cpu` when sessions start/stop or filters
change. With no active session the slot is empty. When the slot expires, the
hard timer path calls `task::profile_timer_sample(regs, entry_now_ns)`, which
checks the session/lease/filter state, records a sample using the existing
`na_perf_sample_header_v1` wire format, advances the per-CPU next sample time
by the absolute period (catching up to `now + period` if late by at least one
period), and returns the next deadline.

## Idle and polling cleanup

- `idle_task` uses `cpu_idle::idle_enter(expected_idle_ns)`/`idle_exit()` with
  an `sti; hlt` implementation.
- Orphan channel collector creation failures schedule a one-shot BSP retry
  timer (100 ms doubling to 1 s); the timer only wakes the idle loop, which
  retries thread creation outside timer context. The normal path schedules no
  timer and the idle loop does not rely on periodic wakes.
- Terminal framebuffer refresh schedules a 16.7 ms coalesced timer only when
  terminal output marks data dirty; there is no periodic refresh timer.
- AMD-Vi fault polling remains a documented exception: it polls at 1 ms for
  the first second without events, backs off to 100 ms, and immediately returns
  to 1 ms on any event.

## Observations

- `nohz=off`: 2-CPU boot summary reported about 178 timer IRQs/s per CPU
  (including boot) with `tick_stops=0` and `acct_boundary=0`.
- `nohz=idle` on KVM pvclock with `host,migratable=off,+invtsc`: boots to
  shell, selects TSC-deadline, reports zero early/spurious fires, and
  stops/restarts CPU ticks in pairs. `naos-smoke-suite --system-metrics`
  passes, including the CPU-load accounting check.
- 4-core and 8-core `nohz=idle` boots reach the shell. A 4-core 30-second
  idle run reported 9-12 timer interrupts per 10-second interval
  (~0.3/s/CPU); `tick_stops` and `tick_restarts` advanced in pairs.
- `nohz=full`: boots to shell; `naos-smoke-suite --system-metrics` passes
  (including `cpu-load accounting PASS` and `system-metrics: PASS`), and the
  Rust `initd prototype` smoke passes with boundary accounting enabled.
- Single-core `--spin` in `full` mode: one CPU-bound thread enters
  `busy_stopped` (`nohz_busy_ns` grows with almost no timer interrupts); when a
  second thread becomes runnable the 5ms tick resumes, `busy_ns` stops growing,
  and the next 10-second interval records about 2000 timer interrupts.
- `naos-smoke-suite --tickless` passes in `off`, `idle`, and `full`: one
  million `CLOCK_REALTIME` reads are nondecreasing with 1us minimum step and
  zero realtime-minus-monotonic drift; `nanosleep` and futex timeouts across
  100us-100ms report zero early completions.
- Live profiling (`tests/observation_smoke.py --guest`) passes in idle and
  full modes with 138/139 samples respectively, mixed user/syscall/kernel
  stacks, and tick state remaining stopped while sampling.
- `lapic_timer=oneshot`: `full` + one-shot boots and passes
  `system_metrics_init.sh` with boundary accounting and `IO_DONE status=0`.
  TSC-deadline mode keeps `apic_reg_writes` at startup/cancel writes only and
  its `tsc_deadline_writes` tracks arms.
- `nohz=off` PIT degradation (`kvmclock=off tsc=0 hpet=0 acpipm=0 pit=1
  nohz=idle`): logs `nohz: mode=off requested=idle reason=clock-pit
  clock=pit`, selects the off-mode periodic path, and reaches the user shell.
  PIT and ACPI PM clock state is serialized across CPUs. The PIT clock uses
  the full 16-bit counter range (~54.9 ms wrap) so the 5 ms off-mode tick
  observes every wrap; the boot summary reports `early_fires=0`.
- ACPI PM (`kvmclock=off tsc=0 hpet=0 acpipm=1 pit=0`): reports
  `clock=acpipm` with `fallback-tick=1Hz(all)` and advances 1 Hz housekeeping.
- Debug, Release, and KASAN (`build-asan`) kernel targets compile after the
  boundary-hook and timer changes.

The virtio-console kernel-log bridge originally polled an empty log stream
every 50 ms. `klog_stream` reads now defer on a log-commit wait queue, so the
bridge blocks until a record exists and no longer owns a polling timer. On a
normal service-bearing 2-CPU `nohz=idle` boot, the 10-second idle delta dropped
from ~350 timer IRQs (dominated by that poll) to 10 timer IRQs (~0.5/s/CPU),
including the kernel diagnostic summary and remaining service timers. Kernel
idle timer state itself keeps no fallback period on TSC/pvclock; only due
kernel work or userland deadlines arm the event source.
