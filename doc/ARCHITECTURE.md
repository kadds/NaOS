# NaOS Architecture

## System Overview

NaOS is a freestanding 64-bit x86-64 operating system. GRUB loads the kernel using the Multiboot2 protocol; the same kernel and root filesystem image can be booted from an ISO or disk image. QEMU and Bochs are the primary development emulators. Kernel serial output is written to `<build-dir>/kernel_out.log`.

## Source Organization

- `naos/src/kernel/` contains the kernel implementation: architecture setup, interrupts, devices, memory management, filesystems, I/O, scheduling, tasks, and system calls.
- `naos/include/naos/` contains the user-visible native ABI and canonical wire headers. It is the only NaOS project include root
  exposed to userland targets.
- `naos/includes/kernel/` contains kernel-private headers, generally matching the subsystem layout under `src/kernel`; only the
  kernel target receives this include root.
- `naos/src/usr/` contains userland programs: `rust/` holds the Rust system services (`initd`, `vfsd`, `ext4d`, `platformd`, `pcied`, `netd`, `authd`, `inputd`, `displayd`, `logd`, `sshd`, etc.) and CLIs, `busybox/` is the pinned BusyBox source (shell and minimal applets), `uutils/coreutils` provides standard POSIX coreutils, and the native `free`, `ps`, `poweroff`, and `reboot` tools use NaOS-specific protocols.
- `naos/freelibcxx/` provides freestanding C++ containers and utilities used by the kernel.
- `naos/libc/mlibc/` provides the C library and startup objects used by userland programs.
- `run/` holds emulator configuration and the fake root filesystem; `util/` contains image, disk, symbol, and emulator helpers.

## Build and Image Flow

The build cross-compiles mlibc for the `naos` target, then CMake builds the kernel, Rust userland services, `uutils/coreutils`, and native C++ tools. An independent out-of-tree Make invocation builds pinned BusyBox 1.37.0 as a dynamic PIE binary (`ET_DYN`, loaded via `/bin/ld-naos`) against NaOS mlibc. The stripped BusyBox binary is installed as `/bin/busybox` (providing `/bin/sh` and minimal applets), while standard POSIX utilities such as `date`, `head`, `tail`, `wc`, `ls`, and `cat` are provided by Rust `uutils/coreutils`. CMake copies `run/fakeroot` into `<build-dir>/bin/rfsroot` and stages system services under `/bin/sys`, PCI/VirtIO drivers under `/bin/drive`, and ordinary commands under `/bin`. It does not build a production `root.img`; the kernel is emitted as `<build-dir>/bin/system/kernel` and does not load `ksybs` at runtime.

For an ISO boot, `python3 util/run.py --build-dir build-debug q --iso -n` stages GRUB, the kernel and the early-service modules into `build-debug/iso` and writes `build-debug/image/naos.iso` with `grub-mkrescue`. The ISO attaches the same build-local ext4 VirtIO disk used for BIOS disk boots. The disk holds `initd`, ordinary commands, and the rest of the system tree. Disk boots load the early files from the ext4 partition through the BIOS GRUB loader. Existing images keep their filesystem (ext4 default; legacy FAT32 supported). The launcher uses KVM when `/dev/kvm` is available and TCG otherwise. Headless runs use `-n` and write serial output to `build-debug/kernel_out.log`.

### Multiboot root and early-service modules

Service Multiboot modules declare their authority token in the module command
line. The kernel preserves every module's physical range in
`kernel_start_args::boot_modules`; an empty or unknown token grants no service
authority but remains reserved from the allocator and firmware mappings. The
production early service set contains `platformd`, `pcied`, `vfsd`, `rootfsd`
(`ext4d`, the ext4-backed worker), and the `pdrv-vblk` (`virtioblkd`) plus optional
`pdrv-vio` (`virtioiod`) VirtIO drivers. The kernel also
checks the separate `ld-naos` module as an ET_DYN image at boot. The set excludes
`initd`, `ramdiskd`, `blockd`, or a root-image module. `rootfsd` mounts the real
ext4 system volume; after that mount commits, `vfsd` opens `/bin/sys/initd` from
the disk and starts the ordinary system manager. Filesystem workers resolve
the block catalog and VFS mount authority through ServiceDirectory. The early
services are Rust implementations, as assigned by the VFS/BlockDevice ADR r7.
See the [userspace dynamic linker ADR](USERSPACE_DYNAMIC_LINKER_ADR.md) for the
loader-first path and the migration of default spawn and exec.

