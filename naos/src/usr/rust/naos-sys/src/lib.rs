#![no_std]

pub mod input;
pub mod loader;
pub mod process_start;

pub type Handle = u64;
pub type Status = u32;

pub const HANDLE_INVALID: Handle = 0;

pub const STATUS_OK: Status = 0;
pub const STATUS_INVALID_HANDLE: Status = 1;
pub const STATUS_WRONG_BINDING: Status = 2;
pub const STATUS_WRONG_SCOPE: Status = 3;
pub const STATUS_ACCESS_DENIED: Status = 4;
pub const STATUS_INVALID_ARGUMENT: Status = 5;
pub const STATUS_INVALID_MESSAGE: Status = 6;
pub const STATUS_BUFFER_TOO_SMALL: Status = 7;
pub const STATUS_WOULD_BLOCK: Status = 8;
pub const STATUS_WAIT_TIMED_OUT: Status = 9;
pub const STATUS_INTERRUPTED: Status = 17;
pub const STATUS_RESOURCE_EXHAUSTED: Status = 10;
pub const STATUS_FAULT: Status = 11;
pub const STATUS_OBJECT_REVOKED: Status = 12;
pub const STATUS_PEER_CLOSED: Status = 13;
pub const STATUS_ALREADY_CONSUMED: Status = 14;
pub const STATUS_NOT_SUPPORTED: Status = 15;
pub const STATUS_IO_ERROR: Status = 16;
pub const OUTCOME_REASON_OPERATION_DEADLINE: u32 = 3;
pub const RESOURCE_MOVE: u32 = 1;
pub const RESOURCE_DUPLICATE: u32 = 2;
pub const BINDING_NONE: u32 = 0;
pub const BINDING_RAW_CHANNEL_END: u32 = 1;
pub const BINDING_CLIENT_END: u32 = 2;
pub const BINDING_SERVER_END: u32 = 3;
pub const BINDING_KERNEL_VIEW: u32 = 4;
pub const BINDING_INVOCATION: u32 = 5;
pub const BINDING_RESPONDER: u32 = 6;
pub const BINDING_MEMORY_OBJECT: u32 = 7;
pub const BINDING_EPOLL: u32 = 8;
pub const BINDING_EVENTFD: u32 = 9;
pub const BINDING_TIMERFD: u32 = 10;
pub const BINDING_SIGNALFD: u32 = 11;
pub const RTC_RIGHT_ADMIN: u64 = 1 << 43;
pub const INPUT_RIGHT_MONITOR: u64 = 1 << 45;
pub const INPUT_RIGHT_ADMIN: u64 = 1 << 46;
pub const EVENTFD_FLAG_SEMAPHORE: u32 = 1 << 0;
pub const EVENTFD_FLAG_NONBLOCK: u32 = 1 << 11;
pub const EVENTFD_FLAG_CLOEXEC: u32 = 1 << 19;
pub const TIMERFD_FLAG_ABSTIME: u32 = 1 << 0;
pub const TIMERFD_FLAG_CANCEL_ON_SET: u32 = 1 << 1;
pub const TIMERFD_FLAG_NONBLOCK: u32 = 1 << 11;
pub const TIMERFD_FLAG_CLOEXEC: u32 = 1 << 19;
pub const SIGNALFD_FLAG_NONBLOCK: u32 = 1 << 11;
pub const SIGNALFD_FLAG_CLOEXEC: u32 = 1 << 19;
pub const TIMERFD_CLOCK_REALTIME: u32 = 0;
pub const TIMERFD_CLOCK_MONOTONIC: u32 = 1;
pub const RIGHT_DUPLICATE: u64 = 1 << 0;
pub const RIGHT_TRANSFER: u64 = 1 << 1;
pub const RIGHT_WAIT: u64 = 1 << 2;
pub const RIGHT_INSPECT: u64 = 1 << 3;
pub const RIGHT_METRICS_CONTROL: u64 = 1 << 4;
pub const SIGNAL_READABLE: u64 = 1 << 0;
pub const SIGNAL_WRITABLE: u64 = 1 << 1;
pub const SIGNAL_PEER_CLOSED: u64 = 1 << 2;
pub const SIGNAL_OBJECT_REVOKED: u64 = 1 << 3;
pub const SIGNAL_COMPLETED: u64 = 1 << 4;
pub const SIGNAL_CANCEL_REQUESTED: u64 = 1 << 5;
pub const EPOLL_CTL_ADD: u32 = 1;
pub const EPOLL_CTL_MOD: u32 = 2;
pub const EPOLL_CTL_DEL: u32 = 3;
pub const EPOLL_EVENT_READABLE: u64 = 1 << 0;
pub const EPOLL_EVENT_WRITABLE: u64 = 1 << 1;
pub const EPOLL_EVENT_ERROR: u64 = 1 << 2;
pub const EPOLL_EVENT_HANGUP: u64 = 1 << 3;
pub const EPOLL_EVENT_EDGE_TRIGGERED: u64 = 1 << 32;
pub const PROTOCOL_RIGHT_INVOKE: u64 = 1 << 0;
/// ServiceDirectory protocol rights. Keep these values aligned with
/// `naos/abi.h`; ADMIN is intentionally not granted to ordinary children.
pub const SERVICE_DIRECTORY_RIGHT_ADMIN: u64 = 1 << 1;
pub const SERVICE_DIRECTORY_RIGHT_SYSTEM_MANAGER: u64 = 1 << 3;
pub const SERVICE_DIRECTORY_RIGHT_CREATE_VIEW: u64 = 1 << 4;
pub const SERVICE_DIRECTORY_RIGHT_LOCAL_REGISTER: u64 = 1 << 5;
pub const SERVICE_DIRECTORY_RIGHT_PROVIDER: u64 = 1 << 6;
pub const SERVICE_DIRECTORY_RIGHT_OBSERVE: u64 = 1 << 7;
pub const TERMINAL_RIGHT_READ: u64 = 1 << 8;
pub const TERMINAL_RIGHT_WRITE: u64 = 1 << 9;
pub const TERMINAL_RIGHT_CONTROL: u64 = 1 << 10;
pub const TERMINAL_RIGHT_WATCH: u64 = 1 << 11;
pub const TERMINAL_RIGHT_ADMIN: u64 = 1 << 12;
pub const TERMINAL_RIGHT_CONSOLE_MASTER: u64 = 1 << 13;

