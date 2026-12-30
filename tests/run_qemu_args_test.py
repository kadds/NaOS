#!/usr/bin/env python3
import contextlib
import pathlib
import shutil
import sys
import tempfile
from types import SimpleNamespace


ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "util"))

from build_paths import BuildPaths, build_paths
import run
from run import QemuResult, build_qemu_argv


def options(**overrides):
    values = {
        "iso": True,
        "uefi": False,
        "nographic": True,
        "machine": "q35",
        "intel_iommu": False,
        "intel_iommu_ir": False,
        "no_root_virtio_profile": False,
        "acpi_ssdt": [],
        "no_system_disk": False,
        "qemu_device": [],
        "qemu_drive": [],
        "memory": "128",
        "cores": "2",
        "wait_gdb": False,
        "gdb_port": None,
        "no_gdb": False,
        "qemu_debug": False,
        "qemu_trace_event": [],
        "monitor": None,
        "no_reboot": False,
        "timeout": 1,
        "init_script": None,
        "build_dir": str(ROOT / "build-test"),
    }
    values.update(overrides)
    return SimpleNamespace(**values)


def assert_common_gdb(argv, port):
    if "-s" in argv:
        assert port == 1234
    else:
        assert "-gdb" in argv
        assert f"tcp::{port}" in argv