ServiceDirectory URIs are hierarchical and shared by NaOS and Linux. `kernel/...`
names kernel-published typed endpoints, `system/...` names stable machine-wide
services owned by system daemons, and `service/...` names general service roles
and boot resources; `service` does not imply a particular provider. A path gets
an instance key only when callers need to choose among multiple named instances.
Protocol revisions are negotiated through the interface contract, not encoded
as `/0`; dynamic objects travel as capabilities instead of per-object global
names.

The current production vertical slice publishes `naos://service/fs/vfs`,
`naos://service/fs/ext4`, and the PCI block-device catalog at
`naos://system/pci/block-device-catalog` (with private factory at
`naos://service/pci/block-device-factory`). `ServiceDirectory.list_prefix` and
`ServiceLocator::list` enumerate matching names below a URI prefix. The
in-memory `ramdiskd` URI remains available to Linux/unit-test flows but is not
the production root-disk backend.

In production, `pcied` loads the early `virtioblkd` module and makes the
physical block catalog discoverable to `rootfsd` (`ext4d`). The filesystem
worker acquires its block lease and mount authority through ServiceDirectory;
no block lease or mount-control capability is embedded in bootstrap. The
`vfsd` listener is published only after the system-volume mount commits, then
vfsd reads `/bin/sys/initd` from that mounted filesystem and starts it with the
mounted-root and cwd endpoints. `initd` owns `ttyd`, `consoled`, `displayd`,
`inputd`, `logd`, `netd`, `authd`, the shell, and
ordinary service supervision; it does not spawn filesystem workers or receive
block capabilities. A boot without required early modules or a valid mounted
volume stops with an explicit configuration error; it never opens an
executable through a kernel root filesystem.

## Kernel Logging and QEMU Debugging

The kernel logging architecture is recorded in
[`ADR_KERNEL_LOG.md`](ADR_KERNEL_LOG.md) and extended by
[`KERNEL_LOG_DMESG_PRD.md`](KERNEL_LOG_DMESG_PRD.md) and
[`USERSPACE_LOGD_ADR.md`](USERSPACE_LOGD_ADR.md).

Kernel diagnostics use the fixed-module `KLOG_*` API in
[`kernel/log.hpp`](../naos/includes/kernel/log.hpp). Each call is retained as
one record with an internal sequence, level, timestamp, CPU, PID/TID, module,
source line, and bounded message. The sequence is not printed in the
human-facing text format. Structured messages escape control characters;
`KLOG_RAW` is reserved for stack, register, and firmware dumps that may span
multiple lines. The logger progresses through static early storage, the
runtime retention ring (512 KiB default), and an emergency panic path. Serial
and console output is handled by kernel workers, while userland reads kernel
logs via the `KernelLog` protocol (`/bin/dmesg`) and centralized system logging
lives in `/bin/sys/logd` (`/bin/logctl`). Userland `_s_log` records use the
current process executable basename, truncated to 12 characters, instead of the
syscall implementation's
kernel module name; duplicate `name: ` prefixes in the message are removed.
Panic output includes the current register, MSR, control-register, and stack
dump before halting.

The relevant kernel command-line settings are `kernel_log_level`,
`kernel_log_sinker`, `kernel_log_buffer_size`,
`kernel_log_early_buffer_size`, `kernel_log_filter`,
`kernel_log_emergency_serial`, and `quiet`. Runtime storage defaults to 32 KiB
and accepts 8 KiB–1 MiB; early storage defaults to 8 KiB and accepts
1–8 KiB. The sinker format is
`<console|serial|dmesg>:<on|off>:<level>:<color|nocolor>`. Sink colors are
never stored in records or sent through the emergency serial path.

