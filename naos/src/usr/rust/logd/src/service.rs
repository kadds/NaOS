//! NaOS Tokio service for `logd`: serves `LogService` (`naos://system/log`),
//! `LogAdmin` (`naos://system/log/admin`), dynamic tagged `Stream` endpoints,
//! and consumes `KernelLog` (`naos://kernel/log`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use naos_idl::{
    ResourceSlot, ResourceTransferBuilder, kernel_log, log_admin, log_service, stream,
};
use naos_sys as sys;
use servicekit::Context;
use servicekit::memory::MemoryObject;
use servicekit::server::{Request, Response, Server};
use tokio::sync::Notify;

use crate::disk::{DiskWriter, FLUSH_INTERVAL};
use crate::parser::{
    LEVEL_INFO, LEVEL_WARN, LineSplitter, QUERY_FLAG_NONBLOCK, SOURCE_KERNEL,
    SOURCE_USER_STREAM, SOURCE_USER_STRUCTURED, STREAM_KIND_STDERR, STREAM_KIND_STDOUT,
    detect_level, render_line, strip_ansi,
};
use crate::ratelimit::{RateLimitDecision, UnitRateLimiter};
use crate::ring::{DEFAULT_MAX_BYTES, NewRecord, RingStore};

const EINVAL: i64 = -22;
const EIO: i64 = -5;
const ENOMEM: i64 = -12;
const EAGAIN: i64 = -11;

const KERNEL_READ_BUF_BYTES: usize = 64 * 1024;
const KERNEL_LOG_FLAG_NONBLOCK: u64 = 1 << 0;

struct LogdCore {
    ring: RingStore,
    disk: DiskWriter,
    ratelimit: UnitRateLimiter,
    streams: BTreeMap<u64, LineSplitter>,
}

impl LogdCore {
    fn new(per_unit_files: bool) -> Self {
        Self {
            ring: RingStore::new(DEFAULT_MAX_BYTES),
            disk: DiskWriter::default_paths(per_unit_files),
            ratelimit: UnitRateLimiter::default_config(),
            streams: BTreeMap::new(),
        }
    }

