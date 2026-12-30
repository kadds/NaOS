#![no_std]
//! Parsing and validation for the single initd service manifest.
//!
//! This crate deliberately contains no kernel handles or runtime policy
//! authority. It validates the declarative graph before vfsd turns it into
//! per-process launch policies.

extern crate alloc;

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub fn sha256(input: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(input);
    let mut output = [0_u8; 32];
    output.copy_from_slice(&digest);
    output
}

/// Lowercase hexadecimal rendering of [`sha256`] for boot audit logs.
pub fn sha256_hex(input: &[u8]) -> [u8; 64] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256(input);
    let mut output = [0_u8; 64];
    for (index, byte) in digest.iter().enumerate() {
        output[index * 2] = HEX[(byte >> 4) as usize];
        output[index * 2 + 1] = HEX[(byte & 0x0f) as usize];
    }
    output
}
pub const PRODUCTION_MANIFEST: &[u8] = include_bytes!("../services.toml");

pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
pub const MAX_SERVICES: usize = 64;
pub const MAX_URI_BYTES: usize = 255;
pub const MAX_GRAPH_EDGES_PER_SERVICE: usize = 128;
pub const MAX_SERVICE_DIRECTORY_GRANTS: usize = 512;
pub const MAX_INITD_OBSERVED_URIS: usize = MAX_SERVICE_DIRECTORY_GRANTS - 2;
pub const MAX_ARGUMENTS: usize = 256;
pub const MAX_ARGUMENT_ENV_BYTES: usize = 64 * 1024;
pub const MAX_SEALED_IMAGES_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigError {
    pub field: String,
    pub message: String,
    pub line: Option<usize>,
    pub column: Option<usize>,
}