pub const MEMORY_MAP_READ: u32 = 1 << 0;
pub const MEMORY_MAP_WRITE: u32 = 1 << 1;
pub const MEMORY_MAP_EXEC: u32 = 1 << 2;
pub const MEMORY_MAP_SHARED: u32 = 1 << 3;
pub const MEMORY_MAP_COMMIT: u32 = 1 << 4;
pub const MEMORY_MAP_RESERVED: u32 = 1 << 5;
pub const MEMORY_PROTECT_READ: u32 = 1 << 0;
pub const MEMORY_PROTECT_WRITE: u32 = 1 << 1;
pub const MEMORY_PROTECT_EXEC: u32 = 1 << 2;
pub const MEMORY_PROTECT_RESERVED: u32 = 1 << 3;
pub const SYSCALL_MEMORY_PROTECT: u64 = 46;
pub const SYSCALL_MEMORY_RESERVE: u64 = 47;
pub const MEMORY_RESERVE_INHERIT: u32 = 1;
pub const SYSCALL_MEMORY_RELEASE_RESERVATION: u64 = 48;
pub const SYSCALL_IMAGE_ENTER: u64 = 49;
pub const SYSCALL_PROTOCOL_ENDPOINT_METRICS_GET: u64 = 50;
pub const SYSCALL_PROTOCOL_ENDPOINT_METRICS_CONTROL: u64 = 51;
pub const SYSCALL_SIGACTION: u64 = 52;
pub const SYSCALL_SIGRETURN: u64 = 53;
pub const SYSCALL_EVENTFD_CREATE: u64 = 54;
pub const SYSCALL_EVENTFD_READ: u64 = 55;
pub const SYSCALL_EVENTFD_WRITE: u64 = 56;
pub const SYSCALL_TIMERFD_CREATE: u64 = 57;
pub const SYSCALL_TIMERFD_SETTIME: u64 = 58;
pub const SYSCALL_TIMERFD_GETTIME: u64 = 59;
pub const SYSCALL_TIMERFD_READ: u64 = 60;
pub const SYSCALL_SIGNALFD_CREATE: u64 = 61;
pub const SYSCALL_SIGNALFD_READ: u64 = 62;
pub const SYSCALL_MEMORY_RESIZE: u64 = 63;
pub const SYSCALL_SET_THREAD_NAME: u64 = 64;
pub const SYSCALL_COUNT: u64 = 65;
pub const MEMORY_MAP_MAX_BYTES: u64 = 1 << 30;
pub const MEMORY_RIGHT_READ: u64 = 1 << 0;
pub const MEMORY_RIGHT_WRITE: u64 = 1 << 1;
pub const MEMORY_RIGHT_MAP: u64 = 1 << 2;
pub const MEMORY_RIGHT_INFO: u64 = 1 << 3;
pub const MEMORY_FLAG_READ_ONLY: u32 = 1 << 0;
pub const MEMORY_FLAG_SEALABLE: u32 = 1 << 3;
pub const MEMORY_FLAG_IMMUTABLE: u32 = 1 << 4;
pub const MEMORY_RIGHT_SEAL: u64 = 1 << 4;
pub const MEMORY_FLAG_LOADER_IMAGE: u32 = 1 << 5;
pub const MEMORY_RIGHT_LOAD_IMAGE: u64 = 1 << 5;
pub const MEMORY_FLAG_RESIZABLE: u32 = 1 << 6;
pub const SCOPE_MEMORY_OBJECT: u64 = 7;
/// IDL-defined protocol rights used by the system boot manifest.
pub const VFS_RIGHT_MOUNT: u64 = 1 << 19;
pub const VFS_RIGHT_INSPECT: u64 = 1 << 20;
pub const PCI_BLOCK_CATALOG_RIGHT_LIST: u64 = 1 << 38;
pub const PCI_BLOCK_CATALOG_RIGHT_OPEN: u64 = 1 << 39;
pub const MEMORY_MAP_IMMUTABLE: u32 = 1 << 6;
pub const MEMORY_MAP_JIT: u32 = 1 << 7;
pub const MEMORY_MAP_WRITE_COMBINING: u32 = 1 << 8;
pub const MEMORY_MAP_POPULATE: u32 = 1 << 9;
pub const CALL_FLAG_COMPLETE_ON_CLIENT: u32 = 1 << 2;
pub const INVOKE_CALL_FLAG_MATERIALIZE_ON_SMALL: u32 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct InvokeCallFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub method_id: u64,
    pub request_bytes_ptr: u64,
    pub request_bytes_len: u64,
    pub request_resources_ptr: u64,
    pub request_resource_count: u64,
    pub operation_budget_us: u64,
    pub response_bytes_ptr: u64,
    pub response_byte_capacity: u64,
    pub response_resources_ptr: u64,
    pub response_resource_capacity: u64,
    pub actual_bytes: u64,
    pub actual_resources: u64,
    pub required_bytes: u64,
    pub required_resources: u64,
    pub execution_outcome: u32,
    pub outcome_reason: u32,
    pub protocol_error: i64,
    pub materialized_invocation: Handle,
}