QEMU keeps the legacy GDB listener with `-s` on the default path. Use
`--wait-gdb` to add `-S`, `--gdb-port PORT` to select a validated TCP port,
`--qemu-debug` to write `<build-dir>/qemu.log`, `--monitor PATH` for a Unix monitor
socket, and `--no-reboot` to add `-no-reboot`. These options are
assembled identically for ISO, disk, and UEFI boots:

```bash
python3 util/run.py --build-dir build-debug q --iso -n --wait-gdb --gdb-port 12345 --no-reboot
python3 util/run.py --build-dir build-debug q --iso -n --qemu-debug --monitor /tmp/naos-qemu.monitor
```

The standard Q35 launch supplies the root VirtIO device's BAR windows through
an SSDT compiled in the selected build directory. Its BIOS and OVMF layouts use
VT-d interrupt remapping and the same per-function grant path as physical
hardware. Custom QEMU topology runs can supply their own SSDT and IOMMU options.
The [userspace VirtIO P0 ADR](USERSPACE_VIRTIO_ADR.md) defines the shared
asynchronous I/O requirements and acceptance criteria for the block, network,
console, input and RNG drivers.

An opt-in run (`--init-script`, used by the gated boot smokes) ends the boot from
inside the guest: the injected `/etc/init.sh` runs its smoke, records the status, and
then calls `/bin/poweroff`. Machine teardown belongs to whoever drives the boot, not to
a test binary, so a smoke only reports a verdict. `/bin/poweroff` and `/bin/reboot`
request transitions through the `PlatformPowerControl` service published by `platformd`.
The service applies policy and asks the kernel to commit the typed platform transition.
This is why the guest-power-off path must stay enabled: a run that is finished would
otherwise idle until the launcher's `--timeout` limit.

### VirtioConsole (`vcon`) Shell Automation

For interactive debugging and multi-case userland automated testing, standard Q35
launches expose a build-local VirtioConsole Unix socket at
`<build-dir>/vcon.sock` (`server=on,wait=off`):

- In headless (`-n`) runs, `virtconsole` port `nr=0` (`console0`) binds directly
  to `<build-dir>/vcon.sock`.
- In graphical runs, `console0` stays on the GTK `vc` tab for manual use while
  port `nr=2` (`console1`, configured in `run/cfg/virtio-console.toml`) exposes
  `<build-dir>/vcon.sock` in parallel.
- Pass `--vcon-socket PATH` to override the socket path or `--no-vcon-socket` to
  disable the socket backend.

Inside the guest, `gettyd` watches `VirtioConsole` host-connection state:
connecting allocates a `ttyd` PTY and spawns `/bin/sh`, and disconnecting tears
down the session with `SIGHUP` so the next connection gets a clean shell. On the
host, `util/vcon.py` provides both a CLI (`wait-ready`, `exec [--klog]`,
`attach`) and an importable `VconClient` for Python tests:

```bash
python3 util/vcon.py --build-dir build-debug wait-ready
python3 util/vcon.py --build-dir build-debug exec --klog "/bin/ps"
python3 util/vcon.py --build-dir build-debug attach
```

Commands are framed with echo-immune `echo`-builtin markers so stdout and exit
codes are captured accurately without modifying or repacking the disk image.
Prefer `vcon` over `--init-script` whenever a test runs after normal boot and
`gettyd` is available; keep `--init-script` for `initd` hook tests, custom
topologies without `virtio-serial`, and early boot-failure tests.

## Extension Boundaries

Keep hardware- and CPU-specific code in `naos/src/kernel/arch`, reusable kernel facilities in their subsystem directories, and user-facing functionality under `naos/src/usr`. Kernel code must remain freestanding and avoid hosted-library, exception, and RTTI assumptions. Userland code should use mlibc rather than directly depending on host Linux APIs.

## Native Object/Capability Boundary

