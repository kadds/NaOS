//! `LogService` and `LogAdmin` client abstraction + NaOS implementation.

use std::io::Write;

use crate::cli::CliOptions;
use crate::format::{StatsSummary, TailLineBuffer, UnitRow, format_dropped_warning};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueryOutcome {
    Chunk {
        next_cursor: u64,
        len: usize,
        dropped: u64,
    },
    Interrupted,
}

pub trait LogServiceClient {
    #[allow(clippy::too_many_arguments)]
    fn query_chunk(
        &mut self,
        cursor: u64,
        nonblock: bool,
        color: bool,
        min_level: u8,
        source_filter: u8,
        unit_filter: &str,
        out: &mut Vec<u8>,
    ) -> Result<QueryOutcome, String>;

    #[allow(dead_code)]
    fn list_units(&mut self) -> Result<Vec<UnitRow>, String>;
    #[allow(dead_code)]
    fn get_stats(&mut self) -> Result<StatsSummary, String>;
}

fn write_stdout<W: Write>(stdout: &mut W, data: &[u8]) -> Result<bool, String> {
    match stdout.write_all(data) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(format!("write stdout failed: {e}")),
    }
}

fn flush_stdout<W: Write>(stdout: &mut W) -> Result<bool, String> {
    match stdout.flush() {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(format!("flush stdout failed: {e}")),
    }
}

pub fn pump_query<C, W, E>(
    client: &mut C,
    opts: &CliOptions,
    use_color: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<(), String>
where
    C: LogServiceClient,
    W: Write,
    E: Write,
{
    let mut cursor = 0u64;
    let mut buf = Vec::with_capacity(64 * 1024);
    let mut tail = opts.lines.map(TailLineBuffer::new);
    let source_filter: u8 = if opts.kernel_only { 1 } else { 0 };
    let unit_filter = opts.unit.as_deref().unwrap_or("");

    // Phase 1: Drain currently retained records non-blockingly.
    loop {
        buf.clear();
        match client.query_chunk(
            cursor,
            true,
            use_color,
            opts.min_level as u8,
            source_filter,
            unit_filter,
            &mut buf,
        )? {
            QueryOutcome::Interrupted => return Ok(()),
            QueryOutcome::Chunk {
                next_cursor,
                len,
                dropped,
            } => {
                if dropped > 0 {
                    let msg = format_dropped_warning(dropped);
                    let _ = stderr.write_all(msg.as_bytes());
                    let _ = stderr.flush();
                }
                cursor = next_cursor;
                if len == 0 {
                    break;
                }
                if let Some(ref mut t) = tail {
                    t.push_chunk(&buf[..len]);
                } else if !write_stdout(stdout, &buf[..len])? {
                    return Ok(());
                }
            }
        }
    }

    if let Some(ref mut t) = tail {
        match t.drain_into(stdout) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
            Err(e) => return Err(format!("write stdout failed: {e}")),
        }
    }
    if !flush_stdout(stdout)? {
        return Ok(());
    }

    if !opts.follow {
        return Ok(());
    }

    // Phase 2: Blocking follow until interrupted.
    loop {
        buf.clear();
        match client.query_chunk(
            cursor,
            false,
            use_color,
            opts.min_level as u8,
            source_filter,
            unit_filter,
            &mut buf,
        )? {
            QueryOutcome::Interrupted => break,
            QueryOutcome::Chunk {
                next_cursor,
                len,
                dropped,
            } => {
                if dropped > 0 {
                    let msg = format_dropped_warning(dropped);
                    let _ = stderr.write_all(msg.as_bytes());
                    let _ = stderr.flush();
                }
                cursor = next_cursor;
                if len > 0 && (!write_stdout(stdout, &buf[..len])? || !flush_stdout(stdout)?) {
                    break;
                }
            }
        }
    }

    Ok(())
}

#[cfg(target_os = "naos")]
pub mod naos_client {
    use naos_idl::{
        ProtocolClientEndpoint, ResourceTransferBuilder, log_admin, log_service, service_directory,
    };
    use naos_memory::MappedMemory;
    use naos_sys as sys;
    use servicekit::memory::MemoryObject;

    use super::{LogServiceClient, QueryOutcome};
    use crate::format::{StatsSummary, UnitRow, query_flags};

    const BUFFER_SIZE: usize = 64 * 1024;