pub const REPLY_RECV_FLAG_CLOSE_RESPONDER: u32 = 1 << 0;
pub const REPLY_RECV_FLAG_BLOCKING: u32 = 1 << 1;
pub const REPLY_RECV_FLAG_REPLY_FAIL: u32 = 1 << 2;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ReplyRecvFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub reply_responder: Handle,
    pub reply_execution_outcome: u32,
    pub reply_outcome_reason: u32,
    pub reply_protocol_error: i64,
    pub reply_bytes: u64,
    pub reply_byte_count: u64,
    pub reply_resources: u64,
    pub reply_resource_count: u64,
    pub recv_timeout_us: u64,
    pub recv_method_id: u64,
    pub recv_bytes: u64,
    pub recv_byte_capacity: u64,
    pub recv_resources: u64,
    pub recv_resource_capacity: u64,
    pub recv_responder: Handle,
    pub recv_actual_bytes: u64,
    pub recv_actual_resources: u64,
    pub recv_required_bytes: u64,
    pub recv_required_resources: u64,
    pub recv_caller_pid: u64,
    pub recv_caller_euid: u32,
    pub recv_caller_egid: u32,
    pub recv_caller_ruid: u32,
    pub recv_caller_rgid: u32,
    pub recv_caller_cred_generation: u64,
    pub reply_status: Status,
    pub recv_status: Status,
}
/// `na_handle_restriction_t.flags`: attenuate protocol rights and MemoryObject
/// view ranges.
pub const RESTRICTION_META_RIGHTS: u32 = 1 << 3;
pub const RESTRICTION_PROTOCOL_RIGHTS: u32 = 1 << 4;
pub const RESTRICTION_RANGE: u32 = 1 << 5;
/// Hard upper bound for one MemoryObject (abi.h NA_MEMORY_OBJECT_MAX_BYTES).
pub const MEMORY_OBJECT_MAX_BYTES: u64 = 64 << 20;
pub const GETRANDOM_FLAG_NONBLOCK: u32 = 1 << 0;
pub const GETRANDOM_FLAG_RANDOM: u32 = 1 << 1;
pub const GETRANDOM_FLAG_INSECURE: u32 = 1 << 2;
pub const GETRANDOM_FLAG_RDSEED: u32 = 1 << 3;
pub const TLS_ABI_VERSION: u32 = 1;
pub const TLS_MAX_SIZE: usize = 1 << 20;
pub const TLS_MAX_ALIGN: usize = 1 << 20;