The native ABI is defined by [`OBJECT_CALL_ADR.md`](OBJECT_CALL_ADR.md) and
[`naos/abi.h`](../naos/include/naos/abi.h). A user-visible
handle is an opaque process-local `u64`; the kernel capability table stores the
binding, protocol scope, revision/features, meta rights, protocol rights, and
generation. RESERVED entries are never returned by lookup, and handle values
are monotonic for the lifetime of a process.

Raw channels own bounded FIFO messages. Resource dispositions are snapshotted
and committed transactionally, with MOVE/DUPLICATE attenuation and iterative
orphan-channel collection. Async protocol endpoints use immutable descriptors,
Invocation/Responder one-shot lifetimes, explicit cancellation/deadline
outcomes, and result take transactions. The system protocols are specified in
`idl/system/`; `idl/naoidl.py` generates their public UAPI, canonical wire
codecs, and typed bindings under each build directory's generated include root
(for example `build/naos/naos/generated/system`). The source tree contains only
`.naidl` schemas; ABI JSON manifests and generated headers never belong under
`idl/system`. Both the mlibc compatibility edge and the kernel invocation dispatcher consume those
generated request/response codecs. The schemas therefore define the native
method ordinals and payload layouts shared by applications and the kernel.

Root/cwd are process path context, not entries in the capability table.
Bootstrap exposes native Directory, ServiceDirectory, and Stream capabilities; mlibc maps these
to its private POSIX fd table (where only the numeric indices 0/1/2,
`O_NONBLOCK`, `O_APPEND`, and `FD_CLOEXEC` exist). TTY and PTY control calls
are protocol methods (`TerminalManager`/`TerminalMaster`/`TerminalSlave`),
with job control and driver signal delivery through the
`TerminalJobControl`/`TerminalDriverControl`/`TerminalDriverFactory`
KernelViews; terminal byte flow is no longer kernel Stream state. The line
discipline lives in the userland `ttyd` service, the renderer/keymap in
`consoled`, and kernel PS/2 input is published via `InputDevice` (`naos://kernel/input/ps2`)
and aggregated by `inputd` (`InputSeat` at `naos://system/input`).
The kernel console pseudo devices only mirror early/emergency diagnostics.
MemoryObject operations are typed KernelView object calls with bounded limits
and protocol-right checks; virtual-memory mapping remains a separate
address-space syscall. User-space shared-memory rings live in `naos/libipc`
and do not create a kernel object.

`NA_SYSCALL_MEMORY_CREATE` (44) creates a bounded MemoryObject capability. The task loader uses a MemoryObject executable
boundary; boot modules use immutable views, while regular File-backed images attach the File client as a pager. A fault
loads an aligned 16 KiB window (up to four pages) through one File.pread into a MemoryObject data-plane buffer, then
installs those same physical pages in the executable object. The kernel pager worker performs the IPC, so this keeps
lazy executable loading without reintroducing a kernel pathname lookup or a temporary payload copy.

A `NA_MEMORY_MAP_SHARED` mapping of a page-backed MemoryObject is served by the object's
own page frames rather than a private per-process page: the kernel view and every shared
mapping read and write the same bytes, so the steady state performs no per-request
payload copy and no page-table update. Private mappings keep the existing
fault-in-a-private-page and copy-back behavior, and `fork` keeps shared frames shared in
both address spaces while private frames stay COW. See
[`MEMORY_OBJECT_SHARING_ADR.md`](MEMORY_OBJECT_SHARING_ADR.md) for the admission,
lifetime and COW rules.

Userland bulk regions are the shared data plane on both platforms. `naos/libipc` owns the
transport-neutral channel/ring state machines; `servicekit` expresses one region request
for both transports through a single admission decision (`admit_service_region`) so the
same request is admitted or refused identically on NaOS and Linux, and each service
declares an admission bound that its transport enforces. See
[`DATAPLANE_MEASUREMENTS.md`](DATAPLANE_MEASUREMENTS.md) for the measured baseline and the
transport gating decision.

