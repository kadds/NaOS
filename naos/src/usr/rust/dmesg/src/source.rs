use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::cli::CliOptions;
use crate::format::{TailLineBuffer, format_dropped_warning};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RingInfo {
    pub oldest_sequence: u64,
    pub committed_sequence: u64,
    pub capacity_slots: u64,
    pub retained_slots: u64,
    pub total_dropped: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadOutcome {
    Chunk {
        next_cursor: u64,
        len: usize,
        dropped: u64,
    },
    Interrupted,
}

pub trait LogSource {
    fn read_chunk(
        &mut self,
        cursor: u64,
        nonblock: bool,
        color: bool,
        min_level: u8,
        out: &mut Vec<u8>,
    ) -> Result<ReadOutcome, String>;

    #[allow(dead_code)]
    fn get_info(&mut self) -> Result<RingInfo, String>;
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

pub fn pump_logs<S, W, E>(
    source: &mut S,
    opts: &CliOptions,
    use_color: bool,
    stdout: &mut W,
    stderr: &mut E,
) -> Result<(), String>
where
    S: LogSource,
    W: Write,
    E: Write,
{
    let mut cursor = 0u64;
    let mut buf = Vec::with_capacity(64 * 1024);
    let mut tail = opts.lines.map(TailLineBuffer::new);

    // Phase 1: Drain all currently retained history non-blockingly.
    loop {
        buf.clear();
        match source.read_chunk(cursor, true, use_color, opts.min_level as u8, &mut buf)? {
            ReadOutcome::Interrupted => return Ok(()),
            ReadOutcome::Chunk {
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

    // Phase 2: Follow new records until interrupted.
    loop {
        buf.clear();
        match source.read_chunk(cursor, false, use_color, opts.min_level as u8, &mut buf)? {
            ReadOutcome::Interrupted => break,
            ReadOutcome::Chunk {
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

pub struct FileLogSource {
    path: PathBuf,
    file: File,
    stop_flag: &'static AtomicBool,
}

static NEVER_STOP: AtomicBool = AtomicBool::new(false);

impl FileLogSource {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, String> {
        Self::open_with_stop(path, &NEVER_STOP)
    }

    pub fn open_with_stop(
        path: impl Into<PathBuf>,
        stop_flag: &'static AtomicBool,
    ) -> Result<Self, String> {
        let path = path.into();
        let file =
            File::open(&path).map_err(|e| format!("cannot open '{}': {e}", path.display()))?;
        Ok(Self {
            path,
            file,
            stop_flag,
        })
    }
}

impl LogSource for FileLogSource {
    fn read_chunk(
        &mut self,
        cursor: u64,
        nonblock: bool,
        _color: bool,
        _min_level: u8,
        out: &mut Vec<u8>,
    ) -> Result<ReadOutcome, String> {
        let mut scratch = [0u8; 8192];
        loop {
            if self.stop_flag.load(Ordering::Relaxed) {
                return Ok(ReadOutcome::Interrupted);
            }
            self.file
                .seek(SeekFrom::Start(cursor))
                .map_err(|e| format!("seek '{}' failed: {e}", self.path.display()))?;
            let n = self
                .file
                .read(&mut scratch)
                .map_err(|e| format!("read '{}' failed: {e}", self.path.display()))?;
            if n > 0 {
                out.extend_from_slice(&scratch[..n]);
                return Ok(ReadOutcome::Chunk {
                    next_cursor: cursor + n as u64,
                    len: n,
                    dropped: 0,
                });
            }
            if nonblock {
                return Ok(ReadOutcome::Chunk {
                    next_cursor: cursor,
                    len: 0,
                    dropped: 0,
                });
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn get_info(&mut self) -> Result<RingInfo, String> {
        Err(String::from("ring info is not available for file sources"))
    }
}

#[cfg(target_os = "naos")]
pub mod naos_kernel {
    use naos_idl::{ProtocolClientEndpoint, ResourceTransferBuilder, kernel_log};
    use naos_memory::MappedMemory;
    use naos_sys as sys;
    use servicekit::memory::MemoryObject;

    use super::{LogSource, ReadOutcome, RingInfo};
    use crate::format::read_flags;

    const BUFFER_SIZE: usize = 64 * 1024;

    pub struct KernelLogSource {
        endpoint: ProtocolClientEndpoint,
        buffer: MemoryObject,
        mapped: MappedMemory,
        sig_handle: sys::Handle,
    }

    impl KernelLogSource {
        pub fn connect(sdir: sys::Handle, install_signal_watch: bool) -> Result<Self, String> {
            let endpoint = servicekit::resolve_service(sdir, servicekit::uri::KERNEL_LOG)
                .map_err(|e| format!("cannot resolve {}: {e:?}", servicekit::uri::KERNEL_LOG))?;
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

    impl Drop for KernelLogSource {
        fn drop(&mut self) {
            if self.sig_handle != sys::HANDLE_INVALID {
                unsafe {
                    let _ = sys::_na_handle_close(self.sig_handle);
                }
            }
        }
    }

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

    impl LogSource for KernelLogSource {
        fn read_chunk(
            &mut self,
            cursor: u64,
            nonblock: bool,
            color: bool,
            min_level: u8,
            out: &mut Vec<u8>,
        ) -> Result<ReadOutcome, String> {
            let mut req_wire = [0u8; 64];
            let mut resources = ResourceTransferBuilder::new();
            let slot = resources
                .push_duplicate(self.buffer.as_handle())
                .map_err(|e| format!("attach buffer failed: {e:?}"))?;
            let mut inv = kernel_log::submit_read(
                &self.endpoint,
                &kernel_log::read_request {
                    cursor,
                    size: BUFFER_SIZE as u64,
                    flags: read_flags(nonblock, color),
                    min_level,
                    buffer: slot,
                },
                resources,
                &mut req_wire,
                0,
            )
            .map_err(|e| format!("KernelLog.read submit failed: {e:?}"))?;

            if self.sig_handle != sys::HANDLE_INVALID {
                let handles = [inv.get(), self.sig_handle];
                let ev = servicekit::wait_ready(&handles, None)
                    .map_err(|e| format!("wait_ready failed: {e:?}"))?;
                if ev.index == 1 {
                    unsafe {
                        let _ = sys::_na_invocation_cancel(inv.get());
                        let mut info = sys::Siginfo::default();
                        let _ = sys::_na_signalfd_read(self.sig_handle, &mut info);
                    }
                    return Ok(ReadOutcome::Interrupted);
                }
            } else if !servicekit::wait_for_completion(inv.get(), 30_000_000) {
                return Err(String::from("KernelLog.read timed out"));
            }

            let mut resp_wire = [0u8; 128];
            let resp = match kernel_log::take_read(&mut inv, &mut resp_wire) {
                Ok(resp) => resp,
                Err(naos_idl::CallError::Status(sys::STATUS_INTERRUPTED)) => {
                    return Ok(ReadOutcome::Interrupted);
                }
                Err(naos_idl::CallError::Outcome {
                    protocol_error: -4 | 4,
                    ..
                }) => {
                    return Ok(ReadOutcome::Interrupted);
                }
                Err(e) => return Err(format!("KernelLog.read failed: {e:?}")),
            };

            let len = (resp.count as usize).min(BUFFER_SIZE);
            if len > 0 {
                out.extend_from_slice(&self.mapped.as_slice()[..len]);
            }
            Ok(ReadOutcome::Chunk {
                next_cursor: resp.next_cursor,
                len,
                dropped: resp.dropped,
            })
        }

        fn get_info(&mut self) -> Result<RingInfo, String> {
            let mut req_wire = [0u8; 32];
            let mut inv = kernel_log::submit_get_info(
                &self.endpoint,
                &kernel_log::get_info_request {},
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            )
            .map_err(|e| format!("KernelLog.get_info submit failed: {e:?}"))?;

            if !servicekit::wait_for_completion(inv.get(), 5_000_000) {
                return Err(String::from("KernelLog.get_info timed out"));
            }

            let mut resp_wire = [0u8; 128];
            let resp = kernel_log::take_get_info(&mut inv, &mut resp_wire)
                .map_err(|e| format!("KernelLog.get_info failed: {e:?}"))?;

            Ok(RingInfo {
                oldest_sequence: resp.oldest_sequence,
                committed_sequence: resp.committed_sequence,
                capacity_slots: resp.capacity_slots,
                retained_slots: resp.retained_slots,
                total_dropped: resp.total_dropped,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::CliOptions;

    struct MockSource {
        chunks: Vec<(u64, Vec<u8>, u64)>,
        follow_chunks: Vec<(u64, Vec<u8>, u64)>,
        idx: usize,
        follow_idx: usize,
        seen_cursors: Vec<u64>,
    }

    impl LogSource for MockSource {
        fn read_chunk(
            &mut self,
            cursor: u64,
            nonblock: bool,
            _color: bool,
            _min_level: u8,
            out: &mut Vec<u8>,
        ) -> Result<ReadOutcome, String> {
            self.seen_cursors.push(cursor);
            if nonblock {
                if self.idx < self.chunks.len() {
                    let (next, ref data, dropped) = self.chunks[self.idx];
                    self.idx += 1;
                    out.extend_from_slice(data);
                    Ok(ReadOutcome::Chunk {
                        next_cursor: next,
                        len: data.len(),
                        dropped,
                    })
                } else {
                    Ok(ReadOutcome::Chunk {
                        next_cursor: cursor,
                        len: 0,
                        dropped: 0,
                    })
                }
            } else if self.follow_idx < self.follow_chunks.len() {
                let (next, ref data, dropped) = self.follow_chunks[self.follow_idx];
                self.follow_idx += 1;
                out.extend_from_slice(data);
                Ok(ReadOutcome::Chunk {
                    next_cursor: next,
                    len: data.len(),
                    dropped,
                })
            } else {
                Ok(ReadOutcome::Interrupted)
            }
        }

        fn get_info(&mut self) -> Result<RingInfo, String> {
            Ok(RingInfo {
                oldest_sequence: 5,
                committed_sequence: 100,
                capacity_slots: 789,
                retained_slots: 96,
                total_dropped: 4,
            })
        }
    }

    #[test]
    fn pump_logs_advances_cursor_warns_on_drop_and_follows() {
        let mut src = MockSource {
            chunks: vec![
                (10, b"first\nsecond\n".to_vec(), 3),
                (12, b"third\n".to_vec(), 0),
            ],
            follow_chunks: vec![(13, b"live\n".to_vec(), 0)],
            idx: 0,
            follow_idx: 0,
            seen_cursors: Vec::new(),
        };
        let opts = CliOptions {
            follow: true,
            lines: Some(2),
            ..CliOptions::default()
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        pump_logs(&mut src, &opts, false, &mut stdout, &mut stderr).unwrap();

        assert_eq!(src.seen_cursors, vec![0, 10, 12, 12, 13]);
        assert_eq!(String::from_utf8(stdout).unwrap(), "second\nthird\nlive\n");
        let err_text = String::from_utf8(stderr).unwrap();
        assert!(err_text.contains("3 kernel log record(s) dropped"));
    }

    #[test]
    fn file_log_source_reads_and_truncates_with_lines() {
        let tmp = std::env::temp_dir().join(format!("dmesg_test_{}.log", std::process::id()));
        std::fs::write(&tmp, "l1\nl2\nl3\nl4\n").unwrap();

        let mut src = FileLogSource::open(&tmp).unwrap();
        let opts = CliOptions {
            lines: Some(2),
            ..CliOptions::default()
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        pump_logs(&mut src, &opts, false, &mut stdout, &mut stderr).unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(String::from_utf8(stdout).unwrap(), "l3\nl4\n");
        assert!(stderr.is_empty());
    }
}