    fn ingest_user_record(
        &mut self,
        timestamp_us: u64,
        pid: u32,
        level: u8,
        source: u8,
        unit: &str,
        message: String,
        now: Instant,
    ) -> bool {
        match self.ratelimit.check(unit, timestamp_us) {
            RateLimitDecision::Allow => {}
            RateLimitDecision::AllowWithNotice { suppressed } => {
                let notice = format!(
                    "[logd] warning: unit '{unit}' rate-limited ({suppressed} record(s) suppressed)"
                );
                self.push_user_unrated(
                    timestamp_us,
                    0,
                    LEVEL_WARN,
                    SOURCE_USER_STRUCTURED,
                    "logd",
                    notice,
                    now,
                );
            }
            RateLimitDecision::SuppressWithWarning => {
                self.ring.record_unit_dropped(unit, 1);
                let notice = format!(
                    "[logd] warning: unit '{unit}' exceeded rate limit; suppressing excess records"
                );
                self.push_user_unrated(
                    timestamp_us,
                    0,
                    LEVEL_WARN,
                    SOURCE_USER_STRUCTURED,
                    "logd",
                    notice,
                    now,
                );
                return false;
            }
            RateLimitDecision::Suppress => {
                self.ring.record_unit_dropped(unit, 1);
                return false;
            }
        }
        self.push_user_unrated(timestamp_us, pid, level, source, unit, message, now)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_user_unrated(
        &mut self,
        timestamp_us: u64,
        pid: u32,
        level: u8,
        source: u8,
        unit: &str,
        message: String,
        now: Instant,
    ) -> bool {
        let rendered = render_line(timestamp_us, pid, level, source, unit, &message, false);
        let retained = self
            .ring
            .push(NewRecord {
                timestamp_us,
                pid,
                level,
                source,
                unit: unit.to_string(),
                message,
            })
            .is_some();
        if retained {
            self.disk.write_system(unit, rendered.as_bytes(), now);
        }
        retained
    }

    fn ingest_kernel_line(&mut self, line: &str, timestamp_us: u64, now: Instant) -> bool {
        let clean = line.trim_end_matches(&['\r', '\n'][..]);
        if clean.is_empty() {
            return false;
        }
        let level = detect_level(clean, LEVEL_INFO);
        let mut disk_line = String::with_capacity(clean.len() + 1);
        disk_line.push_str(clean);
        disk_line.push('\n');
        self.disk.write_kernel(disk_line.as_bytes(), now);
        self.ring
            .push(NewRecord {
                timestamp_us,
                pid: 0,
                level,
                source: SOURCE_KERNEL,
                unit: String::from("kernel"),
                message: clean.to_string(),
            })
            .is_some()
    }
}

async fn respond_error(request: Request, code: i64) {
    let response = Response::error(&request, code);
    let _ = request.respond(response).await;
}

async fn respond_ok(request: Request, payload: Vec<u8>) {
    let response = Response::success(&request, payload);
    let _ = request.respond(response).await;
}

async fn kernel_collector_task(
    sdir: sys::Handle,
    core: Arc<Mutex<LogdCore>>,
    notify: Arc<Notify>,
) {
    let endpoint = match servicekit::resolve_service(sdir, servicekit::uri::KERNEL_LOG) {
        Ok(ep) => ep,
        Err(_) => return,
    };
    let buffer = match MemoryObject::new(KERNEL_READ_BUF_BYTES) {
        Ok(buf) => buf,
        Err(_) => return,
    };

    let mut cursor: u64 = 0;
    let mut nonblock = true;
    let mut request_wire = [0u8; kernel_log::READ_REQUEST_HEADER_BYTES];
    let mut response_wire = [0u8; kernel_log::READ_RESPONSE_HEADER_BYTES];

    loop {
        let mut resources = ResourceTransferBuilder::new();
        let Ok(slot) = resources.push_duplicate(buffer.as_handle()) else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let flags = if nonblock { KERNEL_LOG_FLAG_NONBLOCK } else { 0 };
        let req = kernel_log::read_request {
            cursor,
            size: KERNEL_READ_BUF_BYTES as u64,
            flags,
            min_level: 0,
            buffer: slot,
        };
        let Ok(mut inv) = kernel_log::submit_read(&endpoint, &req, resources, &mut request_wire, 0)
        else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let _ = servicekit::wait_ready_async(&[inv.get()], None).await;
        let reply = match kernel_log::take_read(&mut inv, &mut response_wire) {
            Ok(v) => v,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };

        cursor = reply.next_cursor;
        let len = (reply.count as usize).min(KERNEL_READ_BUF_BYTES);
        let dropped = reply.dropped;

        if len == 0 && dropped == 0 {
            if nonblock {
                // Finished draining initial history; flush /var/log/dmesg promptly and switch to blocking follow.
                if let Ok(mut guard) = core.lock() {
                    let _ = guard.disk.flush_all(Instant::now());
                }
                nonblock = false;
            }
            continue;
        }

        let ts = servicekit::monotonic_ticks();
        let now = Instant::now();
        let chunk = if len > 0 {
            match naos_memory::map_read(buffer.as_handle(), len) {
                Ok(mapped) => mapped.as_slice()[..len].to_vec(),
                Err(_) => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let mut any_new = false;

        if let Ok(mut guard) = core.lock() {
            if dropped > 0 {
                let warn_line = format!(
                    "[logd] warning: {dropped} kernel log record(s) dropped before ingestion"
                );
                any_new |= guard.ingest_kernel_line(&warn_line, ts, now);
            }
            if !chunk.is_empty() {
                let text = String::from_utf8_lossy(&chunk);
                for line in text.split('\n') {
                    if !line.is_empty() {
                        any_new |= guard.ingest_kernel_line(line, ts, now);
                    }
                }
            }
        }
        if any_new {
            notify.notify_waiters();
        }
    }
}

async fn handle_stream_request(
    request: Request,
    core: &Arc<Mutex<LogdCore>>,
    notify: &Arc<Notify>,
) {
    let Some(target) = request.target else {
        respond_error(request, EINVAL).await;
        return;
    };
    let resource_id = target.resource_id;

    match request.method_id {
        stream::METHOD_WRITE => {
            let Ok(req) = stream::decode_write_request(&request.payload) else {
                respond_error(request, EINVAL).await;
                return;
            };
            let size = (req.size as usize).min(65536);
            let data = if size == 0 {
                Vec::new()
            } else {
                match request.with_read_memory(req.buffer, 0, size, |slice| slice.to_vec()) {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        respond_error(request, EIO).await;
                        return;
                    }
                }
            };
            ingest_stream_bytes(core, notify, resource_id, &data);
            let resp = stream::write_response { count: size as u64 };
            let mut wire = [0u8; stream::WRITE_RESPONSE_HEADER_BYTES];
            match stream::encode_write_response(&resp, &mut wire) {
                Ok(n) => respond_ok(request, wire[..n].to_vec()).await,
                Err(_) => respond_error(request, EIO).await,
            }
        }
        stream::METHOD_WRITEV => {
            let Ok(req) = stream::decode_writev_request(&request.payload) else {
                respond_error(request, EINVAL).await;
                return;
            };
            let seg_count = (req.layout.segment_count as usize).min(16);
            let mut total: usize = 0;
            for i in 0..seg_count {
                total = total.saturating_add(req.layout.lengths[i] as usize);
            }
            let size = total.min(req.size as usize).min(65536);
            let data = if size == 0 {
                Vec::new()
            } else {
                match request.with_read_memory(req.buffer, 0, size, |slice| slice.to_vec()) {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        respond_error(request, EIO).await;
                        return;
                    }
                }
            };
            ingest_stream_bytes(core, notify, resource_id, &data);
            let resp = stream::writev_response { count: size as u64 };
            let mut wire = [0u8; stream::WRITEV_RESPONSE_HEADER_BYTES];
            match stream::encode_writev_response(&resp, &mut wire) {
                Ok(n) => respond_ok(request, wire[..n].to_vec()).await,
                Err(_) => respond_error(request, EIO).await,
            }
        }
        stream::METHOD_READ => {
            let resp = stream::read_response { count: 0 };
            let mut wire = [0u8; stream::READ_RESPONSE_HEADER_BYTES];
            match stream::encode_read_response(&resp, &mut wire) {
                Ok(n) => respond_ok(request, wire[..n].to_vec()).await,
                Err(_) => respond_error(request, EIO).await,
            }
        }
        stream::METHOD_READV => {
            let resp = stream::readv_response { count: 0 };
            let mut wire = [0u8; stream::READV_RESPONSE_HEADER_BYTES];
            match stream::encode_readv_response(&resp, &mut wire) {
                Ok(n) => respond_ok(request, wire[..n].to_vec()).await,
                Err(_) => respond_error(request, EIO).await,
            }
        }
        _ => respond_error(request, EINVAL).await,
    }
}

fn ingest_stream_bytes(
    core: &Arc<Mutex<LogdCore>>,
    notify: &Arc<Notify>,
    resource_id: u64,
    data: &[u8],
) {
    if data.is_empty() {
        return;
    }
    let ts = servicekit::monotonic_ticks();
    let now = Instant::now();
    let mut any_new = false;
    if let Ok(mut guard) = core.lock() {
        let parsed = if let Some(splitter) = guard.streams.get_mut(&resource_id) {
            let unit = splitter.unit.clone();
            let pid = splitter.pid;
            let lines = splitter.push_bytes(data);
            Some((unit, pid, lines))
        } else {
            None
        };
        if let Some((unit, pid, lines)) = parsed {
            for line in lines {
                let msg = if line.truncated {
                    format!("{} [truncated]", line.text)
                } else {
                    line.text
                };
                any_new |= guard.ingest_user_record(
                    ts,
                    pid,
                    line.level,
                    SOURCE_USER_STREAM,
                    &unit,
                    msg,
                    now,
                );
            }
        }
    }
    if any_new {
        notify.notify_waiters();
    }
}

fn handle_closed_streams(
    closed: Vec<naos_idl::transport::ResourceDescriptor>,
    core: &Arc<Mutex<LogdCore>>,
    notify: &Arc<Notify>,
) {
    if closed.is_empty() {
        return;
    }
    let ts = servicekit::monotonic_ticks();
    let now = Instant::now();
    let mut any_new = false;
    if let Ok(mut guard) = core.lock() {
        for desc in closed {
            if let Some(mut splitter) = guard.streams.remove(&desc.resource_id) {
                if let Some(line) = splitter.flush_eof() {
                    let msg = if line.truncated {
                        format!("{} [truncated]", line.text)
                    } else {
                        line.text
                    };
                    any_new |= guard.ingest_user_record(
                        ts,
                        splitter.pid,
                        line.level,
                        SOURCE_USER_STREAM,
                        &splitter.unit,
                        msg,
                        now,
                    );
                }
            }
        }
    }
    if any_new {
        notify.notify_waiters();
    }
}

async fn finish_query_response(
    request: Request,
    buffer_slot: ResourceSlot,
    next_cursor: u64,
    data: &[u8],
    dropped: u64,
) {
    if !data.is_empty() {
        match request.with_write_memory(buffer_slot, 0, data.len(), |dst| {
            dst.copy_from_slice(data);
            Ok(())
        }) {
            Ok(Ok(())) => {}
            _ => {
                respond_error(request, EIO).await;
                return;
            }
        }
    }
    let resp = log_service::query_response {
        next_cursor,
        count: data.len() as u64,
        dropped,
    };
    let mut wire = [0u8; log_service::QUERY_RESPONSE_HEADER_BYTES];
    match log_service::encode_query_response(&resp, &mut wire) {
        Ok(n) => respond_ok(request, wire[..n].to_vec()).await,
        Err(_) => respond_error(request, EIO).await,
    }
}

async fn handle_log_service_request(
    server: &mut Server,
    request: Request,
    core: &Arc<Mutex<LogdCore>>,
    notify: &Arc<Notify>,
) {
    match request.method_id {
        log_service::METHOD_OPEN_STREAM => {
            let Ok(req) = log_service::decode_open_stream_request(&request.payload) else {
                respond_error(request, EINVAL).await;
                return;
            };
            if req.stream_kind != STREAM_KIND_STDOUT && req.stream_kind != STREAM_KIND_STDERR {
                respond_error(request, EINVAL).await;
                return;
            }
            let Ok(unit_str) = core::str::from_utf8(req.unit) else {
                respond_error(request, EINVAL).await;
                return;
            };
            let unit = if unit_str.is_empty() {
                String::from("unknown")
            } else {
                unit_str.to_string()
            };
            let default_level = if req.default_level <= 5 {
                req.default_level
            } else if req.stream_kind == STREAM_KIND_STDERR {
                LEVEL_WARN
            } else {
                LEVEL_INFO
            };
            let resource = match server.create_endpoint(
                &stream::protocol_descriptor(),
                sys::BINDING_CLIENT_END,
                stream::PROTOCOL_SCOPE,
                sys::PROTOCOL_RIGHT_INVOKE,
                stream::validate_request_transport_resources,
            ) {
                Ok(r) => r,
                Err(_) => {
                    respond_error(request, ENOMEM).await;
                    return;
                }
            };
            let resource_id = resource.descriptor().resource_id;
            if let Ok(mut guard) = core.lock() {
                guard.streams.insert(
                    resource_id,
                    LineSplitter::new(unit, req.pid, req.stream_kind, default_level),
                );
            }
            let resp = log_service::open_stream_response {
                stream: ResourceSlot::new(0).expect("slot 0"),
            };
            let mut wire = [0u8; log_service::OPEN_STREAM_RESPONSE_HEADER_BYTES];
            let Ok(n) = log_service::encode_open_stream_response(&resp, &mut wire) else {
                respond_error(request, EIO).await;
                return;
            };
            let mut response = Response::success(&request, wire[..n].to_vec());
            response.push_resource(resource);
            let _ = request.respond(response).await;
        }
        log_service::METHOD_EMIT => {
            let Ok(req) = log_service::decode_emit_request(&request.payload) else {
                respond_error(request, EINVAL).await;
                return;
            };
            let unit_len = (req.unit_len as usize).min(req.unit.len());
            let Ok(unit_str) = core::str::from_utf8(&req.unit[..unit_len]) else {
                respond_error(request, EINVAL).await;
                return;
            };
            if unit_str.is_empty() {
                respond_error(request, EINVAL).await;
                return;
            }
            let cleaned = strip_ansi(req.message);
            let msg = String::from_utf8_lossy(&cleaned).into_owned();
            let ts = servicekit::monotonic_ticks();
            let now = Instant::now();
            let admitted = if let Ok(mut guard) = core.lock() {
                guard.ingest_user_record(
                    ts,
                    req.pid,
                    req.level,
                    SOURCE_USER_STRUCTURED,
                    unit_str,
                    msg,
                    now,
                )
            } else {
                false
            };
            if admitted {
                notify.notify_waiters();
                let resp = log_service::emit_response {};
                let mut wire = [0u8; log_service::EMIT_RESPONSE_HEADER_BYTES];
                match log_service::encode_emit_response(&resp, &mut wire) {
                    Ok(n) => respond_ok(request, wire[..n].to_vec()).await,
                    Err(_) => respond_error(request, EIO).await,
                }
            } else {
                respond_error(request, EAGAIN).await;
            }
        }
        log_service::METHOD_QUERY => {
            let Ok(req) = log_service::decode_query_request(&request.payload) else {
                respond_error(request, EINVAL).await;
                return;
            };
            let Ok(unit_filter) = core::str::from_utf8(req.unit_filter) else {
                respond_error(request, EINVAL).await;
                return;
            };
            let max_bytes = (req.size as usize).min(65536);
            let nonblock = (req.flags & QUERY_FLAG_NONBLOCK) != 0;
            let unit_filter_owned = unit_filter.to_string();
            let buffer_slot = req.buffer;
            let flags = req.flags;
            let min_level = req.min_level;
            let source_filter = req.source_filter;
            let cursor = req.cursor;

            let initial = if let Ok(guard) = core.lock() {
                guard.ring.query(
                    cursor,
                    max_bytes,
                    flags,
                    min_level,
                    source_filter,
                    &unit_filter_owned,
                )
            } else {
                respond_error(request, EIO).await;
                return;
            };

            if !initial.data.is_empty() || initial.dropped > 0 || nonblock {
                finish_query_response(
                    request,
                    buffer_slot,
                    initial.next_cursor,
                    &initial.data,
                    initial.dropped,
                )
                .await;
                return;
            }

            // Blocking follow mode: spawn a task that waits for new records or cancellation.
            let core_clone = Arc::clone(core);
            let notify_clone = Arc::clone(notify);
            let mut wait_cursor = initial.next_cursor;
            tokio::spawn(async move {
                loop {
                    if request.responder_cancelled() {
                        return;
                    }
                    let notified = notify_clone.notified();
                    tokio::pin!(notified);

                    // Re-check after registering the notification to avoid lost wakeups.
                    let check = if let Ok(guard) = core_clone.lock() {
                        guard.ring.query(
                            wait_cursor,
                            max_bytes,
                            flags,
                            min_level,
                            source_filter,
                            &unit_filter_owned,
                        )
                    } else {
                        respond_error(request, EIO).await;
                        return;
                    };
                    wait_cursor = check.next_cursor;
                    if !check.data.is_empty() || check.dropped > 0 {
                        finish_query_response(
                            request,
                            buffer_slot,
                            check.next_cursor,
                            &check.data,
                            check.dropped,
                        )
                        .await;
                        return;
                    }

                    tokio::select! {
                        _ = &mut notified => {}
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    }
                }
            });
        }
        log_service::METHOD_LIST_UNITS => {
            let summaries = if let Ok(guard) = core.lock() {
                guard.ring.list_units()
            } else {
                respond_error(request, EIO).await;
                return;
            };
            let mut wire_units = Vec::with_capacity(summaries.len());
            for u in summaries {
                let mut arr = [0u8; 32];
                let bytes = u.unit.as_bytes();
                let len = bytes.len().min(32);
                arr[..len].copy_from_slice(&bytes[..len]);
                wire_units.push(log_service::LogUnitSummary {
                    record_count: u.record_count,
                    dropped_count: u.dropped_count,
                    last_sequence: u.last_sequence,
                    min_level: u.min_level,
                    unit_len: len as u8,
                    unit: arr,
                });
            }
            let resp = log_service::list_units_response { units: wire_units };
            let mut wire = vec![0u8; 4096];
            match log_service::encode_list_units_response(&resp, &mut wire) {
                Ok(n) => respond_ok(request, wire[..n].to_vec()).await,
                Err(_) => respond_error(request, EIO).await,
            }
        }
        log_service::METHOD_GET_STATS => {
            let (rs, ds) = if let Ok(guard) = core.lock() {
                (guard.ring.stats(), guard.disk.stats())
            } else {
                respond_error(request, EIO).await;
                return;
            };
            let resp = log_service::get_stats_response {
                oldest_sequence: rs.oldest_sequence,
                committed_sequence: rs.committed_sequence,
                retained_records: rs.retained_records,
                total_dropped: rs.total_dropped,
                kernel_bytes_written: ds.kernel_bytes_written,
                system_bytes_written: ds.system_bytes_written,
                disk_write_errors: ds.disk_write_errors,
                disk_healthy: if ds.disk_healthy { 1 } else { 0 },
            };
            let mut wire = [0u8; log_service::GET_STATS_RESPONSE_HEADER_BYTES];
            match log_service::encode_get_stats_response(&resp, &mut wire) {
                Ok(n) => respond_ok(request, wire[..n].to_vec()).await,
                Err(_) => respond_error(request, EIO).await,
            }
        }
        _ => respond_error(request, EINVAL).await,
    }
}

async fn handle_log_admin_request(request: Request, core: &Arc<Mutex<LogdCore>>) {
    match request.method_id {
        log_admin::METHOD_ROTATE => {
            let Ok(req) = log_admin::decode_rotate_request(&request.payload) else {
                respond_error(request, EINVAL).await;
                return;
            };
            if req.target > 2 {
                respond_error(request, EINVAL).await;
                return;
            }
            let res = if let Ok(mut guard) = core.lock() {
                guard.disk.rotate(req.target, Instant::now())
            } else {
                Err(std::io::Error::other("lock poisoned"))
            };
            match res {
                Ok(()) => {
                    let resp = log_admin::rotate_response {};
                    let mut wire = [0u8; log_admin::ROTATE_RESPONSE_HEADER_BYTES];
                    match log_admin::encode_rotate_response(&resp, &mut wire) {
                        Ok(n) => respond_ok(request, wire[..n].to_vec()).await,
                        Err(_) => respond_error(request, EIO).await,
                    }
                }
                Err(_) => respond_error(request, EIO).await,
            }
        }
        log_admin::METHOD_FLUSH => {
            let res = if let Ok(mut guard) = core.lock() {
                guard.disk.flush_all(Instant::now())
            } else {
                Err(std::io::Error::other("lock poisoned"))
            };
            match res {
                Ok(()) => {
                    let resp = log_admin::flush_response {};
                    let mut wire = [0u8; log_admin::FLUSH_RESPONSE_HEADER_BYTES];
                    match log_admin::encode_flush_response(&resp, &mut wire) {
                        Ok(n) => respond_ok(request, wire[..n].to_vec()).await,
                        Err(_) => respond_error(request, EIO).await,
                    }
                }
                Err(_) => respond_error(request, EIO).await,
            }
        }
        log_admin::METHOD_SET_LEVEL => {
            let Ok(req) = log_admin::decode_set_level_request(&request.payload) else {
                respond_error(request, EINVAL).await;
                return;
            };
            if req.min_level > 5 {
                respond_error(request, EINVAL).await;
                return;
            }
            let Ok(unit) = core::str::from_utf8(req.unit) else {
                respond_error(request, EINVAL).await;
                return;
            };
            if let Ok(mut guard) = core.lock() {
                let target = if unit.is_empty() { None } else { Some(unit) };
                guard.ring.set_level(target, req.min_level);
            }
            let resp = log_admin::set_level_response {};
            let mut wire = [0u8; log_admin::SET_LEVEL_RESPONSE_HEADER_BYTES];
            match log_admin::encode_set_level_response(&resp, &mut wire) {
                Ok(n) => respond_ok(request, wire[..n].to_vec()).await,
                Err(_) => respond_error(request, EIO).await,
            }
        }
        _ => respond_error(request, EINVAL).await,
    }
}

pub async fn run(context: Context) -> i64 {
    if let Some((root_raw, cwd_raw)) = servicekit::take_root_and_current() {
        let _ = std::os::naos::init_fs(root_raw, cwd_raw);
    }

    let directory = context.service_directory();
    let sdir_raw = context.service_directory_handle();

    let per_unit_files = std::env::var("LOGD_PER_UNIT_FILES")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let core = Arc::new(Mutex::new(LogdCore::new(per_unit_files)));
    let notify = Arc::new(Notify::new());

    let mut log_server = match Server::publish(
        &directory,
        servicekit::uri::SYSTEM_LOG,
        &log_service::protocol_descriptor(),
        log_service::validate_request_transport_resources,
    )
    .await
    {
        Ok(s) => s,
        Err(_) => return 1,
    };

    let mut admin_server = match Server::publish(
        &directory,
        servicekit::uri::SYSTEM_LOG_ADMIN,
        &log_admin::protocol_descriptor(),
        log_admin::validate_request_transport_resources,
    )
    .await
    {
        Ok(s) => s,
        Err(_) => return 1,
    };

    let collector = kernel_collector_task(
        sdir_raw,
        Arc::clone(&core),
        Arc::clone(&notify),
    );
    tokio::pin!(collector);
    let mut collector_done = false;

    let mut flush_tick = tokio::time::interval(FLUSH_INTERVAL);
    flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = &mut collector, if !collector_done => {
                collector_done = true;
            }
            res = log_server.next() => {
                let closed = log_server.take_closed_resources();
                handle_closed_streams(closed, &core, &notify);
                match res {
                    Ok(request) => {
                        if request.protocol_uuid == stream::PROTOCOL_UUID {
                            handle_stream_request(request, &core, &notify).await;
                        } else if request.protocol_uuid == log_service::PROTOCOL_UUID {
                            handle_log_service_request(&mut log_server, request, &core, &notify).await;
                        } else {
                            respond_error(request, EINVAL).await;
                        }
                    }
                    Err(_) => break,
                }
            }
            res = admin_server.next() => {
                match res {
                    Ok(request) => {
                        if request.protocol_uuid == log_admin::PROTOCOL_UUID {
                            handle_log_admin_request(request, &core).await;
                        } else {
                            respond_error(request, EINVAL).await;
                        }
                    }
                    Err(_) => break,
                }
            }
            _ = flush_tick.tick() => {
                if let Ok(mut guard) = core.lock() {
                    guard.disk.flush_due(Instant::now());
                }
            }
        }
    }

    if let Ok(mut guard) = core.lock() {
        let _ = guard.disk.flush_all(Instant::now());
    }
    0
}