pub const BOOTSTRAP_FLAG_REBIND_CONSOLE: u32 = 1;
pub const BOOTSTRAP_FLAG_EARLY_SERVICE: u32 = 2;
pub const BOOTSTRAP_FLAG_EXEC_FD_SNAPSHOT: u32 = 4;
pub const PROCESS_SPAWN_DEFERRED_START: u32 = 1 << 0;
pub const PROCESS_SPAWN_KLOG_STDIO: u32 = 1 << 1;
pub const PROCESS_SPAWN_UNMANAGED: u32 = 1 << 2;
pub const PROCESS_WAIT_FLAG_NOHANG: u64 = 1;

/// Auxv pointer to the immutable ProcessStart snapshot.
pub const AT_NAOS_PROCESS_START: u64 = 0x6000_0001;
/// Load bias of the ET_DYN executable selected by ld-naos.
pub const AT_NAOS_EXEC_BASE: u64 = 0x6000_0004;
pub const AT_NAOS_EXEC_GENERATION: u64 = 0x6000_0003;
pub const BOOTSTRAP_RESOURCE_NONE: u32 = u32::MAX;
pub const BOOTSTRAP_EARLY_MIN_RESOURCE_COUNT: u32 = 4;
pub const SIGNAL_TARGET_PROCESS: i64 = 1;
pub const SIGINT: i32 = 2;
pub const SIGKILL: i32 = 9;
pub const SIGTERM: i32 = 15;
pub const SIGOPT_GET: i32 = 1;
pub const SIGOPT_SET: i32 = 2;

pub const SYSCALL_LOG: u64 = 1;
pub const SYSCALL_EXIT: u64 = 4;
pub const SYSCALL_HANDLE_CLOSE: u64 = 17;
pub const SYSCALL_CHANNEL_CREATE: u64 = 18;
pub const SYSCALL_CHANNEL_SEND: u64 = 19;
pub const SYSCALL_CHANNEL_RECEIVE: u64 = 20;
pub const SYSCALL_CHANNEL_DISCARD: u64 = 21;
pub const SYSCALL_EPOLL_CREATE: u64 = 22;
pub const SYSCALL_EPOLL_CTL: u64 = 23;
pub const SYSCALL_EPOLL_WAIT: u64 = 24;
pub const SYSCALL_HANDLE_DUPLICATE: u64 = 25;
pub const SYSCALL_HANDLE_RESTRICT: u64 = 26;
pub const SYSCALL_HANDLE_GET_INFO: u64 = 27;
pub const SYSCALL_PROTOCOL_DESCRIPTOR_CREATE: u64 = 28;
pub const SYSCALL_PROTOCOL_ENDPOINT_CREATE: u64 = 29;
pub const SYSCALL_INVOKE_SUBMIT: u64 = 30;
pub const SYSCALL_INVOKE_ONEWAY: u64 = 31;
pub const SYSCALL_INVOCATION_CANCEL: u64 = 32;
pub const SYSCALL_INVOCATION_TAKE_RESULT: u64 = 33;
pub const SYSCALL_RESPONDER_REPLY: u64 = 34;
pub const SYSCALL_RESPONDER_FAIL: u64 = 35;
pub const SYSCALL_BOOTSTRAP: u64 = 36;
pub const SYSCALL_MEMORY_MAP: u64 = 38;
pub const SYSCALL_MEMORY_UNMAP: u64 = 39;
pub const SYSCALL_FUTEX: u64 = 3;
pub const SYSCALL_EXIT_THREAD: u64 = 5;
pub const SYSCALL_SET_TCB: u64 = 11;
pub const SYSCALL_CLONE: u64 = 13;
pub const SYSCALL_GETRANDOM: u64 = 45;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Uuid {
    pub bytes: [u8; 16],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BootstrapFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub root_directory: Handle,
    pub current_directory: Handle,
    pub service_directory: Handle,
    pub stdin_stream: Handle,
    pub stdout_stream: Handle,
    pub stderr_stream: Handle,
    pub reserved0: u64,
    /// Optional output buffer for the complete POSIX descriptor table retained
    /// by an in-place exec, including fd 0-2. A zero capacity opts out: bootstrap
    /// succeeds and discards the fd-number mapping.
    pub inherited_fds: u64,
    pub inherited_fd_capacity: u32,
    pub inherited_fd_count: u32,
}