The service-side loop has one owner: `servicekit::Server::serve` runs the receive loop,
applies admission, and decides fault policy (a peer that disconnects or sends an
unacceptable frame costs that peer; anything else is fatal and becomes the exit code the
supervisor acts on). A service implements `ServeHandler` for everything after admission --
dispatch, ordering, and the reply -- which is where services legitimately differ. Dispatch
itself stays generated from NaoIDL, so servicekit does not depend on protocol bindings and
a service cannot drift from the schema's method set by hand.

mlibc now keeps root and cwd as runtime directory bindings and consumes Directory revision 1 methods
(`stat_node`, `sync`, `rename_at`, `link_at`, and `clone_binding`). It uses a sized read-only MemoryObject plus a File
pager as the bridge for private
file `MAP_PRIVATE` mappings. The following compatibility fallbacks are deliberately transitional and must be removed with
the corresponding service guarantees in Phase 4: the `renameat`/`linkat` unequal-dirfd `EXDEV` shortcut, directory-fd
`fsync`, open-plus-stat emulation, fork/spawn duplicate fallback, and the file-backed `MAP_PRIVATE` mapping fallback.

ServiceDirectory is currently a kernel-backed typed registry carried through
the common bootstrap contract. `register` moves a resource capability into the registry,
`resolve` transfers it back to the caller, and `unregister` releases it;
non-unique objects may be resolved repeatedly. Locator keys are canonical
local URIs such as `naos://system/console`; the protocol UUID identifies the
wire contract and is not a service locator. The userland service manager and
namespace policy remain the next layer above this primitive.

Native process creation is a two-stage transaction: the kernel creates a
deferred child with an empty resource table, transfers the executable and one
bootstrap-channel endpoint, and starts the child only after the endpoint is
installed. The parent then duplicates the explicitly selected namespace,
stdio into a versioned bootstrap message. The child consumes that message once,
closes the channel endpoint, and enters userland with only the transferred
startup resources; kernel-owned authorities are resolved by URI. POSIX `posix_spawn` uses this
path when no file actions or spawn attributes require the compatibility
implementation.

The old kernel `file_desc -> kobject` table, VFS `ioctl` switch, and native
open/read/write/dup2/fcntl/ioctl syscall registrations are not part of the
native boundary. The POSIX names in mlibc and applications are compatibility
surface only and dispatch through typed capabilities.

## Include Boundaries

The include dependency direction is intentionally one-way:

```text
userland / mlibc / generated protocol bindings
        │
        ├── naos/include/naos   (public ABI and canonical wire)
        ├── idl/system          (only `.naidl` protocol source, from root/idl submodule)
        └── build/naos/naos/generated (ABI JSON and public generated bindings)

kernel implementation
        ├── naos/include/naos   (public ABI consumed at syscall boundaries)
        └── naos/includes/kernel (private kernel mechanisms and concrete objects)
```

Kernel sources include private headers as `kernel/...`; userland and generated
bindings include public headers as `naos/...`. The build does not install the
kernel include root on userland targets, so a userland component cannot acquire
VFS, scheduler, object-reference, or other kernel-only definitions by include
path accident. NaoIDL source files are protocol specifications, not headers;
their generated public artifacts belong under the build-directory public include
root. CMake and Meson regenerate them before compiling their consumers; the
repository contains no generated system headers, and userland never receives
the kernel-private include root.

## Tickless Clock

The kernel supports three clock modes selected by the `nohz=` kernel
parameter: `off` (`0`), `idle` (`on`, default), and `full`. `nohz=off` keeps
the historical per-CPU 5 ms scheduling tick. `nohz=idle` stops the scheduling
tick when a CPU enters the idle task with empty RT/CFS ready queues.
`nohz=full` additionally stops the tick when a single CPU-bound RT/CFS thread
is the only runnable task on its CPU, while maintaining accounting through
syscall, interrupt, exception, and thread-switch boundaries.

### Timer selection and degradation

- `lapic_timer=auto|oneshot|tscdeadline` selects the per-CPU event source.
  TSC-deadline requires CPUID.1:ECX[24], a known TSC frequency, and either
  invariant TSC or a selected stable KVM pvclock source. `auto` falls back to
  one-shot Local APIC with a logged reason; `tscdeadline` panics when unsupported.