    fn create_interrupt_signalfd() -> sys::Handle {
        unsafe {
            let mut mask: u64 =
                (1u64 << (sys::SIGINT as u32)) | (1u64 << (sys::SIGTERM as u32));
            let _ = sys::_s_sigmask(
                sys::SIGOPT_SET,
                core::ptr::null_mut(),
                &mut mask,
                core::ptr::null_mut(),
            );

            let mut handle = sys::HANDLE_INVALID;
            let status = sys::_na_signalfd_create(
                sys::HANDLE_INVALID,
                &mask,
                sys::SIGNALFD_FLAG_NONBLOCK | sys::SIGNALFD_FLAG_CLOEXEC,
                &mut handle,
            );
            if status == sys::STATUS_OK {
                handle
            } else {
                sys::HANDLE_INVALID
            }
        }
    }

    fn wait_invocation_or_signal(
        inv_handle: sys::Handle,
        sig_handle: sys::Handle,
    ) -> Result<bool, String> {
        if sig_handle != sys::HANDLE_INVALID {
            let handles = [inv_handle, sig_handle];
            let ev = servicekit::wait_ready(&handles, None)
                .map_err(|e| format!("wait_ready failed: {e:?}"))?;
            if ev.index == 1 {
                unsafe {
                    let _ = sys::_na_invocation_cancel(inv_handle);
                    let mut info = sys::Siginfo::default();
                    let _ = sys::_na_signalfd_read(sig_handle, &mut info);
                }
                return Ok(true);
            }
            return Ok(false);
        }
        if !servicekit::wait_for_completion(inv_handle, 30_000_000) {
            return Err(String::from("timed out waiting for logd response"));
        }
        Ok(false)
    }