pub const PROCESS_FD_MAX: usize = 1024;

/// POSIX descriptor mapping returned by bootstrap after exec.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ProcessFdEntry {
    pub fd: u32,
    pub flags: u32,
    pub attributes: u32,
    pub pty_number: i32,
    pub handle: Handle,
    pub job_control: Handle,
    pub terminal_id: u64,
    pub terminal_generation: u64,
    pub terminal_token: [u8; 16],
    pub reserved0: u64,
}

const _: () = assert!(core::mem::size_of::<ProcessFdEntry>() == 72);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ChannelOptions {
    pub struct_size: u32,
    pub flags: u32,
    pub max_messages: u64,
    pub max_bytes: u64,
    pub max_resources: u64,
    pub reserved0: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ProcessSpawnFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub executable: Handle,
    pub bootstrap_endpoint: Handle,
    pub path: u64,
    pub argv: u64,
    pub envp: u64,
    /// Output: receives the new process capability handle.
    pub process: u64,
    /// Optional output pointer for the child pid (zero to skip).
    pub pid: u64,
    pub reserved0: u64,
    pub reserved1: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ChannelSendFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub bytes: u64,
    pub byte_count: u64,
    pub resources: u64,
    pub resource_count: u64,
    pub reserved0: u64,
    pub reserved1: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ChannelReceiveFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub method_id: u64,
    pub bytes: u64,
    pub byte_capacity: u64,
    pub resources: u64,
    pub resource_capacity: u64,
    pub responder: Handle,
    pub actual_bytes: u64,
    pub actual_resources: u64,
    pub required_bytes: u64,
    pub required_resources: u64,
    pub caller_pid: u64,
    pub caller_euid: u32,
    pub caller_egid: u32,
    pub caller_ruid: u32,
    pub caller_rgid: u32,
    pub caller_cred_generation: u64,
}