def main() -> int:
    paths = build_paths(ROOT / "build-test")

    with tempfile.TemporaryDirectory() as directory:
        profile_paths = build_paths(pathlib.Path(directory))
        original_subprocess_run = run.subprocess.run
        commands = []
        try:
            run.subprocess.run = lambda command, **_kwargs: commands.append(command)
            root = options(uefi=True)
            run.prepare_qemu_root_profile(root, profile_paths)
            assert root.intel_iommu_ir
            assert root.acpi_ssdt == [profile_paths.build_dir / "qemu-virtio-root.aml"]
            assert commands[0][3:5] == ["-D", "NAOS_OVMF"]
            for custom in (options(no_root_virtio_profile=True), options(qemu_device=["edu"])):
                run.prepare_qemu_root_profile(custom, profile_paths)
                assert not custom.intel_iommu_ir
                assert custom.acpi_ssdt == []
            assert len(commands) == 1

            edu_ssdt = profile_paths.build_dir / "edu.aml"
            root_ssdt = profile_paths.build_dir / "qemu-virtio-root.aml"
            edu_ssdt.touch()
            root_ssdt.touch()
            amd_edu = options(
                acpi_ssdt=[edu_ssdt], qemu_device=["amd-iommu,pci-id=amdvi", "edu"],
                root_virtio_layout="edu",
            )
            run.prepare_qemu_root_profile(amd_edu, profile_paths)
            assert commands[-1][3:7] == ["-D", "NAOS_EXTRA_PCI", "-D", "NAOS_EDU"]
            assert not amd_edu.intel_iommu_ir
            argv = build_qemu_argv(amd_edu, profile_paths)
            assert [
                argv[index + 1] for index, argument in enumerate(argv) if argument == "-acpitable"
            ] == [f"sig=SSDT,file={edu_ssdt}", f"sig=SSDT,file={root_ssdt}"]
        finally:
            run.subprocess.run = original_subprocess_run

    # Production boot stages the loader and five early modules. Ordinary
    # userspace files belong to the system disk.
    with tempfile.TemporaryDirectory() as directory:
        module_paths = build_paths(pathlib.Path(directory))
        module_paths.system_dir.mkdir(parents=True, exist_ok=True)
        for name in ("kernel", "ld-naos", "platformd", "pcied", "virtioblkd", "vfsd", "ext4d"):
            module_paths.system_dir.joinpath(name).write_bytes(b"ELF")
        module_paths.system_dir.joinpath("services.toml").write_text("version = 1\n[boot]\n", encoding="utf-8")
        module_paths.rootfs_dir.joinpath("etc").mkdir(parents=True, exist_ok=True)
        module_paths.rootfs_dir.joinpath("etc", "hostname").write_text("naos\n", encoding="utf-8")
        module_paths.rootfs_dir.joinpath("bin").mkdir(parents=True, exist_ok=True)
        module_paths.rootfs_dir.joinpath("bin", "init").write_bytes(b"old-init")
        module_paths.rootfs_dir.joinpath("bin", "ld-naos").write_bytes(b"loader command")
        module_paths.rootfs_dir.joinpath("bin", "busybox").write_bytes(b"busybox")
        module_paths.rootfs_dir.joinpath("bin", "sh").symlink_to("busybox")
        module_paths.rootfs_dir.joinpath("boot").mkdir(parents=True, exist_ok=True)
        module_paths.rootfs_dir.joinpath("boot", "kernel").write_bytes(b"old-kernel")
        module_paths.rootfs_dir.joinpath("boot", "user-data").write_bytes(b"keep")
        run.require_boot_artifacts(module_paths)
        module_paths.system_dir.joinpath("ext4d").unlink()
        try:
            run.require_boot_artifacts(module_paths)
        except run.RunError:
            pass
        else:
            raise AssertionError("missing rootfsd boot module must reject the boot")
        module_paths.system_dir.joinpath("ext4d").write_bytes(b"ELF")
        module_paths.system_dir.joinpath("ld-naos").unlink()
        try:
            run.require_boot_artifacts(module_paths)
        except run.RunError as error:
            assert "ld-naos" in str(error)
        else:
            raise AssertionError("missing ld-naos boot module must reject the boot")
        module_paths.system_dir.joinpath("ld-naos").write_bytes(b"ELF")

        original_subprocess_run = run.subprocess.run
        try:
            run.subprocess.run = lambda *_args, **_kwargs: None
            override = module_paths.build_dir / "opt-in.toml"
            override.write_text("version = 1\n[boot]\nroot_timeout_ms = 4567\n", encoding="utf-8")
            run.prepare_iso(BuildPaths(module_paths.build_dir, override))
            staged = module_paths.iso_dir / "etc/service/boot.toml"
            assert "root_timeout_ms = 4567" in staged.read_text(encoding="utf-8")
            # A second QEMU boot rebuilds the ISO staging directory.
            run.prepare_iso(module_paths)
            assert "root_timeout_ms = 4567" not in staged.read_text(encoding="utf-8")
        finally:
            run.subprocess.run = original_subprocess_run
        for path in ("bin/sys/kernel", "bin/sys/ld-naos", "etc/service/boot.toml", "bin/sys/platformd", "bin/sys/pcied", "bin/sys/vfsd",
                     "bin/sys/ext4d", "bin/drive/virtioblkd"):
            assert module_paths.iso_dir.joinpath(path).is_file(), path
        grub_config = module_paths.iso_dir / "boot" / "grub" / "grub.cfg"
        config_text = grub_config.read_text(encoding="utf-8")
        assert config_text.count("module2 /bin/sys/ld-naos ld-naos\n") == 2
        assert config_text.count("module2 /etc/service/boot.toml configset\n") == 2
        assert "module2 /bin/drive/virtioblkd pdrv-vblk" in config_text
        assert "module2 /bin/sys/ext4d rootfsd" in config_text
        assert "blockd" not in config_text
        assert "rootimage" not in config_text
        assert "module2 /bin/sys/initd initd" not in config_text
        assert "pdrv-edud" not in config_text
        for path in ("bin/initd", "bin/ld-naos", "bin/sys/initd", "bin/sys/rootfsd", "boot/kernel",
                     "bin/busybox", "bin/sh", "boot/user-data", "etc/hostname"):
            assert not module_paths.iso_dir.joinpath(path).exists(), path

        # Test-only EDU is never added to the production module profile.
        module_paths.system_dir.joinpath("edud").write_bytes(b"ELF")
        assert all(name != "edud" for _, name in run.boot_module_sources())
        try:
            run.subprocess.run = lambda *_args, **_kwargs: None
            run.prepare_iso(module_paths, include_edu=True)
        finally:
            run.subprocess.run = original_subprocess_run
        assert module_paths.iso_dir.joinpath("bin/drive/edud").is_file()
        assert "module2 /bin/drive/edud pdrv-edud" in grub_config.read_text()

        # A negative boot may intentionally omit one named early module.
        module_paths.system_dir.joinpath("vfsd").unlink()
        run.require_boot_artifacts(module_paths, ("vfsd",))
        try:
            run.subprocess.run = lambda *_args, **_kwargs: None
            run.prepare_iso(module_paths, ("vfsd",))
        finally:
            run.subprocess.run = original_subprocess_run
        assert not module_paths.iso_dir.joinpath("bin/sys/vfsd").exists()
        grub_config = module_paths.iso_dir / "boot" / "grub" / "grub.cfg"
        assert "module2 /bin/sys/vfsd vfsd" not in grub_config.read_text(encoding="utf-8")

        outside_iso = module_paths.iso_dir.parent / "outside-iso"
        outside_iso.mkdir()
        shutil.rmtree(module_paths.iso_dir)
        module_paths.iso_dir.symlink_to(outside_iso, target_is_directory=True)
        try:
            run.prepare_iso(module_paths)
        except run.RunError:
            pass
        else:
            raise AssertionError("ISO staging must reject a symlinked output directory")
        assert not any(outside_iso.iterdir())
        module_paths.iso_dir.unlink()

        disk_config = (ROOT / "run/iso/boot/grub/grub.cfg").read_text(encoding="utf-8")
        disk_config = run._remove_missing_module_entries(
            disk_config,
            run.boot_module_sources(),
            module_paths.system_dir,
            ("vfsd",),
        )
        assert "module2 /bin/sys/vfsd vfsd" not in disk_config

    # Disk preparation formats only a newly created image, stages the real
    # root tree, and refuses an existing non-FAT volume without changing it.
    with tempfile.TemporaryDirectory() as directory:
        disk_paths = build_paths(pathlib.Path(directory))
        disk_paths.system_dir.mkdir(parents=True, exist_ok=True)
        disk_paths.rootfs_dir.joinpath("etc").mkdir(parents=True, exist_ok=True)
        disk_paths.rootfs_dir.joinpath("etc", "hostname").write_text("naos\n", encoding="utf-8")
        disk_paths.rootfs_dir.joinpath("bin").mkdir(parents=True, exist_ok=True)
        disk_paths.rootfs_dir.joinpath("bin", "consoled").write_bytes(b"stale build artifact")
        disk_paths.rootfs_dir.joinpath("bin", "init").write_bytes(b"user-owned executable")
        disk_paths.rootfs_dir.joinpath("bin", "ld-naos").write_bytes(b"loader command")
        disk_paths.rootfs_dir.joinpath("bin", "naos-smoke-suite").write_bytes(b"enabled smoke")
        for name in ("kernel", "ld-naos", "platformd", "pcied", "virtioblkd", "vfsd", "ext4d"):
            disk_paths.system_dir.joinpath(name).write_bytes(b"ELF")
        disk_paths.system_dir.joinpath("services.toml").write_text("version = 1\n[boot]\n", encoding="utf-8")
        original_disk_functions = {
            name: getattr(run.disk, name)
            for name in ("create", "mkext4", "filesystem_kind", "mount", "ext4_batch", "ensure_directory",
                         "add_file", "add_hardlink", "add_symlink", "remove_file", "install_bios_grub", "umount")
        }
        disk_events = []
        try:
            def fake_create(image):
                pathlib.Path(image).parent.mkdir(parents=True, exist_ok=True)
                pathlib.Path(image).touch()
                disk_events.append("create")

            run.disk.create = fake_create
            run.disk.mkext4 = lambda _image: disk_events.append("mkext4")
            run.disk.filesystem_kind = lambda _image: "ext4"
            run.disk.mount = lambda _image: disk_events.append("mount")
            run.disk.ext4_batch = lambda _image: contextlib.nullcontext()
            run.disk.ensure_directory = lambda _image, guest: disk_events.append(("mkdir", guest))
            run.disk.add_file = lambda _image, _source, guest, **_kwargs: disk_events.append(("add", guest))
            run.disk.add_hardlink = lambda _image, _target, guest, **_kwargs: disk_events.append(("hardlink", guest))
            run.disk.add_symlink = lambda _image, _target, guest, **_kwargs: disk_events.append(("symlink", guest))
            run.disk.remove_file = lambda _image, guest: disk_events.append(("remove", guest))
            run.disk.install_bios_grub = lambda _image, config: disk_events.append(("grub", config.decode()))
            run.disk.umount = lambda _image: disk_events.append("umount")
            run.prepare_disk_image(disk_paths)
            assert disk_events.count("mkext4") == 1
            added = {event[1] for event in disk_events if isinstance(event, tuple) and event[0] == "add"}
            assert "/etc/hostname" in added
            assert "/bin/sys/kernel" in added
            assert "/bin/ld-naos" in added
            assert "/bin/naos-smoke-suite" in added
            assert "/bin/sys/ld-naos" in added
            assert "/etc/service/boot.toml" in added
            assert "/bin/sys/ext4d" in added
            assert "/bin/sys/rootfsd" not in added
            assert "/bin/drive/virtioblkd" in added
            assert "/bin/consoled" not in added
            removed = {event[1] for event in disk_events if isinstance(event, tuple) and event[0] == "remove"}
            assert "/boot/kernel" in removed
            assert "/bin/init" in added
            assert "/bin/init" not in removed
            assert "/bin/naos-smoke-suite" not in removed
            assert "/bin/rust-smoke-suite" in removed and "/bin/virtio-block-smoke" in removed
            assert disk_events.index(("remove", "/bin/consoled")) < disk_events.index(("add", "/etc/hostname"))
            grub = next(event[1] for event in disk_events if isinstance(event, tuple) and event[0] == "grub")
            assert grub.count("module2 /bin/sys/ld-naos ld-naos\n") == 2
            assert "module2 /bin/sys/ext4d rootfsd" in grub
            assert "module2 /bin/drive/virtioblkd pdrv-vblk" in grub
            assert "rootimage" not in grub
        finally:
            for name, function in original_disk_functions.items():
                setattr(run.disk, name, function)

    with tempfile.TemporaryDirectory() as directory:
        disk_paths = build_paths(pathlib.Path(directory))
        disk_paths.image_dir.mkdir(parents=True, exist_ok=True)
        disk_paths.disk_image.touch()
        original_kind = run.disk.filesystem_kind
        original_mkext4 = run.disk.mkext4
        original_mount = run.disk.mount
        try:
            run.disk.filesystem_kind = lambda _image: "exfat"
            run.disk.mkext4 = lambda _image: (_ for _ in ()).throw(AssertionError("existing disk reformatted"))
            run.disk.mount = lambda _image: (_ for _ in ()).throw(AssertionError("unsupported disk mounted"))
            try:
                run.prepare_disk_image(disk_paths)
            except run.RunError as error:
                assert "ext4" in str(error)
            else:
                raise AssertionError("existing exFAT root volume must be refused")
        finally:
            run.disk.filesystem_kind = original_kind
            run.disk.mkext4 = original_mkext4
            run.disk.mount = original_mount

    default = build_qemu_argv(options(), paths)
    assert "-s" in default
    assert "-S" not in default
    assert "-serial" in default
    assert f"file:{paths.serial_log}" in default
    assert str(paths.iso_image) in default
    assert default[default.index("-boot") + 1] == "order=d"
    assert f"file={paths.disk_image},format=raw,if=none,id=naos-root" in default
    assert "virtio-blk-pci,drive=naos-root,id=naos-root-device" in default
    diskless = build_qemu_argv(options(no_system_disk=True), paths)
    assert not any("naos-root" in argument for argument in diskless)
    read_only = build_qemu_argv(options(read_only_system_disk=True), paths)
    assert f"file={paths.disk_image},format=raw,if=none,id=naos-root,readonly=on" in read_only
    assert default[default.index("-machine") + 1] == "q35"
    assert default[default.index("-display") + 1] == "none"
    expected_cpu = "host,migratable=off,+invtsc" if run.kvm_available() else "Haswell-v4,pdpe1gb"
    assert default[default.index("-cpu") + 1] == expected_cpu
    if run.kvm_available():
        assert default[default.index("-accel") + 1] == "kvm"
    else:
        assert "-accel" not in default

    cpu_hotplug = build_qemu_argv(options(max_cpus=3), paths)
    assert cpu_hotplug[cpu_hotplug.index("-smp") + 1] == "2,sockets=1,cores=3,maxcpus=3"
    try:
        build_qemu_argv(options(max_cpus=1), paths)
    except ValueError:
        pass
    else:
        raise AssertionError("maximum CPU count below the boot count must be rejected")

    pcie_machine = build_qemu_argv(options(machine="q35"), paths)
    assert pcie_machine[pcie_machine.index("-machine") + 1] == "q35"
    assert pcie_machine[pcie_machine.index("-display") + 1] == "none"
    assert "intel-iommu" not in pcie_machine

    iommu_machine = build_qemu_argv(options(machine="q35", intel_iommu=True), paths)
    assert iommu_machine[iommu_machine.index("-device") + 1] == "intel-iommu"
    modern = "virtio-blk-pci,drive=naos-root,id=naos-root-device,disable-legacy=on,iommu_platform=on"
    assert modern in iommu_machine
    interrupt_remapping_machine = build_qemu_argv(options(machine="q35", intel_iommu_ir=True), paths)
    assert interrupt_remapping_machine[interrupt_remapping_machine.index("-machine") + 1] == \
        f"q35,kernel-irqchip={'split' if run.kvm_available() else 'off'}"
    assert interrupt_remapping_machine[interrupt_remapping_machine.index("-device") + 1] == \
        "intel-iommu,intremap=on"
    assert modern in interrupt_remapping_machine
    edu_machine = build_qemu_argv(options(machine="q35", qemu_device=["edu"]), paths)
    edu_device_index = edu_machine.index("-device")
    assert edu_machine[edu_device_index:edu_device_index + 2] == ["-device", "edu"]

    traced_machine = build_qemu_argv(
        options(qemu_trace_event=["vtd_ir_remap_msi_req", "vtd_ir_irte_get"]), paths
    )
    trace_options = [
        traced_machine[index + 1]
        for index, argument in enumerate(traced_machine[:-1])
        if argument == "-trace"
    ]
    assert trace_options == [
        "enable=vtd_ir_remap_msi_req",
        "enable=vtd_ir_irte_get",
    ]
    assert paths.qemu_trace_log == paths.build_dir / "qemu-trace.log"
    try:
        build_qemu_argv(options(qemu_trace_event=["vtd_ir_remap_msi_req,file=/tmp/trace"]), paths)
    except ValueError:
        pass
    else:
        raise AssertionError("trace arguments must not allow QEMU option injection")

    with tempfile.TemporaryDirectory() as directory:
        ssdt = pathlib.Path(directory) / "qemu_edu_ssdt.aml"
        ssdt.write_bytes(b"SSDT fixture")
        ssdt_machine = build_qemu_argv(options(machine="q35", acpi_ssdt=[ssdt]), paths)
        ssdt_index = ssdt_machine.index("-acpitable")
        assert ssdt_machine[ssdt_index:ssdt_index + 2] == [
            "-acpitable",
            f"sig=SSDT,file={ssdt.resolve()}",
        ]
    try:
        build_qemu_argv(options(machine="pc", intel_iommu=True))
    except ValueError:
        pass
    else:
        raise AssertionError("Intel IOMMU must require the q35 machine")
    try:
        build_qemu_argv(options(machine="pc", intel_iommu_ir=True))
    except ValueError:
        pass
    else:
        raise AssertionError("Intel IOMMU interrupt remapping must require q35")

    headless_no_debugger = build_qemu_argv(options(no_gdb=True), paths)
    assert "-s" not in headless_no_debugger
    assert "-gdb" not in headless_no_debugger
    assert "-S" not in headless_no_debugger
    try:
        build_qemu_argv(options(no_gdb=True, wait_gdb=True), paths)
    except ValueError:
        pass
    else:
        raise AssertionError("--no-gdb and --wait-gdb must be rejected together")

    waiting = build_qemu_argv(options(wait_gdb=True), paths)
    assert "-S" in waiting
    assert_common_gdb(waiting, 1234)

    explicit_port = build_qemu_argv(options(gdb_port=12345), paths)
    assert "-s" not in explicit_port
    assert_common_gdb(explicit_port, 12345)

    debug = build_qemu_argv(options(qemu_debug=True, no_reboot=True), paths)
    assert "-d" in debug
    assert "int,guest_errors,unimp,cpu_reset" in debug
    assert "-D" in debug
    assert debug[debug.index("-D") + 1] == str(paths.qemu_debug_log)
    assert "-no-reboot" in debug
    # -no-shutdown would park QEMU on a guest power-off, so the harness that
    # ends opt-in smoke runs through ACPI S5 must not add it.
    assert "-no-shutdown" not in debug

    with tempfile.TemporaryDirectory() as directory:
        monitor = pathlib.Path(directory) / "qemu.monitor"
        monitored = build_qemu_argv(options(monitor=str(monitor)), paths)
        assert f"unix:{monitor},server=on,wait=off" in monitored
        assert monitored.count("-monitor") == 1
        assert monitored[monitored.index("-monitor") + 1] == f"unix:{monitor},server=on,wait=off"
        monitor.touch()
        try:
            build_qemu_argv(options(monitor=str(monitor)), paths)
        except FileExistsError:
            pass
        else:
            raise AssertionError("existing monitor socket must be rejected")

    for bad_port in (0, 65536, "not-a-port"):
        try:
            build_qemu_argv(options(gdb_port=bad_port))
        except ValueError:
            pass
        else:
            raise AssertionError(f"invalid GDB port accepted: {bad_port}")

    for iso, uefi in ((True, False), (False, False), (True, True), (False, True)):
        argv = build_qemu_argv(options(iso=iso, uefi=uefi, gdb_port=23456, wait_gdb=True), paths)
        assert_common_gdb(argv, 23456)
        assert "-S" in argv

    original_run_qemu = run.run_qemu
    try:
        run.run_qemu = lambda _args, _paths: QemuResult(124, "", "", True)
        assert run.run_checked_qemu(options(timeout=1), paths) == 124
    finally:
        paths.serial_log.unlink(missing_ok=True)
        run.run_qemu = original_run_qemu

    with tempfile.TemporaryDirectory() as directory:
        temporary_build = pathlib.Path(directory)
        temporary_paths = build_paths(temporary_build)
        temporary_paths.system_dir.mkdir(parents=True, exist_ok=True)
        temporary_paths.rootfs_dir.joinpath("etc").mkdir(parents=True, exist_ok=True)
        target = temporary_paths.rootfs_dir / "etc" / "init.sh"
        target.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
        original_target = target.read_text(encoding="utf-8")
        bin_dir = temporary_paths.rootfs_dir / "bin"
        bin_dir.mkdir(parents=True)
        (bin_dir / "sh").write_text("shell alias\n", encoding="utf-8")
        temporary_paths.disk_image.parent.mkdir(parents=True, exist_ok=True)
        temporary_paths.disk_image.touch()
        script = temporary_build / "init.sh"
        script.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        events = []
        original_prepare_disk_image = run.prepare_disk_image
        original_prepare_iso = run.prepare_iso
        original_checked_qemu = run.run_checked_qemu
        original_filesystem_kind = run.disk.filesystem_kind
        original_entry_exists = run.disk.entry_exists
        original_remove_file = run.disk.remove_file
        removed_disk_files = []
        try:
            staged_manifests = []

            def stage_disk(paths, _allow=()):
                events.append("disk stage")
                staged_manifests.append(paths.init_manifest)

            run.prepare_disk_image = stage_disk
            run.prepare_iso = lambda _paths, _allow=(), **_options: events.append("iso stage")
            run.run_checked_qemu = lambda _args, _paths: events.append("qemu") or 0
            run.disk.filesystem_kind = lambda _image: "fat32"
            run.disk.entry_exists = lambda _image, _path: False
            run.disk.remove_file = lambda _image, path: removed_disk_files.append(path)
            script_options = options(init_script=script, build_dir=str(temporary_build))
            override = temporary_build / "opt-in.toml"
            assert run.run_with_init_script(script_options, BuildPaths(temporary_build, override)) == 0
            assert staged_manifests == [override, None]
            assert events == ["disk stage", "iso stage", "qemu", "disk stage"], events
            assert target.read_text(encoding="utf-8") == original_target
            assert removed_disk_files == [], removed_disk_files
        finally:
            run.prepare_disk_image = original_prepare_disk_image
            run.prepare_iso = original_prepare_iso
            run.run_checked_qemu = original_checked_qemu
            run.disk.filesystem_kind = original_filesystem_kind
            run.disk.entry_exists = original_entry_exists
            run.disk.remove_file = original_remove_file

    # Default Q35 profile exposes a build-local VirtioConsole Unix socket in
    # both headless and graphical modes unless --no-vcon-socket is requested.
    with tempfile.TemporaryDirectory() as directory:
        vcon_paths = build_paths(pathlib.Path(directory))
        original_subprocess_run = run.subprocess.run
        try:
            run.subprocess.run = lambda _cmd, **_kw: None

            headless = options(nographic=True)
            run.prepare_qemu_root_profile(headless, vcon_paths)
            assert (
                f"socket,id=naos-vcon0,path={vcon_paths.vcon_socket},server=on,wait=off"
                in headless.qemu_chardev
            )
            assert "virtconsole,nr=0,name=console0,chardev=naos-vcon0" in headless.qemu_device

            disabled = options(nographic=True, no_vcon_socket=True)
            run.prepare_qemu_root_profile(disabled, vcon_paths)
            assert "null,id=naos-vcon0" in disabled.qemu_chardev

            custom_sock = vcon_paths.build_dir / "custom-vcon.sock"
            graphical = options(nographic=False, vcon_socket=custom_sock)
            run.prepare_qemu_root_profile(graphical, vcon_paths)
            assert "vc,id=naos-vcon0" in graphical.qemu_chardev
            assert (
                f"socket,id=naos-vcon1,path={custom_sock},server=on,wait=off"
                in graphical.qemu_chardev
            )
            assert "virtconsole,nr=2,name=console1,chardev=naos-vcon1" in graphical.qemu_device
        finally:
            run.subprocess.run = original_subprocess_run

    vnc_argv = build_qemu_argv(options(nographic=False, vnc=":0,websocket=5700"), paths)
    assert "-display" in vnc_argv and vnc_argv[vnc_argv.index("-display") + 1] == "none"
    assert "-vnc" in vnc_argv and vnc_argv[vnc_argv.index("-vnc") + 1] == ":0,websocket=5700"
    assert "gtk" not in vnc_argv

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