    fn connect_listener(
        sdir: sys::Handle,
        uri: &str,
        desc: &sys::ProtocolDescriptor,
        requested_rights: u64,
    ) -> Result<ProtocolClientEndpoint, String> {
        let mut dup = sys::HANDLE_INVALID;
        let status = unsafe { sys::_na_handle_duplicate(sdir, 0, &mut dup) };
        if status != sys::STATUS_OK {
            return Err(format!("duplicate service directory failed: {status}"));
        }
        let directory = unsafe { ProtocolClientEndpoint::from_raw(dup) };
        let req = service_directory::connect_request {
            expected_uuid: desc.uuid.bytes,
            requested_rights,
            requested_revision: desc.revision,
            requested_features: desc.features,
            uri,
        };
        let mut req_wire = vec![0u8; service_directory::CONNECT_REQUEST_HEADER_BYTES + uri.len()];
        let mut inv = service_directory::submit_connect(
            &directory,
            &req,
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        )
        .map_err(|e| format!("connect {uri} submit failed: {e:?}"))?;
        if !servicekit::wait_for_completion(inv.get(), 10_000_000) {
            return Err(format!("timed out connecting to {uri}"));
        }
        let mut resp_wire = [0u8; 128];
        let (reply, mut resources) = service_directory::take_connect(&mut inv, &mut resp_wire)
            .map_err(|e| format!("cannot connect {uri}: {e:?}"))?;
        let handle = resources
            .take(reply.client)
            .ok_or_else(|| format!("connect {uri} returned invalid handle"))?;
        Ok(unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) })
    }

    pub struct NaosLogClient {
        endpoint: ProtocolClientEndpoint,
        buffer: MemoryObject,
        mapped: MappedMemory,
        sig_handle: sys::Handle,
    }

    impl NaosLogClient {
        pub fn connect(sdir: sys::Handle, install_signal_watch: bool) -> Result<Self, String> {
            let endpoint = connect_listener(
                sdir,
                servicekit::uri::SYSTEM_LOG,
                &log_service::protocol_descriptor(),
                sys::PROTOCOL_RIGHT_INVOKE,
            )?;
            let buffer = MemoryObject::new(BUFFER_SIZE)
                .map_err(|e| format!("cannot allocate log buffer: {e:?}"))?;
            let mapped = naos_memory::map_read(buffer.as_handle(), BUFFER_SIZE)
                .map_err(|e| format!("cannot map log buffer: {e:?}"))?;
            let sig_handle = if install_signal_watch {
                create_interrupt_signalfd()
            } else {
                sys::HANDLE_INVALID
            };
            Ok(Self {
                endpoint,
                buffer,
                mapped,
                sig_handle,
            })
        }
    }

    impl Drop for NaosLogClient {
        fn drop(&mut self) {
            if self.sig_handle != sys::HANDLE_INVALID {
                unsafe {
                    let _ = sys::_na_handle_close(self.sig_handle);
                }
            }
        }
    }

    impl LogServiceClient for NaosLogClient {
        fn query_chunk(
            &mut self,
            cursor: u64,
            nonblock: bool,
            color: bool,
            min_level: u8,
            source_filter: u8,
            unit_filter: &str,
            out: &mut Vec<u8>,
        ) -> Result<QueryOutcome, String> {
            let mut resources = ResourceTransferBuilder::new();
            let slot = resources
                .push_duplicate(self.buffer.as_handle())
                .map_err(|e| format!("push buffer failed: {e:?}"))?;
            let unit_bytes = unit_filter.as_bytes();
            let req = log_service::query_request {
                cursor,
                size: BUFFER_SIZE as u64,
                flags: query_flags(nonblock, color),
                min_level,
                source_filter,
                unit_filter: unit_bytes,
                buffer: slot,
            };
            let mut req_wire = vec![0u8; log_service::QUERY_REQUEST_HEADER_BYTES + unit_bytes.len()];
            let mut inv = log_service::submit_query(&self.endpoint, &req, resources, &mut req_wire, 0)
                .map_err(|e| format!("LogService.query submit failed: {e:?}"))?;
            if wait_invocation_or_signal(inv.get(), self.sig_handle)? {
                return Ok(QueryOutcome::Interrupted);
            }
            let mut resp_wire = [0u8; log_service::QUERY_RESPONSE_HEADER_BYTES];
            let reply = log_service::take_query(&mut inv, &mut resp_wire)
                .map_err(|e| format!("LogService.query failed: {e:?}"))?;
            let len = (reply.count as usize).min(BUFFER_SIZE);
            if len > 0 {
                out.extend_from_slice(&self.mapped.as_slice()[..len]);
            }
            Ok(QueryOutcome::Chunk {
                next_cursor: reply.next_cursor,
                len,
                dropped: reply.dropped,
            })
        }

        fn list_units(&mut self) -> Result<Vec<UnitRow>, String> {
            let req = log_service::list_units_request {};
            let mut req_wire = [0u8; log_service::LIST_UNITS_REQUEST_HEADER_BYTES];
            let mut inv = log_service::submit_list_units(
                &self.endpoint,
                &req,
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            )
            .map_err(|e| format!("LogService.list_units submit failed: {e:?}"))?;
            let _ = wait_invocation_or_signal(inv.get(), sys::HANDLE_INVALID)?;
            let mut resp_wire = vec![0u8; 4096];
            let reply = log_service::take_list_units(&mut inv, &mut resp_wire)
                .map_err(|e| format!("LogService.list_units failed: {e:?}"))?;
            let mut rows = Vec::with_capacity(reply.units.len());
            for u in reply.units {
                let len = (u.unit_len as usize).min(u.unit.len());
                let name = String::from_utf8_lossy(&u.unit[..len]).into_owned();
                rows.push(UnitRow {
                    unit: name,
                    record_count: u.record_count,
                    dropped_count: u.dropped_count,
                    last_sequence: u.last_sequence,
                    min_level: u.min_level,
                });
            }
            Ok(rows)
        }

        fn get_stats(&mut self) -> Result<StatsSummary, String> {
            let req = log_service::get_stats_request {};
            let mut req_wire = [0u8; log_service::GET_STATS_REQUEST_HEADER_BYTES];
            let mut inv = log_service::submit_get_stats(
                &self.endpoint,
                &req,
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            )
            .map_err(|e| format!("LogService.get_stats submit failed: {e:?}"))?;
            let _ = wait_invocation_or_signal(inv.get(), sys::HANDLE_INVALID)?;
            let mut resp_wire = [0u8; log_service::GET_STATS_RESPONSE_HEADER_BYTES];
            let reply = log_service::take_get_stats(&mut inv, &mut resp_wire)
                .map_err(|e| format!("LogService.get_stats failed: {e:?}"))?;
            Ok(StatsSummary {
                oldest_sequence: reply.oldest_sequence,
                committed_sequence: reply.committed_sequence,
                retained_records: reply.retained_records,
                total_dropped: reply.total_dropped,
                kernel_bytes_written: reply.kernel_bytes_written,
                system_bytes_written: reply.system_bytes_written,
                disk_write_errors: reply.disk_write_errors,
                disk_healthy: reply.disk_healthy,
            })
        }
    }

    pub struct NaosAdminClient {
        endpoint: ProtocolClientEndpoint,
    }

    impl NaosAdminClient {
        pub fn connect(sdir: sys::Handle) -> Result<Self, String> {
            let endpoint = connect_listener(
                sdir,
                servicekit::uri::SYSTEM_LOG_ADMIN,
                &log_admin::protocol_descriptor(),
                sys::PROTOCOL_RIGHT_INVOKE,
            )?;
            Ok(Self { endpoint })
        }

        pub fn rotate(&mut self, target: u8) -> Result<(), String> {
            let req = log_admin::rotate_request { target };
            let mut req_wire = [0u8; log_admin::ROTATE_REQUEST_HEADER_BYTES];
            let mut inv = log_admin::submit_rotate(
                &self.endpoint,
                &req,
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            )
            .map_err(|e| format!("LogAdmin.rotate submit failed: {e:?}"))?;
            let _ = wait_invocation_or_signal(inv.get(), sys::HANDLE_INVALID)?;
            let mut resp_wire = [0u8; log_admin::ROTATE_RESPONSE_HEADER_BYTES];
            let _ = log_admin::take_rotate(&mut inv, &mut resp_wire)
                .map_err(|e| format!("LogAdmin.rotate failed: {e:?}"))?;
            Ok(())
        }

        pub fn flush(&mut self) -> Result<(), String> {
            let req = log_admin::flush_request {};
            let mut req_wire = [0u8; log_admin::FLUSH_REQUEST_HEADER_BYTES];
            let mut inv = log_admin::submit_flush(
                &self.endpoint,
                &req,
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            )
            .map_err(|e| format!("LogAdmin.flush submit failed: {e:?}"))?;
            let _ = wait_invocation_or_signal(inv.get(), sys::HANDLE_INVALID)?;
            let mut resp_wire = [0u8; log_admin::FLUSH_RESPONSE_HEADER_BYTES];
            let _ = log_admin::take_flush(&mut inv, &mut resp_wire)
                .map_err(|e| format!("LogAdmin.flush failed: {e:?}"))?;
            Ok(())
        }

        pub fn set_level(&mut self, min_level: u8, unit: Option<&str>) -> Result<(), String> {
            let unit_bytes = unit.unwrap_or("").as_bytes();
            let req = log_admin::set_level_request {
                min_level,
                unit: unit_bytes,
            };
            let mut req_wire =
                vec![0u8; log_admin::SET_LEVEL_REQUEST_HEADER_BYTES + unit_bytes.len()];
            let mut inv = log_admin::submit_set_level(
                &self.endpoint,
                &req,
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            )
            .map_err(|e| format!("LogAdmin.set_level submit failed: {e:?}"))?;
            let _ = wait_invocation_or_signal(inv.get(), sys::HANDLE_INVALID)?;
            let mut resp_wire = [0u8; log_admin::SET_LEVEL_RESPONSE_HEADER_BYTES];
            let _ = log_admin::take_set_level(&mut inv, &mut resp_wire)
                .map_err(|e| format!("LogAdmin.set_level failed: {e:?}"))?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::parse_args;

    struct FakeClient {
        chunks: Vec<(u64, Vec<u8>, u64)>,
        idx: usize,
    }

    impl LogServiceClient for FakeClient {
        fn query_chunk(
            &mut self,
            cursor: u64,
            _nonblock: bool,
            _color: bool,
            _min_level: u8,
            _source_filter: u8,
            _unit_filter: &str,
            out: &mut Vec<u8>,
        ) -> Result<QueryOutcome, String> {
            if self.idx >= self.chunks.len() {
                return Ok(QueryOutcome::Chunk {
                    next_cursor: cursor,
                    len: 0,
                    dropped: 0,
                });
            }
            let (next_cursor, ref data, dropped) = self.chunks[self.idx];
            self.idx += 1;
            out.extend_from_slice(data);
            Ok(QueryOutcome::Chunk {
                next_cursor,
                len: data.len(),
                dropped,
            })
        }

        fn list_units(&mut self) -> Result<Vec<UnitRow>, String> {
            Ok(Vec::new())
        }

        fn get_stats(&mut self) -> Result<StatsSummary, String> {
            Ok(StatsSummary::default())
        }
    }

    #[test]
    fn pump_query_supports_tail_and_dropped_warning() {
        let mut client = FakeClient {
            chunks: vec![
                (2, b"line1\nline2\n".to_vec(), 3),
                (4, b"line3\nline4\n".to_vec(), 0),
            ],
            idx: 0,
        };
        let opts = parse_args(["-n", "2"]).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        pump_query(&mut client, &opts, false, &mut out, &mut err).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "line3\nline4\n");
        assert!(String::from_utf8(err).unwrap().contains("3 log record(s) dropped"));
    }
}