pub const PROCESS_RIGHT_CRED_CONTROL: u64 = 1 << 12;
pub const PROCESS_MAX_GROUPS: usize = 32;
pub const PROCESS_CRED_FLAG_NO_NEW_PRIVS: u32 = 1 << 0;
pub const PROCESS_CRED_MASK_RUID: u32 = 1 << 0;
pub const PROCESS_CRED_MASK_EUID: u32 = 1 << 1;
pub const PROCESS_CRED_MASK_SUID: u32 = 1 << 2;
pub const PROCESS_CRED_MASK_RGID: u32 = 1 << 3;
pub const PROCESS_CRED_MASK_EGID: u32 = 1 << 4;
pub const PROCESS_CRED_MASK_SGID: u32 = 1 << 5;
pub const PROCESS_CRED_MASK_GROUPS: u32 = 1 << 6;
pub const PROCESS_CRED_MASK_FLAGS: u32 = 1 << 7;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct EpollEvent {
    pub events: u64,
    pub data: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HandleInfo {
    pub struct_size: u32,
    pub binding: u32,
    pub scope: u64,
    pub revision: u64,
    pub features: u64,
    pub meta_rights: u64,
    pub protocol_rights: u64,
    pub signals: u64,
    pub generation: u64,
    pub object_state: u64,
    pub protocol_uuid: Uuid,
    pub object_id: u64,
    pub view_offset: u64,
    pub view_length: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HandleRestriction {
    pub struct_size: u32,
    pub flags: u32,
    pub scope: u64,
    pub revision: u64,
    pub features: u64,
    pub meta_rights: u64,
    pub protocol_rights: u64,
    pub view_offset: u64,
    pub view_length: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ResourceDisposition {
    pub handle: Handle,
    pub operation: u32,
    pub flags: u32,
    pub rights: u64,
    pub scope: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProtocolDescriptor {
    pub struct_size: u32,
    pub flags: u32,
    pub uuid: Uuid,
    pub scope: u64,
    pub revision: u64,
    pub features: u64,
    pub protocol_rights: u64,
    pub method_count: u64,
    pub max_request_bytes: u64,
    pub max_response_bytes: u64,
    pub max_resources: u64,
    pub reserved0: u64,
    pub reserved1: u64,
    pub method_bitmap: [u64; 4],
    pub oneway_bitmap: [u64; 4],
    pub method_rights: [u64; 256],
}

impl Default for ProtocolDescriptor {
    fn default() -> Self {
        Self {
            struct_size: 0,
            flags: 0,
            uuid: Uuid::default(),
            scope: 0,
            revision: 0,
            features: 0,
            protocol_rights: 0,
            method_count: 0,
            max_request_bytes: 0,
            max_response_bytes: 0,
            max_resources: 0,
            reserved0: 0,
            reserved1: 0,
            method_bitmap: [0; 4],
            oneway_bitmap: [0; 4],
            method_rights: [0; 256],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ProtocolEndpointOptions {
    pub struct_size: u32,
    pub flags: u32,
    pub client_meta_rights: u64,
    pub server_meta_rights: u64,
    pub max_messages: u64,
    pub max_bytes: u64,
    pub max_resources: u64,
    pub reserved0: u64,
    pub client_protocol_rights: u64,
    pub server_protocol_rights: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SubmitFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub method_id: u64,
    pub request: u64,
    pub request_bytes: u64,
    pub resources: u64,
    pub resource_count: u64,
    pub operation_budget: u64,
    pub reserved0: u64,
    pub reserved1: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ResultFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub method_id: u64,
    pub bytes: u64,
    pub byte_capacity: u64,
    pub resources: u64,
    pub resource_capacity: u64,
    pub actual_bytes: u64,
    pub actual_resources: u64,
    pub required_bytes: u64,
    pub required_resources: u64,
    pub execution_outcome: u32,
    pub outcome_reason: u32,
    pub protocol_error: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ReplyFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub bytes: u64,
    pub byte_count: u64,
    pub resources: u64,
    pub resource_count: u64,
    pub reserved0: u64,
    pub reserved1: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FailFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub execution_outcome: u32,
    pub outcome_reason: u32,
    pub protocol_error: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MemoryReserveFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub hint: u64,
    pub length: u64,
    pub address: u64,
    pub token: u64,
    pub reserved0: u64,
    pub reserved1: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MemoryReleaseReservationFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub token: u64,
    pub reserved0: u64,
    pub reserved1: u64,
}

/// Final loader-to-image handoff. On success the syscall enters the image
/// with the requested registers and never returns to the caller.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ImageEnterFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub loader_generation: u64,
    pub entry: u64,
    pub stack_pointer: u64,
    pub stack_base: u64,
    pub stack_size: u64,
    pub thread_pointer: u64,
}

const _: () = assert!(core::mem::size_of::<ImageEnterFrame>() == 56);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MemoryMapFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub hint: u64,
    pub object: Handle,
    pub pager: Handle,
    pub offset: u64,
    pub length: u64,
    pub address: u64,
    pub data_offset: u64,
    pub reserved0: u64,
    pub reserved1: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MemoryUnmapFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub address: u64,
    pub length: u64,
    pub reserved0: u64,
    pub reserved1: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MemoryProtectFrame {
    pub struct_size: u32,
    pub flags: u32,
    pub address: u64,
    pub length: u64,
    pub reserved0: u64,
    pub reserved1: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TimeClock {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

#[repr(C)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PipeCreateFrame {
    pub read_end: Handle,
    pub write_end: Handle,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Itimerspec {
    pub interval: TimeClock,
    pub value: TimeClock,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Siginfo {
    pub number: i64,
    pub error: i64,
    pub code: i64,
    pub pid: i64,
    pub tid: i64,
    pub status: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SignalTarget {
    pub id: i64,
    pub flags: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SignalInfo {
    pub error: i64,
    pub code: i64,
    pub status: i64,
    pub pid: i64,
    pub tid: i64,
}

unsafe extern "C" {
    pub fn _s_log(message: *const u8);
    pub fn _s_exit(status: i64) -> !;
    pub fn _s_exit_thread(status: i64) -> !;
    pub fn _s_clock(clock_index: i32, clock: *mut TimeClock) -> i32;
    pub fn _s_futex(pointer: *mut i32, operation: i32, value: i32, timeout: *const u8) -> i32;
    pub fn _s_sleep(clock: *const TimeClock) -> i32;
    pub fn _s_current_pid() -> i64;
    pub fn _s_current_tid() -> i64;
    pub fn _s_sigsend(target: *const SignalTarget, signal: i32, info: *const SignalInfo) -> i32;
    pub fn _s_sigmask(
        opt: i32,
        valid: *mut u64,
        block: *mut u64,
        ignore: *mut u64,
    ) -> i32;
    pub fn _s_yield() -> i32;
    pub fn _s_tcb_set(pointer: *mut u8) -> i32;
    pub fn _s_clone(entry: *mut u8, argument: *mut u8, tcb: *mut u8) -> i32;
    pub fn _s_set_thread_name(name: *const u8, len: usize) -> i32;
    pub fn _s_getrandom(buffer: *mut u8, length: usize, flags: u32) -> i32;
    pub fn _s_clock_set(clock_index: i32, clock: *const TimeClock) -> i32;

    pub fn _na_handle_close(handle: Handle) -> Status;
    pub fn _na_channel_create(
        options: *const ChannelOptions,
        left: *mut Handle,
        right: *mut Handle,
    ) -> Status;
    pub fn _na_channel_send(endpoint: Handle, frame: *const ChannelSendFrame) -> Status;
    pub fn _na_channel_receive(endpoint: Handle, frame: *mut ChannelReceiveFrame) -> Status;
    pub fn _na_channel_discard(endpoint: Handle) -> Status;
    pub fn _na_epoll_create(result: *mut Handle) -> Status;
    pub fn _na_epoll_ctl(
        epoll: Handle,
        operation: u32,
        target: Handle,
        event: *const EpollEvent,
    ) -> Status;
    pub fn _na_epoll_wait(
        epoll: Handle,
        events: *mut EpollEvent,
        capacity: u64,
        actual: *mut u64,
        deadline: *const u8,
    ) -> Status;
    pub fn _na_handle_duplicate(source: Handle, rights: u64, result: *mut Handle) -> Status;
    pub fn _na_handle_restrict(
        source: Handle,
        restriction: *const HandleRestriction,
        result: *mut Handle,
    ) -> Status;
    pub fn _na_handle_get_info(handle: Handle, result: *mut HandleInfo) -> Status;
    pub fn _na_protocol_descriptor_create(
        input: *const ProtocolDescriptor,
        result: *mut Handle,
    ) -> Status;
    pub fn _na_protocol_endpoint_create(
        descriptor: Handle,
        options: *const ProtocolEndpointOptions,
        client: *mut Handle,
        server: *mut Handle,
    ) -> Status;
    pub fn _na_protocol_endpoint_metrics_control(endpoint: Handle, action: u64) -> Status;
    pub fn _na_invoke_submit(
        target: Handle,
        frame: *const SubmitFrame,
        invocation: *mut Handle,
    ) -> Status;
    pub fn _na_invoke_call(target: Handle, frame: *mut InvokeCallFrame) -> Status;
    pub fn _na_client_take_completed(
        client: Handle,
        frame: *mut ResultFrame,
        correlation_token: *mut u64,
    ) -> Status;
    pub fn _na_client_cancel_token(client: Handle, correlation_token: u64) -> Status;
    pub fn _na_channel_reply_recv(endpoint: Handle, frame: *mut ReplyRecvFrame) -> Status;
    pub fn _na_invoke_oneway(target: Handle, frame: *const SubmitFrame) -> Status;
    pub fn _na_invocation_cancel(invocation: Handle) -> Status;
    pub fn _na_invocation_take_result(invocation: Handle, frame: *mut ResultFrame) -> Status;
    pub fn _na_responder_reply(responder: Handle, frame: *const ReplyFrame) -> Status;
    pub fn _na_responder_fail(responder: Handle, frame: *const FailFrame) -> Status;
    pub fn _na_pipe_create(frame: *mut PipeCreateFrame) -> Status;
    pub fn _na_memory_create(size: u64, flags: u64, result: *mut Handle) -> Status;
    pub fn _na_memory_resize(handle: Handle, size: u64) -> Status;
    pub fn _na_eventfd_create(initial: u64, flags: u32, result: *mut Handle) -> Status;
    pub fn _na_eventfd_read(handle: Handle, value: *mut u64) -> Status;
    pub fn _na_eventfd_write(handle: Handle, value: u64) -> Status;
    pub fn _na_timerfd_create(clock_id: u32, flags: u32, result: *mut Handle) -> Status;
    pub fn _na_timerfd_settime(
        handle: Handle,
        flags: u32,
        new_value: *const Itimerspec,
        old_value: *mut Itimerspec,
    ) -> Status;
    pub fn _na_timerfd_gettime(handle: Handle, current: *mut Itimerspec) -> Status;
    pub fn _na_timerfd_read(handle: Handle, expirations: *mut u64) -> Status;
    pub fn _na_signalfd_create(
        handle: Handle,
        mask: *const u64,
        flags: u32,
        result: *mut Handle,
    ) -> Status;
    pub fn _na_signalfd_read(handle: Handle, info: *mut Siginfo) -> Status;
    pub fn _na_process_handle_open(pid: i64, result: *mut Handle) -> Status;
    pub fn _na_process_spawn(frame: *mut ProcessSpawnFrame) -> Status;
    pub fn _na_bootstrap(frame: *mut BootstrapFrame) -> Status;
    pub fn _na_memory_map(frame: *mut MemoryMapFrame) -> Status;
    pub fn _na_memory_unmap(frame: *mut MemoryUnmapFrame) -> Status;
    pub fn _na_memory_protect(frame: *mut MemoryProtectFrame) -> Status;
    pub fn _na_memory_reserve(frame: *mut MemoryReserveFrame) -> Status;
    pub fn _na_memory_release_reservation(frame: *mut MemoryReleaseReservationFrame) -> Status;
    pub fn _na_image_enter(frame: *const ImageEnterFrame) -> Status;
}

core::arch::global_asm!(include_str!("syscalls.S"), options(att_syntax));

#[cfg(test)]
mod tests {
    use super::{
        MemoryProtectFrame, MemoryReleaseReservationFrame, MemoryReserveFrame, SYSCALL_COUNT,
        SYSCALL_EVENTFD_CREATE, SYSCALL_IMAGE_ENTER, SYSCALL_MEMORY_PROTECT,
        SYSCALL_MEMORY_RELEASE_RESERVATION, SYSCALL_MEMORY_RESERVE, SYSCALL_MEMORY_RESIZE,
        SYSCALL_PROTOCOL_ENDPOINT_METRICS_CONTROL, SYSCALL_PROTOCOL_ENDPOINT_METRICS_GET,
        SYSCALL_SET_THREAD_NAME, SYSCALL_SIGACTION, SYSCALL_SIGNALFD_READ, SYSCALL_SIGRETURN,
    };
    use core::mem::{offset_of, size_of};

    #[test]
    fn memory_protect_frame_matches_native_abi_layout() {
        assert_eq!(size_of::<MemoryProtectFrame>(), 40);
        assert_eq!(offset_of!(MemoryProtectFrame, struct_size), 0);
        assert_eq!(offset_of!(MemoryProtectFrame, flags), 4);
        assert_eq!(offset_of!(MemoryProtectFrame, address), 8);
        assert_eq!(offset_of!(MemoryProtectFrame, length), 16);
        assert_eq!(offset_of!(MemoryProtectFrame, reserved0), 24);
        assert_eq!(offset_of!(MemoryProtectFrame, reserved1), 32);
    }

    #[test]
    fn endpoint_metrics_syscalls_extend_table() {
        assert_eq!(SYSCALL_MEMORY_PROTECT, 46);
        assert_eq!(SYSCALL_MEMORY_RESERVE, 47);
        assert_eq!(SYSCALL_MEMORY_RELEASE_RESERVATION, 48);
        assert_eq!(SYSCALL_IMAGE_ENTER, 49);
        assert_eq!(SYSCALL_PROTOCOL_ENDPOINT_METRICS_GET, 50);
        assert_eq!(SYSCALL_PROTOCOL_ENDPOINT_METRICS_CONTROL, 51);
        assert_eq!(SYSCALL_SIGACTION, 52);
        assert_eq!(SYSCALL_SIGRETURN, 53);
        assert_eq!(SYSCALL_EVENTFD_CREATE, 54);
        assert_eq!(SYSCALL_SIGNALFD_READ, 62);
        assert_eq!(SYSCALL_MEMORY_RESIZE, 63);
        assert_eq!(SYSCALL_SET_THREAD_NAME, 64);
        assert_eq!(SYSCALL_COUNT, 65);
    }

    #[test]
    fn memory_reservation_frames_match_native_abi_layout() {
        assert_eq!(size_of::<MemoryReserveFrame>(), 56);
        assert_eq!(offset_of!(MemoryReserveFrame, hint), 8);
        assert_eq!(offset_of!(MemoryReserveFrame, length), 16);
        assert_eq!(offset_of!(MemoryReserveFrame, address), 24);
        assert_eq!(offset_of!(MemoryReserveFrame, token), 32);
        assert_eq!(offset_of!(MemoryReserveFrame, reserved0), 40);
        assert_eq!(offset_of!(MemoryReserveFrame, reserved1), 48);
        assert_eq!(size_of::<MemoryReleaseReservationFrame>(), 32);
        assert_eq!(offset_of!(MemoryReleaseReservationFrame, token), 8);
    }
}