impl ConfigError {
    fn field(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
            line: None,
            column: None,
        }
    }

    fn at_source(mut self, source: &str, needle: &str) -> Self {
        if let Some(offset) = source.find(needle) {
            self.line = Some(
                source[..offset]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count()
                    + 1,
            );
            self.column = Some(source[..offset].rsplit('\n').next().map_or(0, str::len) + 1);
        }
        self
    }

    fn at_offset(mut self, source: &str, offset: usize) -> Self {
        let prefix = &source[..offset];
        self.line = Some(prefix.bytes().filter(|byte| *byte == b'\n').count() + 1);
        self.column = Some(prefix.rsplit('\n').next().map_or(0, str::len) + 1);
        self
    }

    fn at_byte_offset(mut self, source: &[u8], offset: usize) -> Self {
        let prefix = &source[..offset.min(source.len())];
        self.line = Some(prefix.iter().filter(|byte| **byte == b'\n').count() + 1);
        self.column = Some(
            prefix
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(prefix.len(), |newline| prefix.len() - newline - 1)
                + 1,
        );
        self
    }

    fn default_location(mut self) -> Self {
        self.line = Some(1);
        self.column = Some(1);
        self
    }

    fn at_field_source(self, source: &str) -> Self {
        let field = self.field.clone();
        if field == "services" {
            for role in ["platformd", "pcied", "rootfsd"] {
                if self.message.contains(role) {
                    let marker = alloc::format!("module = \"{role}\"");
                    if let Some(offset) = source.find(&marker) {
                        return self.at_offset(source, offset);
                    }
                }
            }
        }
        let service_index = field
            .strip_prefix("services[")
            .and_then(|rest| rest.split_once(']')?.0.parse::<usize>().ok());
        let range = service_index
            .and_then(|index| {
                let start = source.match_indices("[[services]]").nth(index)?.0;
                let content_start = start + "[[services]]".len();
                let end = source[content_start..]
                    .find("[[services]]")
                    .map_or(source.len(), |offset| content_start + offset);
                Some((content_start, end))
            })
            .unwrap_or((0, source.len()));
        let segment = field
            .rsplit('.')
            .next()
            .unwrap_or(&field)
            .split('[')
            .next()
            .unwrap_or(&field);
        if !segment.is_empty() {
            let chunk = &source[range.0..range.1];
            for key in [
                alloc::format!("{segment} ="),
                alloc::format!("\"{segment}\" ="),
            ] {
                if let Some(offset) = chunk.find(&key) {
                    return self.at_offset(source, range.0 + offset);
                }
            }
        }
        let fallback = if range.0 == 0 {
            source.find("[[services]]").unwrap_or(0)
        } else {
            range.0 - "[[services]]".len()
        };
        self.at_offset(source, fallback)
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Phase {
    Early,
    System,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublicationKind {
    Listener,
    Resource,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestartPolicy {
    Never,
    OnFailure,
    Always,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StdioSource {
    Eof,
    Null,
    Klog,
    Logd,
    Inherit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RootMode {
    None,
    System,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    #[serde(default)]
    pub externals: Vec<External>,
    #[serde(default)]
    pub boot: Boot,
    #[serde(default)]
    pub session: Option<Session>,
    pub services: Vec<Service>,
    #[serde(skip)]
    source: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Boot {
    pub root_timeout_ms: Option<u32>,
    #[serde(default)]
    pub required_modules: Vec<String>,
    #[serde(default)]
    pub library_modules: Vec<String>,
    #[serde(default)]
    pub namespace: Namespace,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct External {
    pub uri: String,
    pub protocol: String,
    pub kind: PublicationKindValue,
    pub phase: PhaseValue,
    #[serde(default)]
    pub min_revision: Option<u64>,
    #[serde(default)]
    pub max_revision: Option<u64>,
    #[serde(default)]
    pub features: Vec<u8>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub name: String,
    pub phase: PhaseValue,
    pub image: Image,
    #[serde(default)]
    pub allow_process_spawn: bool,
    #[serde(default)]
    pub oom_protect: bool,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub when_present: Vec<String>,
    #[serde(default)]
    pub provides: Vec<Publication>,
    pub ready: Ready,
    #[serde(default)]
    pub restart: Restart,
    #[serde(default)]
    pub stop_grace_ms: Option<u32>,
    #[serde(default)]
    pub stdio: Stdio,
    #[serde(default)]
    pub root: RootModeValue,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub namespace: Namespace,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Image {
    pub module: Option<String>,
    pub path: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub uri: String,
    pub protocol: String,
    #[serde(default)]
    pub kind: PublicationKindValue,
    #[serde(default)]
    pub min_revision: Option<u64>,
    #[serde(default)]
    pub max_revision: Option<u64>,
    #[serde(default)]
    pub features: Vec<u8>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ready {
    pub uris: Vec<String>,
    pub timeout_ms: Option<u32>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Restart {
    #[serde(default)]
    pub policy: RestartPolicyValue,
    pub initial_ms: Option<u32>,
    pub max_ms: Option<u32>,
    pub stable_ms: Option<u32>,
}

impl Default for Restart {
    fn default() -> Self {
        Self {
            policy: RestartPolicyValue::Never,
            initial_ms: None,
            max_ms: None,
            stable_ms: None,
        }
    }
}

fn default_shell_restart() -> Restart {
    Restart {
        policy: RestartPolicyValue::Always,
        ..Restart::default()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShellRestartConfig {
    #[serde(default = "default_shell_policy")]
    policy: RestartPolicyValue,
    initial_ms: Option<u32>,
    max_ms: Option<u32>,
    stable_ms: Option<u32>,
}

fn default_shell_policy() -> RestartPolicyValue {
    RestartPolicyValue::Always
}

fn deserialize_shell_restart<'de, D>(deserializer: D) -> Result<Restart, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let config = ShellRestartConfig::deserialize(deserializer)?;
    Ok(Restart {
        policy: config.policy,
        initial_ms: config.initial_ms,
        max_ms: config.max_ms,
        stable_ms: config.stable_ms,
    })
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Stdio {
    pub stdin: Option<StdinValue>,
    pub stdout: Option<OutputValue>,
    pub stderr: Option<OutputValue>,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Namespace {
    #[serde(default)]
    pub resolve: Vec<Grant>,
    #[serde(default)]
    pub connect: Vec<Grant>,
    #[serde(default)]
    pub observe: Vec<Grant>,
    #[serde(default)]
    pub listen: Vec<Grant>,
    #[serde(default)]
    pub derive_views: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub uri: String,
    pub protocol: String,
    #[serde(default)]
    pub rights: Vec<String>,
    #[serde(default)]
    pub meta_rights: Vec<MetaRightValue>,
    pub min_revision: Option<u64>,
    pub max_revision: Option<u64>,
    #[serde(default)]
    pub features: Vec<u8>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Session {
    pub terminal_uri: String,
    pub frontend_uri: Option<String>,
    pub frontend_wait_ms: Option<u32>,
    pub shell: Shell,
    #[serde(default)]
    pub hook: Hook,
    #[serde(default)]
    pub namespace: Namespace,
    #[serde(default)]
    pub hook_namespace: Namespace,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shell {
    pub path: String,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(
        default = "default_shell_restart",
        deserialize_with = "deserialize_shell_restart"
    )]
    pub restart: Restart,
    pub stop_grace_ms: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    pub timeout_ms: Option<u32>,
    pub stop_grace_ms: Option<u32>,
}

#[derive(Clone, Copy, Debug, Deserialize, Default, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum PublicationKindValue {
    #[default]
    Listener,
    Resource,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PhaseValue {
    Early,
    System,
}

#[derive(Clone, Copy, Debug, Deserialize, Default, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicyValue {
    #[default]
    Never,
    OnFailure,
    Always,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StdinValue {
    Eof,
    Inherit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputValue {
    Null,
    Klog,
    Logd,
    Inherit,
}

#[derive(Clone, Copy, Debug, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RootModeValue {
    #[default]
    None,
    System,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "lowercase")]
pub enum MetaRightValue {
    Wait,
    Inspect,
    Duplicate,
    Transfer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProtocolInfo {
    pub uuid: [u8; 16],
    pub revision: u64,
    pub features: u64,
}

pub trait ProtocolCatalog {
    fn protocol(&self, name: &str) -> Option<ProtocolInfo>;
    fn has_right(&self, protocol: &str, right: &str) -> bool;
}

/// Descriptor catalog for protocols used by the production boot graph.
/// Keep UUIDs and revisions aligned with their system IDL declarations.
pub struct SystemProtocolCatalog;

impl ProtocolCatalog for SystemProtocolCatalog {
    fn protocol(&self, name: &str) -> Option<ProtocolInfo> {
        let (uuid, revision, features) = match name {
            "FirmwareRoot" => (
                naos_idl::firmware_root::PROTOCOL_UUID,
                naos_idl::firmware_root::PROTOCOL_REVISION,
                naos_idl::firmware_root::PROTOCOL_FEATURES,
            ),
            "AcpiFixedHardware" => (
                naos_idl::acpi_fixed_hardware::PROTOCOL_UUID,
                naos_idl::acpi_fixed_hardware::PROTOCOL_REVISION,
                naos_idl::acpi_fixed_hardware::PROTOCOL_FEATURES,
            ),
            "AcpiResourceAuthority" => (
                naos_idl::acpi_resource_authority::PROTOCOL_UUID,
                naos_idl::acpi_resource_authority::PROTOCOL_REVISION,
                naos_idl::acpi_resource_authority::PROTOCOL_FEATURES,
            ),
            "PciDiscoveryFabric" => (
                naos_idl::pci_discovery_fabric::PROTOCOL_UUID,
                naos_idl::pci_discovery_fabric::PROTOCOL_REVISION,
                naos_idl::pci_discovery_fabric::PROTOCOL_FEATURES,
            ),
            "Vfs" => (
                naos_idl::vfs::PROTOCOL_UUID,
                naos_idl::vfs::PROTOCOL_REVISION,
                naos_idl::vfs::PROTOCOL_FEATURES,
            ),
            "Directory" => (
                naos_idl::directory::PROTOCOL_UUID,
                naos_idl::directory::PROTOCOL_REVISION,
                naos_idl::directory::PROTOCOL_FEATURES,
            ),
            "SystemStatus" => (
                naos_idl::system_status::PROTOCOL_UUID,
                naos_idl::system_status::PROTOCOL_REVISION,
                naos_idl::system_status::PROTOCOL_FEATURES,
            ),
            "ProcessObservation" => (
                naos_idl::process_observation::PROTOCOL_UUID,
                naos_idl::process_observation::PROTOCOL_REVISION,
                naos_idl::process_observation::PROTOCOL_FEATURES,
            ),
            "SystemInfo" => (
                naos_idl::system_info::PROTOCOL_UUID,
                naos_idl::system_info::PROTOCOL_REVISION,
                naos_idl::system_info::PROTOCOL_FEATURES,
            ),
            "TerminalDriverFactory" => (
                naos_idl::terminal_driver_factory::PROTOCOL_UUID,
                naos_idl::terminal_driver_factory::PROTOCOL_REVISION,
                naos_idl::terminal_driver_factory::PROTOCOL_FEATURES,
            ),
            "InputDevice" => (
                naos_idl::input_device::PROTOCOL_UUID,
                naos_idl::input_device::PROTOCOL_REVISION,
                naos_idl::input_device::PROTOCOL_FEATURES,
            ),
            "InputSeat" => (
                naos_idl::input_seat::PROTOCOL_UUID,
                naos_idl::input_seat::PROTOCOL_REVISION,
                naos_idl::input_seat::PROTOCOL_FEATURES,
            ),
            "InputSession" => (
                naos_idl::input_session::PROTOCOL_UUID,
                naos_idl::input_session::PROTOCOL_REVISION,
                naos_idl::input_session::PROTOCOL_FEATURES,
            ),
            "InputAdmin" => (
                naos_idl::input_admin::PROTOCOL_UUID,
                naos_idl::input_admin::PROTOCOL_REVISION,
                naos_idl::input_admin::PROTOCOL_FEATURES,
            ),
            "Framebuffer" => (
                naos_idl::framebuffer::PROTOCOL_UUID,
                naos_idl::framebuffer::PROTOCOL_REVISION,
                naos_idl::framebuffer::PROTOCOL_FEATURES,
            ),
            "DisplayDevice" => (
                naos_idl::display_device::PROTOCOL_UUID,
                naos_idl::display_device::PROTOCOL_REVISION,
                naos_idl::display_device::PROTOCOL_FEATURES,
            ),
            "DisplayCompositor" => (
                naos_idl::display_compositor::PROTOCOL_UUID,
                naos_idl::display_compositor::PROTOCOL_REVISION,
                naos_idl::display_compositor::PROTOCOL_FEATURES,
            ),
            "DisplaySurface" => (
                naos_idl::display_surface::PROTOCOL_UUID,
                naos_idl::display_surface::PROTOCOL_REVISION,
                naos_idl::display_surface::PROTOCOL_FEATURES,
            ),
            "PlatformPciTopology" => (
                naos_idl::platform_pci_topology::PROTOCOL_UUID,
                naos_idl::platform_pci_topology::PROTOCOL_REVISION,
                naos_idl::platform_pci_topology::PROTOCOL_FEATURES,
            ),
            "PlatformPowerControl" => (
                naos_idl::platform_power_control::PROTOCOL_UUID,
                naos_idl::platform_power_control::PROTOCOL_REVISION,
                naos_idl::platform_power_control::PROTOCOL_FEATURES,
            ),
            "VirtioDeviceAccess" => (
                naos_idl::virtio_device_access::PROTOCOL_UUID,
                naos_idl::virtio_device_access::PROTOCOL_REVISION,
                naos_idl::virtio_device_access::PROTOCOL_FEATURES,
            ),
            "Stream" => (
                naos_idl::stream::PROTOCOL_UUID,
                naos_idl::stream::PROTOCOL_REVISION,
                naos_idl::stream::PROTOCOL_FEATURES,
            ),
            "VirtioConsole" => (
                naos_idl::virtio_console::PROTOCOL_UUID,
                naos_idl::virtio_console::PROTOCOL_REVISION,
                naos_idl::virtio_console::PROTOCOL_FEATURES,
            ),
            "PciBlockDeviceCatalog" => (
                naos_idl::pci_block_device_catalog::PROTOCOL_UUID,
                naos_idl::pci_block_device_catalog::PROTOCOL_REVISION,
                naos_idl::pci_block_device_catalog::PROTOCOL_FEATURES,
            ),
            "TerminalManager" => (
                naos_idl::terminal_manager::PROTOCOL_UUID,
                naos_idl::terminal_manager::PROTOCOL_REVISION,
                naos_idl::terminal_manager::PROTOCOL_FEATURES,
            ),
            "BootLaunchControl" => (
                naos_idl::boot_launch_control::PROTOCOL_UUID,
                naos_idl::boot_launch_control::PROTOCOL_REVISION,
                naos_idl::boot_launch_control::PROTOCOL_FEATURES,
            ),
            "ConsoleFrontend" => (
                naos_idl::console_frontend::PROTOCOL_UUID,
                naos_idl::console_frontend::PROTOCOL_REVISION,
                naos_idl::console_frontend::PROTOCOL_FEATURES,
            ),
            "MemoryObject" => (
                naos_idl::memory_object::PROTOCOL_UUID,
                naos_idl::memory_object::PROTOCOL_REVISION,
                naos_idl::memory_object::PROTOCOL_FEATURES,
            ),
            "ManagedServiceLauncher" => (
                naos_idl::managed_service_launcher::PROTOCOL_UUID,
                naos_idl::managed_service_launcher::PROTOCOL_REVISION,
                naos_idl::managed_service_launcher::PROTOCOL_FEATURES,
            ),
            "EntropySource" => (
                naos_idl::entropy_source::PROTOCOL_UUID,
                naos_idl::entropy_source::PROTOCOL_REVISION,
                naos_idl::entropy_source::PROTOCOL_FEATURES,
            ),
            "PseudoDevice" => (
                naos_idl::pseudo_device::PROTOCOL_UUID,
                naos_idl::pseudo_device::PROTOCOL_REVISION,
                naos_idl::pseudo_device::PROTOCOL_FEATURES,
            ),
            "RtcClock" => (
                naos_idl::rtc_clock::PROTOCOL_UUID,
                naos_idl::rtc_clock::PROTOCOL_REVISION,
                naos_idl::rtc_clock::PROTOCOL_FEATURES,
            ),
            "SharedMemoryManager" => (
                naos_idl::shared_memory_manager::PROTOCOL_UUID,
                naos_idl::shared_memory_manager::PROTOCOL_REVISION,
                naos_idl::shared_memory_manager::PROTOCOL_FEATURES,
            ),
            "UserDirectory" => (
                naos_idl::user_directory::PROTOCOL_UUID,
                naos_idl::user_directory::PROTOCOL_REVISION,
                naos_idl::user_directory::PROTOCOL_FEATURES,
            ),
            "AuthService" => (
                naos_idl::auth_service::PROTOCOL_UUID,
                naos_idl::auth_service::PROTOCOL_REVISION,
                naos_idl::auth_service::PROTOCOL_FEATURES,
            ),
            "AuthAdmin" => (
                naos_idl::auth_admin::PROTOCOL_UUID,
                naos_idl::auth_admin::PROTOCOL_REVISION,
                naos_idl::auth_admin::PROTOCOL_FEATURES,
            ),
            "KernelLog" => (
                naos_idl::kernel_log::PROTOCOL_UUID,
                naos_idl::kernel_log::PROTOCOL_REVISION,
                naos_idl::kernel_log::PROTOCOL_FEATURES,
            ),
            "LogService" => (
                naos_idl::log_service::PROTOCOL_UUID,
                naos_idl::log_service::PROTOCOL_REVISION,
                naos_idl::log_service::PROTOCOL_FEATURES,
            ),
            "LogAdmin" => (
                naos_idl::log_admin::PROTOCOL_UUID,
                naos_idl::log_admin::PROTOCOL_REVISION,
                naos_idl::log_admin::PROTOCOL_FEATURES,
            ),
            "UnixSocketManager" => (
                naos_idl::unix_socket_manager::PROTOCOL_UUID,
                naos_idl::unix_socket_manager::PROTOCOL_REVISION,
                naos_idl::unix_socket_manager::PROTOCOL_FEATURES,
            ),
            "UnixSocketListener" => (
                naos_idl::unix_socket_listener::PROTOCOL_UUID,
                naos_idl::unix_socket_listener::PROTOCOL_REVISION,
                naos_idl::unix_socket_listener::PROTOCOL_FEATURES,
            ),
            "FifoManager" => (
                naos_idl::fifo_manager::PROTOCOL_UUID,
                naos_idl::fifo_manager::PROTOCOL_REVISION,
                naos_idl::fifo_manager::PROTOCOL_FEATURES,
            ),
            "NetStack" => (
                naos_idl::net_stack::PROTOCOL_UUID,
                naos_idl::net_stack::PROTOCOL_REVISION,
                naos_idl::net_stack::PROTOCOL_FEATURES,
            ),
            "TcpListener" => (
                naos_idl::tcp_listener::PROTOCOL_UUID,
                naos_idl::tcp_listener::PROTOCOL_REVISION,
                naos_idl::tcp_listener::PROTOCOL_FEATURES,
            ),
            "TcpStream" => (
                naos_idl::tcp_stream::PROTOCOL_UUID,
                naos_idl::tcp_stream::PROTOCOL_REVISION,
                naos_idl::tcp_stream::PROTOCOL_FEATURES,
            ),
            "UdpSocket" => (
                naos_idl::udp_socket::PROTOCOL_UUID,
                naos_idl::udp_socket::PROTOCOL_REVISION,
                naos_idl::udp_socket::PROTOCOL_FEATURES,
            ),
            "NetAdmin" => (
                naos_idl::net_admin::PROTOCOL_UUID,
                naos_idl::net_admin::PROTOCOL_REVISION,
                naos_idl::net_admin::PROTOCOL_FEATURES,
            ),
            "NetFirewall" => (
                naos_idl::net_firewall::PROTOCOL_UUID,
                naos_idl::net_firewall::PROTOCOL_REVISION,
                naos_idl::net_firewall::PROTOCOL_FEATURES,
            ),
            _ => return None,
        };
        Some(ProtocolInfo {
            uuid,
            revision,
            features,
        })
    }

    fn has_right(&self, protocol: &str, right: &str) -> bool {
        right == "invoke"
            || match protocol {
                "SystemStatus" => matches!(
                    right,
                    "system_status_inspect"
                    | "system_status_process_list"
                    | "system_status_process_control"
                ),
                "SystemInfo" => matches!(right, "system_info_inspect" | "system_info_publish"),
                "Framebuffer" => right == "display_writer",
                "TerminalManager" => right == "terminal_console_master",
                "Vfs" => matches!(right, "vfs_mount" | "vfs_inspect"),
                "PciBlockDeviceCatalog" => {
                    right == "pci_block_catalog_list" || right == "pci_block_catalog_open"
                }
                "MemoryObject" => matches!(
                    right,
                    "memory_object_read" | "memory_object_map" | "memory_object_info"
                ),
                "RtcClock" => right == "rtc_admin",
                "InputSeat" => right == "input_monitor",
                "InputAdmin" => right == "input_admin",
                _ => false,
            }
    }
}

#[derive(Clone, Debug)]
pub struct ValidatedManifest {
    pub manifest: Manifest,
    /// Service indices in a stable topological order, with early services first.
    pub startup_order: Vec<usize>,
    /// Exact URI to the service or external that owns it.
    pub providers: BTreeMap<String, Provider>,
    /// Effective bounded values after applying documented defaults.
    pub root_timeout_ms: u32,
    pub sealed_image_budget: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Provider {
    External(usize),
    Service(usize),
}

impl Manifest {
    pub fn parse(bytes: &[u8]) -> Result<Self, ConfigError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(
                ConfigError::field("manifest", "exceeds the 64 KiB input limit")
                    .at_byte_offset(bytes, 0),
            );
        }
        let source = core::str::from_utf8(bytes).map_err(|error| {
            ConfigError::field(
                "manifest",
                format!("invalid UTF-8 at byte {}", error.valid_up_to()),
            )
            .at_byte_offset(bytes, error.valid_up_to())
        })?;
        if let Some(offset) = bytes.iter().position(|byte| *byte == 0) {
            return Err(ConfigError::field("manifest", "NUL bytes are forbidden")
                .at_byte_offset(bytes, offset));
        }
        let mut manifest: Self = toml::from_str(source).map_err(|error| {
            let span = error.span();
            let (line, column) = span.map_or((Some(1), Some(1)), |range| {
                let prefix = &source[..range.start];
                (
                    Some(prefix.bytes().filter(|byte| *byte == b'\n').count() + 1),
                    Some(prefix.rsplit('\n').next().map_or(0, str::len) + 1),
                )
            });
            ConfigError {
                field: "manifest".into(),
                message: error.to_string(),
                line,
                column,
            }
        })?;
        manifest.source = Some(source.to_string());
        Ok(manifest)
    }

    pub fn validate<C: ProtocolCatalog>(
        &self,
        catalog: &C,
    ) -> Result<ValidatedManifest, ConfigError> {
        validate(self, catalog).map_err(|error| {
            if error.line.is_some() {
                return error;
            }
            self.source
                .as_deref()
                .map_or(error.clone().default_location(), |source| {
                    error.at_field_source(source)
                })
        })
    }
}

fn validate<C: ProtocolCatalog>(
    manifest: &Manifest,
    catalog: &C,
) -> Result<ValidatedManifest, ConfigError> {
    if manifest.version != 1 {
        return Err(ConfigError::field("version", "only version 1 is supported"));
    }
    if manifest.services.is_empty() || manifest.services.len() > MAX_SERVICES {
        return Err(ConfigError::field(
            "services",
            "must contain between 1 and 64 services",
        ));
    }

    for (index, service) in manifest.services.iter().enumerate() {
        if service.phase.is_early()
            && service
                .image
                .module
                .as_deref()
                .is_some_and(|module| !matches!(module, "platformd" | "pcied" | "rootfsd"))
        {
            return Err(ConfigError::field(
                format!("services[{index}].image.module"),
                "unknown early module role",
            ));
        }
    }

    for role in ["platformd", "pcied", "rootfsd"] {
        let count = manifest
            .services
            .iter()
            .filter(|service| {
                service.phase.is_early() && service.image.module.as_deref() == Some(role)
            })
            .count();
        if count != 1 {
            return Err(ConfigError::field(
                "services",
                format!("expected one early {role} module, found {count}"),
            ));
        }
    }

    let mut providers = BTreeMap::new();
    for (index, external) in manifest.externals.iter().enumerate() {
        validate_uri(&external.uri, &format!("externals[{index}].uri"))?;
        if external.protocol == "MemoryObject"
            && !matches!(external.kind, PublicationKindValue::Resource)
        {
            return Err(ConfigError::field(
                format!("externals[{index}].kind"),
                "MemoryObject publications must use kind = resource",
            ));
        }
        validate_protocol(
            catalog,
            &external.protocol,
            external.min_revision,
            external.max_revision,
            &external.features,
            &format!("externals[{index}]"),
        )?;
        if providers
            .insert(external.uri.clone(), Provider::External(index))
            .is_some()
        {
            return Err(ConfigError::field(
                format!("externals[{index}].uri"),
                "duplicate provider URI",
            ));
        }
    }

    let mut names = BTreeMap::new();
    let mut service_phases = Vec::with_capacity(manifest.services.len());
    for (index, service) in manifest.services.iter().enumerate() {
        validate_name(&service.name).map_err(|mut error| {
            error.field = format!("services[{index}].name");
            error
        })?;
        if names.insert(service.name.as_str(), index).is_some() {
            return Err(ConfigError::field(
                format!("services[{index}].name"),
                "duplicate service name",
            ));
        }
        for (publication_index, publication) in service.provides.iter().enumerate() {
            if providers
                .insert(publication.uri.clone(), Provider::Service(index))
                .is_some()
            {
                return Err(ConfigError::field(
                    format!("services[{index}].provides[{publication_index}].uri"),
                    "URI has more than one provider",
                ));
            }
        }
        let phase = match service.phase {
            PhaseValue::Early => Phase::Early,
            PhaseValue::System => Phase::System,
        };
        service_phases.push(phase);
    }
    for index in 0..manifest.services.len() {
        validate_service(manifest, index, catalog, &providers)?;
    }

    validate_externals(manifest, catalog)?;
    validate_boot_namespace(manifest, catalog, &providers)?;
    let startup_order = validate_graph(manifest, &providers, &service_phases)?;
    if let Some(session) = &manifest.session {
        validate_session(manifest, session, catalog, &providers)?;
    }
    validate_grant_limits(manifest)?;
    let root_timeout_ms = manifest.boot.root_timeout_ms.unwrap_or(30_000);
    if root_timeout_ms == 0 {
        return Err(ConfigError::field(
            "boot.root_timeout_ms",
            "must be positive",
        ));
    }
    let mut modules = BTreeSet::new();
    for (index, module) in manifest.boot.required_modules.iter().enumerate() {
        if !valid_token(module) || !modules.insert(module.as_str()) {
            return Err(ConfigError::field(
                format!("boot.required_modules[{index}]"),
                "invalid or repeated module token",
            ));
        }
    }
    for (index, module) in manifest.boot.library_modules.iter().enumerate() {
        if module.len() > 15 || !valid_token(module) || !modules.insert(module.as_str()) {
            return Err(ConfigError::field(
                format!("boot.library_modules[{index}]"),
                "invalid or repeated boot library token",
            ));
        }
    }
    Ok(ValidatedManifest {
        manifest: manifest.clone(),
        startup_order,
        providers,
        root_timeout_ms,
        sealed_image_budget: MAX_SEALED_IMAGES_BYTES,
    })
}

fn validate_grant_limits(manifest: &Manifest) -> Result<(), ConfigError> {
    let mut observed = BTreeSet::new();
    for (index, service) in manifest.services.iter().enumerate() {
        if !matches!(service.phase, PhaseValue::System) {
            continue;
        }
        observed.extend(service.requires.iter().map(String::as_str));
        observed.extend(service.ready.uris.iter().map(String::as_str));
        observed.extend(service.when_present.iter().map(String::as_str));
        let count = namespace_grant_count(&service.namespace, None)
            + service.provides.len()
            + manifest.boot.library_modules.len();
        if count > MAX_SERVICE_DIRECTORY_GRANTS {
            return Err(ConfigError::field(
                format!("services[{index}].namespace"),
                "service namespace and publication grants exceed the 512 entry limit",
            ));
        }
    }
    if let Some(session) = &manifest.session {
        observed.insert(session.terminal_uri.as_str());
        observed.extend(session.frontend_uri.as_deref());
        let shell_count =
            namespace_grant_count(&session.namespace, None) + manifest.boot.library_modules.len();
        if shell_count > MAX_SERVICE_DIRECTORY_GRANTS {
            return Err(ConfigError::field(
                "session.namespace",
                "session namespace grants exceed the 512 entry limit",
            ));
        }
        let hook_count = namespace_grant_count(&session.namespace, Some(&session.hook_namespace))
            + manifest.boot.library_modules.len();
        if hook_count > MAX_SERVICE_DIRECTORY_GRANTS {
            return Err(ConfigError::field(
                "session.hook_namespace",
                "merged hook namespace grants exceed the 512 entry limit",
            ));
        }
    }
    if observed.len() > MAX_INITD_OBSERVED_URIS {
        return Err(ConfigError::field(
            "services",
            "publication observations plus two built-in grants exceed the 512 entry limit",
        ));
    }
    Ok(())
}

fn namespace_grant_count(primary: &Namespace, additional: Option<&Namespace>) -> usize {
    let mut grants = BTreeSet::new();
    for namespace in [Some(primary), additional].into_iter().flatten() {
        grants.extend(
            namespace
                .resolve
                .iter()
                .map(|grant| (0_u8, grant.uri.as_str())),
        );
        grants.extend(
            namespace
                .connect
                .iter()
                .map(|grant| (1_u8, grant.uri.as_str())),
        );
    }
    grants.len()
}

fn validate_service<C: ProtocolCatalog>(
    manifest: &Manifest,
    index: usize,
    catalog: &C,
    providers: &BTreeMap<String, Provider>,
) -> Result<(), ConfigError> {
    let service = &manifest.services[index];
    let prefix = format!("services[{index}]");
    let early = service.phase.is_early();
    match (&service.image.module, &service.image.path, early) {
        (Some(module), None, true) if valid_token(module) => {}
        (None, Some(path), false) => validate_path(path, &format!("{prefix}.image.path"))?,
        _ => {
            return Err(ConfigError::field(
                format!("{prefix}.image"),
                "early services need one module and system services need one path",
            ));
        }
    }
    if !valid_name(&service.name) {
        return Err(ConfigError::field(
            format!("{prefix}.name"),
            "invalid service name",
        ));
    }
    let edge_count = service.requires.len() + service.when_present.len();
    if edge_count > MAX_GRAPH_EDGES_PER_SERVICE {
        return Err(ConfigError::field(
            format!("{prefix}.requires"),
            "dependency and condition limit is 128",
        ));
    }
    if early && !service.when_present.is_empty() {
        return Err(ConfigError::field(
            &prefix,
            "early services require mandatory dependencies",
        ));
    }
    if service.allow_process_spawn && !early && service.name != "gettyd" && service.name != "authd" {
        return Err(ConfigError::field(
            format!("{prefix}.allow_process_spawn"),
            "only early services, gettyd, and authd may enable process_spawn",
        ));
    }
    if !service.namespace.observe.is_empty() || !service.namespace.listen.is_empty() {
        return Err(ConfigError::field(
            format!("{prefix}.namespace"),
            "service namespace supports resolve and connect grants only",
        ));
    }
    if !early && service.namespace.derive_views && service.name != "authd" {
        return Err(ConfigError::field(
            format!("{prefix}.namespace.derive_views"),
            "only early services and authd may derive ServiceDirectory views",
        ));
    }
    let mut unique = BTreeSet::new();
    for (array_name, uris) in [
        ("requires", &service.requires),
        ("when_present", &service.when_present),
    ] {
        for (uri_index, uri) in uris.iter().enumerate() {
            validate_uri(uri, &format!("{prefix}.{array_name}[{uri_index}]"))?;
            if !unique.insert(uri) {
                return Err(ConfigError::field(
                    format!("{prefix}.{array_name}[{uri_index}]"),
                    "duplicate URI",
                ));
            }
        }
    }
    // A subsystem bridge such as gettyd may expose no protocol of its own.
    // Such a service must also have no readiness URI; initd marks it ready
    // as soon as it starts.
    let silent_service = service.provides.is_empty() && service.ready.uris.is_empty();
    if service.provides.is_empty() && !silent_service {
        return Err(ConfigError::field(
            format!("{prefix}.provides"),
            "must declare at least one publication",
        ));
    }
    let mut provided = BTreeMap::new();
    for (publication_index, publication) in service.provides.iter().enumerate() {
        let field = format!("{prefix}.provides[{publication_index}]");
        validate_uri(&publication.uri, &format!("{field}.uri"))?;
        if publication.protocol == "MemoryObject"
            && !matches!(publication.kind, PublicationKindValue::Resource)
        {
            return Err(ConfigError::field(
                format!("{field}.kind"),
                "MemoryObject publications must use kind = resource",
            ));
        }
        validate_protocol(
            catalog,
            &publication.protocol,
            publication.min_revision,
            publication.max_revision,
            &publication.features,
            &field,
        )?;
        provided.insert(
            publication.uri.as_str(),
            (publication.kind, publication.protocol.as_str()),
        );
    }
    if service.ready.uris.is_empty() && !silent_service {
        return Err(ConfigError::field(
            format!("{prefix}.ready.uris"),
            "ready set must not be empty",
        ));
    }
    let mut ready = BTreeSet::new();
    for (ready_index, uri) in service.ready.uris.iter().enumerate() {
        validate_uri(uri, &format!("{prefix}.ready.uris[{ready_index}]"))?;
        if !ready.insert(uri) {
            return Err(ConfigError::field(
                format!("{prefix}.ready.uris[{ready_index}]"),
                "duplicate ready URI",
            ));
        }
        match provided.get(uri.as_str()) {
            Some((PublicationKindValue::Listener, _)) => {}
            Some((PublicationKindValue::Resource, "MemoryObject")) => {}
            Some((PublicationKindValue::Resource, _)) => {
                return Err(ConfigError::field(
                    format!("{prefix}.ready.uris[{ready_index}]"),
                    "one-use resources cannot be readiness signals",
                ));
            }
            None => {
                return Err(ConfigError::field(
                    format!("{prefix}.ready.uris[{ready_index}]"),
                    "readiness URI must be declared in provides",
                ));
            }
        }
    }
    validate_timeout(
        service.ready.timeout_ms,
        &format!("{prefix}.ready.timeout_ms"),
    )?;
    validate_restart(&service.restart, early, &prefix)?;
    validate_timeout(service.stop_grace_ms, &format!("{prefix}.stop_grace_ms"))?;
    if early && matches!(service.root, RootModeValue::System) {
        return Err(ConfigError::field(
            format!("{prefix}.root"),
            "system root is only valid after root commit",
        ));
    }
    let argv0 = service
        .image
        .path
        .as_deref()
        .or(service.image.module.as_deref());
    validate_arguments(&service.args, &service.env, &prefix, argv0)?;
    validate_namespace(manifest, &service.namespace, catalog, &providers, &prefix)?;
    Ok(())
}

fn validate_externals<C: ProtocolCatalog>(
    manifest: &Manifest,
    catalog: &C,
) -> Result<(), ConfigError> {
    for (index, external) in manifest.externals.iter().enumerate() {
        validate_protocol(
            catalog,
            &external.protocol,
            external.min_revision,
            external.max_revision,
            &external.features,
            &format!("externals[{index}]"),
        )?;
    }
    Ok(())
}

fn validate_namespace<C: ProtocolCatalog>(
    manifest: &Manifest,
    namespace: &Namespace,
    catalog: &C,
    providers: &BTreeMap<String, Provider>,
    prefix: &str,
) -> Result<(), ConfigError> {
    for (operation, grants, expected_kind) in [
        (
            "resolve",
            &namespace.resolve,
            PublicationKindValue::Resource,
        ),
        (
            "connect",
            &namespace.connect,
            PublicationKindValue::Listener,
        ),
    ] {
        let mut unique = BTreeSet::new();
        for (index, grant) in grants.iter().enumerate() {
            let field = format!("{prefix}.namespace.{operation}[{index}]");
            validate_uri(&grant.uri, &format!("{field}.uri"))?;
            let Some(provider) = providers.get(&grant.uri) else {
                return Err(ConfigError::field(
                    format!("{field}.uri"),
                    "authorization URI has no declared provider",
                ));
            };
            let (provider_protocol, provider_kind) =
                provider_protocol(manifest, *provider, &grant.uri);
            if provider_protocol != grant.protocol {
                return Err(ConfigError::field(
                    format!("{field}.protocol"),
                    "protocol does not match the URI provider",
                ));
            }
            if provider_kind != expected_kind {
                return Err(ConfigError::field(
                    format!("{field}.uri"),
                    "operation does not match the provider kind",
                ));
            }
            validate_protocol(
                catalog,
                &grant.protocol,
                grant.min_revision,
                grant.max_revision,
                &grant.features,
                &field,
            )?;
            if !unique.insert(grant.uri.as_str()) {
                return Err(ConfigError::field(
                    format!("{field}.uri"),
                    "duplicate URI in operation",
                ));
            }
            for (right_index, right) in grant.rights.iter().enumerate() {
                if !catalog.has_right(&grant.protocol, right) {
                    return Err(ConfigError::field(
                        format!("{field}.rights[{right_index}]"),
                        "unknown protocol right",
                    ));
                }
            }
            if grant.rights.iter().collect::<BTreeSet<_>>().len() != grant.rights.len() {
                return Err(ConfigError::field(
                    format!("{field}.rights"),
                    "duplicate protocol right",
                ));
            }
            if grant.meta_rights.iter().collect::<BTreeSet<_>>().len() != grant.meta_rights.len() {
                return Err(ConfigError::field(
                    format!("{field}.meta_rights"),
                    "duplicate metadata right",
                ));
            }
        }
    }
    Ok(())
}

fn validate_boot_namespace<C: ProtocolCatalog>(
    manifest: &Manifest,
    catalog: &C,
    providers: &BTreeMap<String, Provider>,
) -> Result<(), ConfigError> {
    let namespace = &manifest.boot.namespace;
    for (operation, grants, expected_kind) in [
        (
            "resolve",
            &namespace.resolve,
            Some(PublicationKindValue::Resource),
        ),
        (
            "connect",
            &namespace.connect,
            Some(PublicationKindValue::Listener),
        ),
        ("observe", &namespace.observe, None),
    ] {
        let mut unique = BTreeSet::new();
        for (index, grant) in grants.iter().enumerate() {
            let field = format!("boot.namespace.{operation}[{index}]");
            validate_uri(&grant.uri, &format!("{field}.uri"))?;
            let Some(provider) = providers.get(&grant.uri).copied() else {
                return Err(ConfigError::field(
                    format!("{field}.uri"),
                    "authorization URI has no declared provider",
                ));
            };
            let (provider_protocol, provider_kind) =
                provider_protocol(manifest, provider, &grant.uri);
            if provider_protocol != grant.protocol {
                return Err(ConfigError::field(
                    format!("{field}.protocol"),
                    "protocol does not match the URI provider",
                ));
            }
            if expected_kind.is_some_and(|expected| provider_kind != expected) {
                return Err(ConfigError::field(
                    format!("{field}.uri"),
                    "operation does not match the provider kind",
                ));
            }
            validate_protocol(
                catalog,
                &grant.protocol,
                grant.min_revision,
                grant.max_revision,
                &grant.features,
                &field,
            )?;
            if !unique.insert(grant.uri.as_str()) {
                return Err(ConfigError::field(
                    format!("{field}.uri"),
                    "duplicate URI in operation",
                ));
            }
            for (right_index, right) in grant.rights.iter().enumerate() {
                if !catalog.has_right(&grant.protocol, right) {
                    return Err(ConfigError::field(
                        format!("{field}.rights[{right_index}]"),
                        "unknown protocol right",
                    ));
                }
            }
            if grant.rights.iter().collect::<BTreeSet<_>>().len() != grant.rights.len() {
                return Err(ConfigError::field(
                    format!("{field}.rights"),
                    "duplicate protocol right",
                ));
            }
            if grant.meta_rights.iter().collect::<BTreeSet<_>>().len() != grant.meta_rights.len() {
                return Err(ConfigError::field(
                    format!("{field}.meta_rights"),
                    "duplicate metadata right",
                ));
            }
        }
    }

    let mut unique = BTreeSet::new();
    for (index, grant) in namespace.listen.iter().enumerate() {
        let field = format!("boot.namespace.listen[{index}]");
        validate_uri(&grant.uri, &format!("{field}.uri"))?;
        if let Some(provider) = providers.get(&grant.uri).copied() {
            let (provider_protocol, provider_kind) =
                provider_protocol(manifest, provider, &grant.uri);
            if provider_protocol != grant.protocol
                || provider_kind != PublicationKindValue::Listener
            {
                return Err(ConfigError::field(
                    format!("{field}.uri"),
                    "boot listener must match its declared listener provider",
                ));
            }
        }
        validate_protocol(
            catalog,
            &grant.protocol,
            grant.min_revision,
            grant.max_revision,
            &grant.features,
            &field,
        )?;
        if !unique.insert(grant.uri.as_str()) {
            return Err(ConfigError::field(
                format!("{field}.uri"),
                "duplicate URI in operation",
            ));
        }
        for (right_index, right) in grant.rights.iter().enumerate() {
            if !catalog.has_right(&grant.protocol, right) {
                return Err(ConfigError::field(
                    format!("{field}.rights[{right_index}]"),
                    "unknown protocol right",
                ));
            }
        }
        if grant.rights.iter().collect::<BTreeSet<_>>().len() != grant.rights.len() {
            return Err(ConfigError::field(
                format!("{field}.rights"),
                "duplicate protocol right",
            ));
        }
        if grant.meta_rights.iter().collect::<BTreeSet<_>>().len() != grant.meta_rights.len() {
            return Err(ConfigError::field(
                format!("{field}.meta_rights"),
                "duplicate metadata right",
            ));
        }
    }
    if namespace.resolve.len()
        + namespace.connect.len()
        + namespace.observe.len()
        + namespace.listen.len()
        > MAX_SERVICE_DIRECTORY_GRANTS
    {
        return Err(ConfigError::field(
            "boot.namespace",
            "boot namespace grant count exceeds the ServiceDirectory limit",
        ));
    }
    Ok(())
}

fn validate_session<C: ProtocolCatalog>(
    manifest: &Manifest,
    session: &Session,
    catalog: &C,
    providers: &BTreeMap<String, Provider>,
) -> Result<(), ConfigError> {
    validate_uri(&session.terminal_uri, "session.terminal_uri")?;
    if session.frontend_uri.is_some() && session.frontend_wait_ms.unwrap_or(30_000) == 0 {
        return Err(ConfigError::field(
            "session.frontend_wait_ms",
            "must be positive",
        ));
    }
    validate_timeout(session.frontend_wait_ms, "session.frontend_wait_ms")?;
    validate_path(&session.shell.path, "session.shell.path")?;
    let argv0 = session
        .shell
        .argv
        .is_empty()
        .then_some(session.shell.path.as_str());
    validate_arguments(
        &session.shell.argv,
        &session.shell.env,
        "session.shell",
        argv0,
    )?;
    validate_restart(&session.shell.restart, false, "session.shell")?;
    validate_timeout(session.shell.stop_grace_ms, "session.shell.stop_grace_ms")?;
    validate_timeout(session.hook.timeout_ms, "session.hook.timeout_ms")?;
    validate_timeout(session.hook.stop_grace_ms, "session.hook.stop_grace_ms")?;
    for (uri, expected, field) in [
        (
            Some(session.terminal_uri.as_str()),
            "TerminalManager",
            "session.terminal_uri",
        ),
        (
            session.frontend_uri.as_deref(),
            "ConsoleFrontend",
            "session.frontend_uri",
        ),
    ] {
        let Some(uri) = uri else { continue };
        validate_uri(uri, field)?;
        let actual = providers
            .get(uri)
            .map(|provider| provider_protocol(manifest, *provider, uri));
        if actual != Some((expected, PublicationKindValue::Listener)) {
            return Err(ConfigError::field(
                field,
                format!("expected a {expected} listener"),
            ));
        }
    }
    validate_namespace(manifest, &session.namespace, catalog, providers, "session")?;
    validate_namespace(
        manifest,
        &session.hook_namespace,
        catalog,
        providers,
        "session.hook_namespace",
    )?;
    validate_hook_namespace(&session.namespace, &session.hook_namespace, catalog)?;
    Ok(())
}

fn validate_hook_namespace<C: ProtocolCatalog>(
    base: &Namespace,
    hook: &Namespace,
    catalog: &C,
) -> Result<(), ConfigError> {
    for (operation, base_grants, hook_grants) in [
        ("resolve", &base.resolve, &hook.resolve),
        ("connect", &base.connect, &hook.connect),
    ] {
        for (index, hook_grant) in hook_grants.iter().enumerate() {
            let Some(base_grant) = base_grants.iter().find(|grant| grant.uri == hook_grant.uri)
            else {
                continue;
            };
            let field = format!("session.hook_namespace.{operation}[{index}]");
            if base_grant.protocol != hook_grant.protocol {
                return Err(ConfigError::field(
                    format!("{field}.protocol"),
                    "shared and hook grants for one URI must use the same protocol",
                ));
            }
            let Some(protocol) = catalog.protocol(&hook_grant.protocol) else {
                return Err(ConfigError::field(
                    format!("{field}.protocol"),
                    "unknown protocol name",
                ));
            };
            let base_min = base_grant.min_revision.unwrap_or(protocol.revision);
            let base_max = base_grant.max_revision.unwrap_or(protocol.revision);
            let hook_min = hook_grant.min_revision.unwrap_or(protocol.revision);
            let hook_max = hook_grant.max_revision.unwrap_or(protocol.revision);
            if (base_min, base_max) != (hook_min, hook_max) {
                return Err(ConfigError::field(
                    &field,
                    "shared and hook grants for one URI must use the same revision range",
                ));
            }
            let base_features: BTreeSet<u8> = base_grant.features.iter().copied().collect();
            let hook_features: BTreeSet<u8> = hook_grant.features.iter().copied().collect();
            if base_features != hook_features {
                return Err(ConfigError::field(
                    format!("{field}.features"),
                    "shared and hook grants for one URI must use the same feature set",
                ));
            }
            for (right_index, right) in hook_grant.rights.iter().enumerate() {
                if !catalog.has_right(&hook_grant.protocol, right) {
                    return Err(ConfigError::field(
                        format!("{field}.rights[{right_index}]"),
                        "merged hook permission exceeds the protocol authority ceiling",
                    ));
                }
            }
        }
    }
    Ok(())
}

fn provider_protocol<'a>(
    manifest: &'a Manifest,
    provider: Provider,
    uri: &str,
) -> (&'a str, PublicationKindValue) {
    match provider {
        Provider::External(index) => {
            let external = &manifest.externals[index];
            (&external.protocol, external.kind)
        }
        Provider::Service(index) => {
            let publication = manifest.services[index]
                .provides
                .iter()
                .find(|publication| publication.uri == uri);
            (
                publication.map_or("", |entry| entry.protocol.as_str()),
                publication.map_or(PublicationKindValue::Listener, |entry| entry.kind),
            )
        }
    }
}

fn validate_restart(restart: &Restart, early: bool, prefix: &str) -> Result<(), ConfigError> {
    if early && !matches!(restart.policy, RestartPolicyValue::Never) {
        return Err(ConfigError::field(
            format!("{prefix}.restart.policy"),
            "early services cannot restart",
        ));
    }
    for (name, value) in [
        ("initial_ms", restart.initial_ms),
        ("max_ms", restart.max_ms),
        ("stable_ms", restart.stable_ms),
    ] {
        validate_timeout(value, &format!("{prefix}.restart.{name}"))?;
    }
    if restart.initial_ms.unwrap_or(250) > restart.max_ms.unwrap_or(5_000) {
        return Err(ConfigError::field(
            format!("{prefix}.restart"),
            "initial_ms must not exceed max_ms",
        ));
    }
    Ok(())
}

fn validate_arguments(
    args: &[String],
    env: &BTreeMap<String, String>,
    prefix: &str,
    default_argv0: Option<&str>,
) -> Result<(), ConfigError> {
    if args.len() + usize::from(default_argv0.is_some()) > MAX_ARGUMENTS
        || env.len() > MAX_ARGUMENTS
    {
        return Err(ConfigError::field(
            prefix,
            "argv and env are limited to 256 entries each",
        ));
    }
    let mut total =
        8_usize.saturating_add(default_argv0.map_or(0, |value| value.len().saturating_add(4)));
    for (index, value) in args.iter().enumerate() {
        validate_string(value, &format!("{prefix}.args[{index}]"))?;
        total = total.saturating_add(value.len()).saturating_add(4);
    }
    for (key, value) in env {
        if key.is_empty() || key.contains('=') {
            return Err(ConfigError::field(
                format!("{prefix}.env"),
                "environment keys must be nonempty and cannot contain '='",
            ));
        }
        validate_string(key, &format!("{prefix}.env"))?;
        validate_string(value, &format!("{prefix}.env.{key}"))?;
        total = total
            .saturating_add(key.len())
            .saturating_add(value.len())
            .saturating_add(8);
    }
    if total > MAX_ARGUMENT_ENV_BYTES {
        return Err(ConfigError::field(
            prefix,
            "encoded argv and env exceed 64 KiB",
        ));
    }
    Ok(())
}

fn validate_protocol<C: ProtocolCatalog>(
    catalog: &C,
    name: &str,
    min: Option<u64>,
    max: Option<u64>,
    features: &[u8],
    field: &str,
) -> Result<(), ConfigError> {
    let Some(protocol) = catalog.protocol(name) else {
        return Err(ConfigError::field(
            format!("{field}.protocol"),
            "unknown protocol name",
        ));
    };
    let min = min.unwrap_or(protocol.revision);
    let max = max.unwrap_or(protocol.revision);
    if min == 0 || min > max || protocol.revision < min || protocol.revision > max {
        return Err(ConfigError::field(
            field,
            "protocol revision range is invalid or excludes this build",
        ));
    }
    let mut seen = BTreeSet::new();
    for (index, feature) in features.iter().enumerate() {
        if *feature > 63 || !seen.insert(*feature) || protocol.features & (1_u64 << *feature) == 0 {
            return Err(ConfigError::field(
                format!("{field}.features[{index}]"),
                "feature is unknown or repeated",
            ));
        }
    }
    Ok(())
}

fn validate_uri(uri: &str, field: &str) -> Result<(), ConfigError> {
    if uri.len() > MAX_URI_BYTES
        || !uri.starts_with("naos://")
        || uri.bytes().any(|byte| !byte.is_ascii())
    {
        return Err(ConfigError::field(
            field,
            "URI must be ASCII, canonical, and at most 255 bytes",
        ));
    }
    let tail = &uri["naos://".len()..];
    if tail.is_empty()
        || tail
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || tail
            .bytes()
            .any(|byte| !(byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) || byte == b'/'))
    {
        return Err(ConfigError::field(
            field,
            "URI contains an invalid or noncanonical path segment",
        ));
    }
    Ok(())
}

fn validate_path(path: &str, field: &str) -> Result<(), ConfigError> {
    if path.len() > 4095
        || !path.starts_with('/')
        || path == "/"
        || path.bytes().any(|byte| !byte.is_ascii())
    {
        return Err(ConfigError::field(
            field,
            "path must be an ASCII absolute path of at most 4095 bytes",
        ));
    }
    if path[1..]
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(ConfigError::field(
            field,
            "path segments must not be empty, '.' or '..'",
        ));
    }
    validate_string(path, field)
}

fn validate_name(name: &str) -> Result<(), ConfigError> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(ConfigError::field(
            "services.name",
            "must be 1–63 ASCII bytes, start lowercase, then use lowercase letters, digits, '_' or '-'",
        ))
    }
}

fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_' || *byte == b'-'
        })
}

fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 63
        && token.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
}

fn validate_string(value: &str, field: &str) -> Result<(), ConfigError> {
    if value.contains('\0') {
        return Err(ConfigError::field(field, "NUL bytes are forbidden"));
    }
    Ok(())
}

fn validate_timeout(value: Option<u32>, field: &str) -> Result<(), ConfigError> {
    if value == Some(0) {
        return Err(ConfigError::field(field, "must be positive"));
    }
    Ok(())
}

fn validate_graph(
    manifest: &Manifest,
    providers: &BTreeMap<String, Provider>,
    phases: &[Phase],
) -> Result<Vec<usize>, ConfigError> {
    let mut incoming = alloc::vec![0_usize; manifest.services.len()];
    let mut edges = alloc::vec![Vec::<usize>::new(); manifest.services.len()];
    for (service_index, service) in manifest.services.iter().enumerate() {
        for uri in &service.requires {
            let Some(provider) = providers.get(uri) else {
                return Err(ConfigError::field(
                    format!("services[{service_index}].requires"),
                    format!("no provider declared for {uri}"),
                ));
            };
            let Provider::Service(provider_index) = provider else {
                let Provider::External(external_index) = provider else {
                    unreachable!()
                };
                if phases[service_index] == Phase::Early
                    && matches!(
                        manifest.externals[*external_index].phase,
                        PhaseValue::System
                    )
                {
                    return Err(ConfigError::field(
                        format!("services[{service_index}].requires"),
                        "early service cannot require a system-phase external",
                    ));
                }
                continue;
            };
            if phases[*provider_index] > phases[service_index] {
                return Err(ConfigError::field(
                    format!("services[{service_index}].requires"),
                    "dependency points to a later phase",
                ));
            }
            if *provider_index == service_index {
                return Err(ConfigError::field(
                    format!("services[{service_index}].requires"),
                    "service cannot require its own publication",
                ));
            }
            edges[*provider_index].push(service_index);
            incoming[service_index] += 1;
        }
        for uri in &service.when_present {
            let Some(provider) = providers.get(uri) else {
                return Err(ConfigError::field(
                    format!("services[{service_index}].when_present"),
                    "optional conditions must name a declared provider",
                ));
            };
            if let Provider::Service(provider_index) = provider {
                if *provider_index == service_index {
                    return Err(ConfigError::field(
                        format!("services[{service_index}].when_present"),
                        "service cannot gate on its own publication",
                    ));
                }
                if phases[*provider_index] > phases[service_index] {
                    return Err(ConfigError::field(
                        format!("services[{service_index}].when_present"),
                        "optional condition points to a later phase",
                    ));
                }
            }
        }
    }
    let mut ready: BTreeSet<(Phase, usize)> = incoming
        .iter()
        .enumerate()
        .filter_map(|(index, count)| (*count == 0).then_some((phases[index], index)))
        .collect();
    let mut order = Vec::with_capacity(manifest.services.len());
    while let Some((phase, index)) = ready.pop_first() {
        let _ = phase;
        order.push(index);
        for dependent in &edges[index] {
            incoming[*dependent] -= 1;
            if incoming[*dependent] == 0 {
                ready.insert((phases[*dependent], *dependent));
            }
        }
    }
    if order.len() != manifest.services.len() {
        return Err(ConfigError::field(
            "services.requires",
            "dependency graph contains a cycle",
        ));
    }
    Ok(order)
}

trait PhaseField {
    fn is_early(self) -> bool;
}
impl PhaseField for PhaseValue {
    fn is_early(self) -> bool {
        matches!(self, PhaseValue::Early)
    }
}

/// Find a provider declaration by exact URI after validation.
impl ValidatedManifest {
    pub fn provider(&self, uri: &str) -> Option<Provider> {
        self.providers.get(uri).copied()
    }
    pub fn service(&self, name: &str) -> Option<(usize, &Service)> {
        self.manifest
            .services
            .iter()
            .enumerate()
            .find(|(_, service)| service.name == name)
    }
}