- TSC frequency sources are attempted in order: CPUID.15H, the selected TSC
  clock frequency, KVM pvclock `tsc_to_system_mul/shift` inversion, then
  calibration against the selected reference clock.
- Clocks may be TSC, KVM pvclock, HPET, ACPI PM, or PIT. The PIT clock forces
  `nohz=off` (`reason=clock-pit`). The ACPI PM clock retains a 1 Hz housekeeping
  tick on every CPU in every tick state so the 24-bit counter extension does
  not miss wraps; a configurable fallback period beyond half the counter range
  logs a wrap-risk self-check.
- `full` requires constant TSC and CPU TSC synchronization (KVM pvclock stable
  for the pvclock path); otherwise it degrades to `idle` and logs the reason.

### CPU tick state machine

Each CPU owns a timer queue whose state is one of `periodic` (5 ms tick),
`idle_stopped` (idle task only; no fallback tick except ACPI PM 1 Hz), or
`busy_stopped` (`full`, single runnable thread; 1 Hz housekeeping tick).
Runnable enqueue/wakeup/migration/affinity paths request a restart under the
runqueue lock and assert a reschedule; `schedule()` transitions the tick state
before committing the next thread and reprograms the event source once.

`timer_due` is a per-CPU flag set by the event-source interrupt handler. After
EOI the interrupt path checks it and calls the timer fast path directly,
preserving interrupt-disabled, interrupt-stack, soft-IRQ-context and
preemption constraints while bypassing the generic soft-vector scan. Callback
work is bounded per interrupt; leftover work is requeued through the bounded
soft-IRQ drain. One timer interrupt performs one clock read on entry and one
after callbacks when that same reading is reused by IRQ accounting and rearm.
The event source is cancelled when a CPU has no due work.

### Clock reads, accounting, and profile sampling

TSC clocks use precomputed fixed-point multipliers for both cycles->ns and
ns->ticks (ceil, conservative). `CLOCK_REALTIME` is computed immediately as
the RTC boot base plus monotonic elapsed time; there is no cached `time_tick`.
Full-nohz boundary accounting uses raw `rdtsc`, accumulates raw TSC cycles in
per-CPU and per-thread buckets, converts at read time, and is installed by
patching the boundary call sites at boot; `off`/`idle` leave those sites as
NOPs. CFS vtime and RR budgets use actual execution time in nanoseconds with
remainder carry.

Profile sampling has a separate per-CPU deadline slot folded into the timer
core's minimum deadline, updated on thread switches and by IPI on session
changes. No active session leaves the slot empty. Sample records remain on the
existing protocol; the timer fast path invokes `profile_timer_sample` directly
with the interrupted `regs_t`.

### Lock and interrupt order

Timer watcher lookups/inserts/cancels take the per-CPU timer queue spinlock
with interrupts disabled. The timer fast path releases that lock before
invoking callbacks; callbacks may take a runqueue lock. Scheduler paths holding
a runqueue lock may then take the timer queue lock (runqueue -> timer queue);
timer dispatch never holds the timer queue lock while acquiring a runqueue
lock. Profile session locks are taken outside timer/runqueue locks; IRQ-entry
paths try-lock profile sessions. No timer arm/rearm path allocates memory, logs
from the hard fast path, or takes a blocking lock.

### Idle entry and C-states

`cpu_idle::idle_enter(expected_idle_ns)` / `idle_exit()` abstract idle entry;
the current and only implementation is `sti; hlt`. HLT is the sole idle entry
mechanism until a future C-state feature is added. Any deeper idle state must
either require ARAT (`CPUID.6:EAX[2]`) or provide timer broadcast, and must not
assume tickless timer semantics are safe when the local APIC timer stops.
`cpuid` feature logging reports `arat`, `monitor_mwait`, `tsc_deadline`,
`constant_tsc`, and `nostop_tsc` separately.
