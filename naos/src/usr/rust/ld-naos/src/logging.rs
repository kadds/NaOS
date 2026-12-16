use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU64, Ordering};

use naos_idl::{ProtocolClientEndpoint, ResourceTransferBuilder, stream};
use naos_memory::{MemoryObject, page_aligned_size};
use naos_sys as sys;

struct StdoutLogger;

static LOGGER: StdoutLogger = StdoutLogger;
static STDOUT_STREAM: AtomicU64 = AtomicU64::new(sys::HANDLE_INVALID);

struct LogLine {
    bytes: [u8; 1024],
    length: usize,
}

impl LogLine {
    fn new() -> Self {
        Self {
            bytes: [0; 1024],
            length: 0,
        }
    }

    fn emit(self) {
        write_stdout(&self.bytes[..self.length]);
    }
}

impl Write for LogLine {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        for byte in value.bytes() {
            if self.length == self.bytes.len() {
                break;
            }
            self.bytes[self.length] = if byte == 0 { b'?' } else { byte };
            self.length += 1;
        }
        Ok(())
    }
}

impl log::Log for StdoutLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let mut line = LogLine::new();
        let _ = write!(line, "ld-naos {}: {}", record.level(), record.args());
        line.emit();
    }

    fn flush(&self) {}
}

pub(crate) fn init() -> bool {
    let Some(stdout) = naos_runtime::with_context(|_, bootstrap| bootstrap.stdout_stream().raw())
    else {
        return false;
    };
    init_with_stdout(stdout)
}

pub(crate) fn init_with_stdout(stdout: sys::Handle) -> bool {
    if log::set_logger(&LOGGER).is_err() {
        return false;
    }
    if stdout != sys::HANDLE_INVALID {
        let mut info = sys::HandleInfo {
            struct_size: core::mem::size_of::<sys::HandleInfo>() as u32,
            ..Default::default()
        };
        if unsafe { sys::_na_handle_get_info(stdout, &mut info) } == sys::STATUS_OK
            && info.protocol_uuid.bytes == stream::PROTOCOL_UUID
        {
            let mut owned_stdout = sys::HANDLE_INVALID;
            if unsafe { sys::_na_handle_duplicate(stdout, 0, &mut owned_stdout) } == sys::STATUS_OK
                && owned_stdout != sys::HANDLE_INVALID
            {
                STDOUT_STREAM.store(owned_stdout, Ordering::Release);
            }
        }
    }
    log::set_max_level(log::LevelFilter::Info);
    true
}

pub(crate) fn write_raw(message: &[u8]) {
    write_stdout(message);
}

fn write_stdout(message: &[u8]) {
    let message = message.strip_suffix(&[0]).unwrap_or(message);
    let mut line = [0_u8; 1024];
    let mut length = message.len().min(line.len() - 1);
    line[..length].copy_from_slice(&message[..length]);
    if length == 0 || line[length - 1] != b'\n' {
        if length == line.len() - 1 {
            length -= 1;
        }
        line[length] = b'\n';
        length += 1;
    }
    let stream_handle = STDOUT_STREAM.load(Ordering::Acquire);
    if stream_handle == sys::HANDLE_INVALID {
        line[length] = 0;
        unsafe { sys::_s_log(line.as_ptr()) };
        return;
    }
    let payload = &line[..length];

    let mut duplicate = sys::HANDLE_INVALID;
    if unsafe { sys::_na_handle_duplicate(stream_handle, 0, &mut duplicate) } != sys::STATUS_OK {
        return;
    }
    let endpoint = unsafe { ProtocolClientEndpoint::from_raw(duplicate) };
    let Ok(window) = page_aligned_size(payload.len()) else {
        return;
    };
    let Ok(region) = MemoryObject::new(window) else {
        return;
    };
    if region.map_persistent(window, true).is_err() || region.write_region(0, payload).is_err() {
        return;
    }
    let Some(owner) = region.native_handle() else {
        return;
    };
    let mut resources = ResourceTransferBuilder::new();
    let Ok(buffer) = resources.push_duplicate(owner) else {
        return;
    };
    let request = stream::write_request {
        size: payload.len() as u64,
        flags: 0,
        buffer,
    };
    let mut request_wire = [0_u8; stream::WRITE_REQUEST_HEADER_BYTES];
    let Ok(mut invocation) =
        stream::submit_write(&endpoint, &request, resources, &mut request_wire, 0)
    else {
        return;
    };
    if !naos_runtime::wait_for_completion(invocation.get(), u64::MAX) {
        return;
    }
    let mut response_wire = [0_u8; 32];
    let _ = stream::take_write(&mut invocation, &mut response_wire);
}
