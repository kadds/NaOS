//! Well-known service names shared by providers and clients.
//!
//! A service URI is a protocol namespace identifier, not a transport path.
//! Keeping the names here means changing the namespace layout does not require
//! synchronised string edits in every daemon.

/// Root of the service namespace.
pub const SERVICE_ROOT: &str = "naos://service";
/// Prefix accepted by the service-directory locator.
pub const SERVICE_PREFIX: &str = "naos://service/";
/// Root of the machine-wide system namespace.
pub const SYSTEM_ROOT: &str = "naos://system";
/// Prefix accepted by the service-directory locator for machine-wide services.
pub const SYSTEM_PREFIX: &str = "naos://system/";
/// PCI block-device catalog shared by the PCI manager and root filesystem worker.
pub const PCI_BLOCK_DEVICE_CATALOG: &str = "naos://system/pci/block-device-catalog";
/// Kernel-published one-shot executable image consumed by the boot manager.
pub const BOOT_MODULE_ROOTFSD: &str = "naos://service/boot/module/rootfsd";
pub const BOOT_CONFIGSET: &str = "naos://service/boot/module/configset";
pub const BOOT_LAUNCH_CONTROL: &str = "naos://service/boot/launch-control";
/// Kernel-published one-shot prepared block image consumed by blockd.
pub const BOOT_ROOT_IMAGE: &str = "naos://service/boot/root-image";
pub const SYSTEM_STATUS: &str = "naos://service/system/status";
/// Kernel-owned terminal-driver factory.
pub const TERMINAL_DRIVER_FACTORY: &str = "naos://service/terminal/driver";
/// Kernel-owned console frontend capability.
pub const CONSOLE_FRONTEND: &str = "naos://system/console";
/// Kernel-owned PS/2 raw input device capability.
pub const INPUT_PS2: &str = "naos://kernel/input/ps2";
/// Userspace input seat service published by inputd.
pub const INPUT_SEAT: &str = "naos://system/input";
/// Userspace input admin service published by inputd.
pub const INPUT_ADMIN: &str = "naos://system/input/admin";
/// Kernel-owned framebuffer service capability.
pub const FRAMEBUFFER: &str = "naos://service/framebuffer";
/// Kernel-owned stateless read-only kernel log ring capability.
pub const KERNEL_LOG: &str = "naos://kernel/log";
/// Kernel-owned klog write stream capability.
pub const KERNEL_LOG_STREAM: &str = "naos://kernel/log/stream";
/// Kernel-owned null stream capability.
pub const KERNEL_NULL: &str = "naos://kernel/null";
/// Userspace unified logging service published by logd.
pub const SYSTEM_LOG: &str = "naos://system/log";
/// Userspace privileged logging administration service published by logd.
pub const SYSTEM_LOG_ADMIN: &str = "naos://system/log/admin";
/// Prefix for block-device providers.
pub const BLOCK_PREFIX: &str = "naos://service/block";
/// Prefix for filesystem providers.
pub const FS_PREFIX: &str = "naos://service/fs";
/// The in-memory block-device provider's factory endpoint.
pub const BLOCK_RAMDISK: &str = "naos://service/block/ramdiskd";
/// The ordinary VFS namespace endpoint.
pub const FS_VFS: &str = "naos://service/fs/vfs";
/// The VFS administrative endpoint used by mount managers.
pub const FS_VFS_ADMIN: &str = "naos://service/fs/vfs/admin";
pub const MANAGED_SERVICE_LAUNCHER: &str = "naos://service/fs/vfs/managed-launch";
/// The FAT-family filesystem endpoint.
pub const FS_EXFAT: &str = "naos://service/fs/exfat";
/// The ext2/ext3/ext4 filesystem endpoint.
pub const FS_EXT4: &str = "naos://service/fs/ext4";
